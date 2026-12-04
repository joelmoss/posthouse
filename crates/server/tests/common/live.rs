//! The live connection as an app sees it: a real server on a local port, its
//! nudge listener running, and WebSockets to `/v1/live`.

use futures_util::{SinkExt, StreamExt};
use posthouse_server::http::router;
use posthouse_server::live::{self, Live};
use posthouse_server::state::{AppState, Settings};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{Error, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::{APP_VERSION, PASSWORD, checks, device, post};

/// How often the test server pings: far more often than the real 30 seconds,
/// so a test sees several.
pub const PING: Duration = Duration::from_millis(200);

/// How long a test waits for something that should happen.
const PATIENCE: Duration = Duration::from_secs(5);

pub type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The server, serving until it is dropped.
pub struct Server {
    pub address: SocketAddr,
    pub app: axum::Router,
    _stop: watch::Sender<bool>,
}

pub async fn server(db: &PgPool) -> Server {
    let mut state = AppState::new(db.clone(), Settings::default()).expect("valid settings");
    let stand_ins = checks::StandIns::default();
    state.checks = stand_ins.checks();
    state.storage = stand_ins.storage();
    state.live = Arc::new(Live::new(PING));
    let (stop, stopping) = watch::channel(false);
    live::listen(state.db.clone(), state.live.clone(), stopping.clone())
        .await
        .expect("listening for nudges");
    let app = router(state).layer(axum::extract::connect_info::MockConnectInfo(
        SocketAddr::from(super::CALLER),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let served = app.clone();
    tokio::spawn(async move {
        let mut stopping = stopping;
        axum::serve(listener, served)
            .with_graceful_shutdown(async move {
                let _ = stopping.wait_for(|stop| *stop).await;
            })
            .await
            .unwrap();
    });
    Server {
        address,
        app,
        _stop: stop,
    }
}

/// Signs in another User, made with this sign-in address: their ID and
/// access token.
pub async fn other_user(db: &PgPool, server: &Server, address: &str) -> (uuid::Uuid, String) {
    let user = super::user(db, address, Some(PASSWORD)).await;
    let token = sign_in(server, address).await;
    (user, token)
}

/// A new access token for the User with this sign-in address, from a new
/// Device.
pub async fn sign_in(server: &Server, address: &str) -> String {
    let response = post(
        &server.app,
        "/v1/auth/password",
        json!({ "sign_in_address": address, "password": PASSWORD, "device": device() }),
    )
    .await;
    assert!(response.status.is_success(), "{}", response.body);
    response.body["access_token"].as_str().unwrap().to_owned()
}

/// Opens `/v1/live` with this access token, as the app does.
pub async fn connect(server: &Server, token: &str) -> Socket {
    try_connect(server, token)
        .await
        .unwrap_or_else(|error| panic!("couldn't open /v1/live: {error}"))
}

pub async fn try_connect(server: &Server, token: &str) -> Result<Socket, Error> {
    let mut request = format!("ws://{}/v1/live", server.address)
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
    headers.insert("posthouse-app", APP_VERSION.parse().unwrap());
    let (socket, _) = tokio_tungstenite::connect_async(request).await?;
    Ok(socket)
}

/// What the server sends next, past pings.
enum Heard {
    Nudge(Value),
    Closed(Option<CloseFrame>),
}

async fn hear(socket: &mut Socket) -> Heard {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                return Heard::Nudge(serde_json::from_str(&text).expect("a JSON nudge"));
            }
            Some(Ok(Message::Close(frame))) => return Heard::Closed(frame),
            Some(Ok(_)) => {}
            Some(Err(error)) => panic!("the socket failed: {error}"),
            None => return Heard::Closed(None),
        }
    }
}

/// The next nudge, waiting a few seconds at most.
pub async fn next_nudge(socket: &mut Socket) -> Value {
    match tokio::time::timeout(PATIENCE, hear(socket)).await {
        Ok(Heard::Nudge(nudge)) => nudge,
        Ok(Heard::Closed(frame)) => panic!("closed before a nudge: {frame:?}"),
        Err(_) => panic!("no nudge came"),
    }
}

/// Asserts no nudge comes for a while, and the socket stays open.
pub async fn assert_quiet(socket: &mut Socket) {
    if let Ok(heard) = tokio::time::timeout(PING * 5, hear(socket)).await {
        match heard {
            Heard::Nudge(nudge) => panic!("an unexpected nudge: {nudge}"),
            Heard::Closed(frame) => panic!("closed unexpectedly: {frame:?}"),
        }
    }
}

/// The close code the server ends the socket with, past any nudges, waiting
/// a few seconds at most.
pub async fn close_code(socket: &mut Socket) -> u16 {
    let closed = async {
        loop {
            if let Heard::Closed(frame) = hear(socket).await {
                return frame;
            }
        }
    };
    match tokio::time::timeout(PATIENCE, closed).await {
        Ok(Some(frame)) => frame.code.into(),
        Ok(None) => panic!("closed without a close frame"),
        Err(_) => panic!("the socket stayed open"),
    }
}

/// How many pings arrive within this long.
pub async fn pings_within(socket: &mut Socket, within: Duration) -> usize {
    let mut pings = 0;
    let counting = async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Ping(_))) => pings += 1,
                Some(Ok(Message::Close(frame))) => panic!("closed: {frame:?}"),
                None => panic!("closed"),
                _ => {}
            }
        }
    };
    let _ = tokio::time::timeout(within, counting).await;
    pings
}

/// Says something on the socket, which the app never does.
pub async fn say(socket: &mut Socket, text: &str) {
    socket.send(Message::Text(text.into())).await.unwrap();
}

/// Asserts the server ends the socket, cleanly or not, past whatever it sent
/// before, waiting a few seconds at most.
pub async fn assert_ends(socket: &mut Socket) {
    let ended = async {
        loop {
            match socket.next().await {
                None | Some(Err(_) | Ok(Message::Close(_))) => return,
                Some(Ok(_)) => {}
            }
        }
    };
    tokio::time::timeout(PATIENCE, ended)
        .await
        .expect("the socket stayed open");
}

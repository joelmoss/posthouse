//! The seam every request goes through, and the live connection.
//! `ReqwestTransport` sends requests over HTTPS and opens the live
//! connection as a WebSocket; the tests put a fake server here. Headers are
//! set above the seam, so a transport only carries them.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures::{Stream, StreamExt};
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

/// A future a transport returns.
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// A download's body, a chunk at a time. An error cuts it off.
pub type BodyStream = Pin<Box<dyn Stream<Item = Result<Vec<u8>, TransportError>> + Send + 'static>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Head,
    Post,
    Put,
}

/// One request. Its `Debug` shows the method and path only, since the
/// headers carry a token and the body may carry a password.
#[derive(Clone)]
pub struct Request {
    pub method: Method,
    /// From `/v1/` on, such as `/v1/me`.
    pub path: String,
    pub query: Vec<(String, String)>,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    /// A JSON body, unless a `content-type` header says otherwise.
    pub body: Option<Vec<u8>>,
    /// How long this request may take, in place of the transport's own
    /// limit.
    pub timeout: Option<Duration>,
    /// How long its body may go without any of it being taken, in place of a limit on the whole.
    pub stall: Option<Duration>,
}

impl Request {
    /// The value of a header, by its name in any case.
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} {}", self.method, self.path)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Response {
    pub status: u16,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// The value of a header, by its name in any case.
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }
}

fn find_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// The request didn't get an answer: no network, a timeout, or a broken
/// connection.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("no answer: {0}")]
pub struct TransportError(pub String);

/// An answer whose body comes a chunk at a time, so a download that is cut
/// off keeps what it got.
pub struct Streamed {
    pub status: u16,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: BodyStream,
}

impl Streamed {
    /// The value of a header, by its name in any case.
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }

    /// The whole body, as a [`Response`].
    pub async fn collect(self) -> Result<Response, TransportError> {
        use futures::TryStreamExt;
        let body = self.body.try_concat().await?;
        Ok(Response {
            status: self.status,
            headers: self.headers,
            body,
        })
    }
}

/// Something the server said on the live connection (sync spec, section 8).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveEvent {
    /// A text message: a Nudge.
    Text(String),
    /// The answer to the engine's ping, with that ping's payload.
    Pong(Vec<u8>),
    /// Anything else, such as the server's ping: the server is still there.
    Heard,
    /// The server closed the socket, with this code if it gave one.
    Closed(Option<u16>),
}

/// An open live connection: what the server says, in order, a way to ping
/// it, and a way to close it. The events end when the connection is lost;
/// dropping it closes the connection without a word.
pub struct LiveSocket {
    events: futures::stream::BoxStream<'static, LiveEvent>,
    ping: Box<dyn Fn(Vec<u8>) -> BoxFuture<bool> + Send + Sync>,
    close: Box<dyn FnOnce() -> BoxFuture<()> + Send>,
}

impl LiveSocket {
    /// A socket that says `events`, calls `ping` to ping the server, and
    /// `close` to close it.
    pub fn new(
        events: impl futures::Stream<Item = LiveEvent> + Send + 'static,
        ping: impl Fn(Vec<u8>) -> BoxFuture<bool> + Send + Sync + 'static,
        close: impl FnOnce() -> BoxFuture<()> + Send + 'static,
    ) -> LiveSocket {
        LiveSocket {
            events: Box::pin(events),
            ping: Box::new(ping),
            close: Box::new(close),
        }
    }

    /// Sends a ping with `payload`, whose answer comes as a
    /// [`LiveEvent::Pong`] with the same payload. False if it couldn't be
    /// sent.
    pub fn ping(&self, payload: Vec<u8>) -> BoxFuture<bool> {
        (self.ping)(payload)
    }

    /// The next thing the server says, or nothing once the connection is
    /// lost.
    pub async fn next(&mut self) -> Option<LiveEvent> {
        self.events.next().await
    }

    /// Sends a Close and waits a moment for the server's answer.
    pub async fn close(self) {
        // Drops any read on its way first, which may hold the sending half
        // while it answers the server's Close.
        drop(self.events);
        (self.close)().await;
    }
}

/// How the server answered a request to open the live connection.
pub enum LiveAnswer {
    Open(LiveSocket),
    /// Refused before the socket opened, such as with `401 unauthorized`.
    Refused(Response),
    /// The transport has no live connection, so the engine syncs only when
    /// asked.
    Unavailable,
}

/// Sends requests to the server.
pub trait Transport: Send + Sync + 'static {
    fn send(&self, request: Request) -> BoxFuture<Result<Response, TransportError>>;

    /// Sends a request whose answer may be large, such as a raw message,
    /// and gives its body as it comes. By default, the whole answer comes
    /// as one chunk.
    fn download(&self, request: Request) -> BoxFuture<Result<Streamed, TransportError>> {
        let answer = self.send(request);
        Box::pin(async move {
            let response = answer.await?;
            Ok(Streamed {
                status: response.status,
                headers: response.headers,
                body: Box::pin(futures::stream::iter([Ok(response.body)])),
            })
        })
    }

    /// Opens the live connection, `GET /v1/live`, with the request's
    /// headers. A transport without one answers `Unavailable`.
    fn live(&self, request: Request) -> BoxFuture<Result<LiveAnswer, TransportError>> {
        let _ = request;
        Box::pin(std::future::ready(Ok(LiveAnswer::Unavailable)))
    }
}

/// HTTPS through `reqwest`, with rustls and the platform's certificate
/// verifier. Answers may come compressed with gzip or zstd.
pub struct ReqwestTransport {
    client: reqwest::Client,
    /// Such as `https://posthouse.email`, with no `/` at the end.
    server_url: String,
    /// The live connection's: `wss`, or `ws` to a loopback host.
    live_url: String,
    live_tls: Connector,
}

impl ReqwestTransport {
    /// Refuses a server URL that isn't `https`, so no password or token goes
    /// in clear (sync spec, section 1). Only a loopback host (`localhost`,
    /// `127.0.0.1` or `::1`), as the local stack and the tests use, may be
    /// `http`.
    pub fn new(server_url: &str) -> Result<ReqwestTransport, TransportError> {
        let (url, https) = check_url(server_url)?;
        let client = reqwest::Client::builder()
            .https_only(https)
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| TransportError(e.without_url().to_string()))?;
        let mut live = url.clone();
        let (scheme, live_tls) = if https {
            ("wss", Connector::Rustls(Arc::new(tls_config()?)))
        } else {
            ("ws", Connector::Plain)
        };
        // `https` to `wss` and `http` to `ws` are both allowed.
        live.set_scheme(scheme)
            .map_err(|()| TransportError("the live URL can't be made".into()))?;
        Ok(ReqwestTransport {
            client,
            server_url: url.as_str().trim_end_matches('/').to_owned(),
            live_url: live.as_str().trim_end_matches('/').to_owned(),
            live_tls,
        })
    }
}

/// TLS for the live connection, as reqwest has it: rustls with aws-lc-rs and
/// the platform's certificate verifier.
fn tls_config() -> Result<rustls::ClientConfig, TransportError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let failed = |e: rustls::Error| TransportError(format!("couldn't set up TLS: {e}"));
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(failed)?
        .with_platform_verifier()
        .map_err(failed)?
        .with_no_client_auth())
}

/// The server URL as read, and whether it is `https`; an error unless it
/// is, or is `http` to a loopback host.
fn check_url(server_url: &str) -> Result<(reqwest::Url, bool), TransportError> {
    let url = reqwest::Url::parse(server_url)
        .map_err(|e| TransportError(format!("the server URL can't be read: {e}")))?;
    // The URL parser lowers a host's case and writes IP addresses one way,
    // with brackets round IPv6.
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let https = match url.scheme() {
        "https" => true,
        "http" if loopback => false,
        scheme => {
            return Err(TransportError(format!(
                "the server URL must be https, not {scheme}"
            )));
        }
    };
    Ok((url, https))
}

impl ReqwestTransport {
    fn build(&self, request: Request) -> reqwest::RequestBuilder {
        let mut request = request;
        let body = request.body.take().map(reqwest::Body::from);
        self.build_with(request, body)
    }

    /// `build`, with a body of its own.
    fn build_with(&self, request: Request, body: Option<reqwest::Body>) -> reqwest::RequestBuilder {
        let method = match request.method {
            Method::Get => reqwest::Method::GET,
            Method::Head => reqwest::Method::HEAD,
            Method::Post => reqwest::Method::POST,
            Method::Put => reqwest::Method::PUT,
        };
        let mut builder = self
            .client
            .request(method, format!("{}{}", self.server_url, request.path))
            .query(&request.query);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        if let Some(body) = body {
            if find_header(&request.headers, "content-type").is_none() {
                builder = builder.header(reqwest::header::CONTENT_TYPE, "application/json");
            }
            builder = builder.body(body);
        }
        if let Some(timeout) = request.timeout {
            builder = builder.timeout(timeout);
        }
        builder
    }
}

/// How much of a body is handed over at a time. hyper takes about 16 of these at once, so a link
/// that carries that many in a stall's time, about 1 KB a second, still counts as moving.
const CHUNK: usize = 4 * 1024;

/// The most of a body that the network may still hold once the last of it is handed over, and the
/// slowest that may leave, in bytes a second. Nothing here can see it move.
const BUFFERED: usize = 4 * 1024 * 1024;
const SLOWEST: usize = 16 * 1024;

/// Longer than any upload, in place of the client's limit on a whole request.
const NO_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

impl ReqwestTransport {
    /// Sends the request for as long as its body moves, at least a chunk every `stall`.
    fn send_while_moving(
        &self,
        mut request: Request,
        stall: Duration,
    ) -> BoxFuture<Result<Response, TransportError>> {
        let raw = request.body.take().unwrap_or_default();
        let length = raw.len().to_string();
        request.headers.push(("content-length".into(), length));
        let still_held = raw.len().min(BUFFERED) / SLOWEST;
        let last = stall + Duration::from_secs(still_held as u64);
        request.timeout = Some(NO_TIMEOUT);
        // Closed with the last chunk.
        let (moved, mut moving) = tokio::sync::watch::channel(());
        let chunks = futures::stream::unfold((raw, 0, moved), |(raw, at, moved)| async move {
            let chunk = raw.get(at..).filter(|rest| !rest.is_empty())?;
            let chunk = chunk[..chunk.len().min(CHUNK)].to_vec();
            moved.send_replace(());
            let at = at + chunk.len();
            Some((Ok::<_, std::convert::Infallible>(chunk), (raw, at, moved)))
        });
        let sending = self
            .build_with(request, Some(reqwest::Body::wrap_stream(chunks)))
            .send();
        Box::pin(async move {
            tokio::pin!(sending);
            let mut limit = stall;
            let mut is_sent = false;
            loop {
                tokio::select! {
                    response = &mut sending => {
                        let response =
                            response.map_err(|e| TransportError(e.without_url().to_string()))?;
                        return tokio::time::timeout(stall, answer(response))
                            .await
                            .map_err(|_| TransportError("the answer stopped moving".into()))?;
                    }
                    moved = moving.changed(), if !is_sent => {
                        if moved.is_err() {
                            (limit, is_sent) = (last, true);
                        }
                    }
                    () = tokio::time::sleep(limit) => {
                        return Err(TransportError("the upload stopped moving".into()));
                    }
                }
            }
        })
    }
}

/// The whole answer.
async fn answer(response: reqwest::Response) -> Result<Response, TransportError> {
    let status = response.status().as_u16();
    let headers = headers(&response);
    let body = response.bytes().await;
    let body = body.map_err(|e| TransportError(e.without_url().to_string()))?;
    Ok(Response {
        status,
        headers,
        body: body.to_vec(),
    })
}

impl Transport for ReqwestTransport {
    fn download(&self, request: Request) -> BoxFuture<Result<Streamed, TransportError>> {
        let builder = self.build(request);
        let failed = |e: reqwest::Error| TransportError(e.without_url().to_string());
        Box::pin(async move {
            let response = builder.send().await.map_err(failed)?;
            let status = response.status().as_u16();
            let headers = headers(&response);
            // Ends after the first error, which cuts the body off.
            let body = futures::stream::unfold(Some(response), move |response| async move {
                let mut response = response?;
                match response.chunk().await {
                    Ok(Some(chunk)) => Some((Ok(chunk.to_vec()), Some(response))),
                    Ok(None) => None,
                    Err(e) => Some((Err(failed(e)), None)),
                }
            });
            Ok(Streamed {
                status,
                headers,
                body: Box::pin(body),
            })
        })
    }

    fn send(&self, request: Request) -> BoxFuture<Result<Response, TransportError>> {
        if let Some(stall) = request.stall {
            return self.send_while_moving(request, stall);
        }
        let builder = self.build(request);
        // Errors drop the URL: its query can hold a cursor, which is fine,
        // but nothing in a log should need checking.
        let failed = |e: reqwest::Error| TransportError(e.without_url().to_string());
        Box::pin(async move { answer(builder.send().await.map_err(failed)?).await })
    }

    fn live(&self, request: Request) -> BoxFuture<Result<LiveAnswer, TransportError>> {
        let url = format!("{}{}", self.live_url, request.path);
        let tls = self.live_tls.clone();
        Box::pin(async move {
            let failed = |e: tungstenite::Error| TransportError(e.to_string());
            let mut handshake = url.as_str().into_client_request().map_err(failed)?;
            for (name, value) in &request.headers {
                let name = HeaderName::from_bytes(name.as_bytes())
                    .map_err(|_| TransportError("a header name that can't be sent".into()))?;
                let value = HeaderValue::from_str(value)
                    .map_err(|_| TransportError("a header value that can't be sent".into()))?;
                handshake.headers_mut().insert(name, value);
            }
            // A Nudge is a line of JSON.
            let config = WebSocketConfig::default()
                .max_message_size(Some(LIVE_MESSAGE_LIMIT))
                .max_frame_size(Some(LIVE_MESSAGE_LIMIT));
            let connecting = tokio_tungstenite::connect_async_tls_with_config(
                handshake,
                Some(config),
                true,
                Some(tls),
            );
            let limit = request.timeout.unwrap_or(LIVE_CONNECT_TIMEOUT);
            match tokio::time::timeout(limit, connecting).await {
                Err(_) => Err(TransportError(
                    "timed out opening the live connection".into(),
                )),
                Ok(Err(tungstenite::Error::Http(response))) => {
                    let (parts, body) = response.into_parts();
                    let headers = parts
                        .headers
                        .iter()
                        .filter_map(|(name, value)| {
                            Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
                        })
                        .collect();
                    Ok(LiveAnswer::Refused(Response {
                        status: parts.status.as_u16(),
                        headers,
                        body: body.unwrap_or_default(),
                    }))
                }
                Ok(Err(e)) => Err(failed(e)),
                Ok(Ok((socket, _))) => Ok(LiveAnswer::Open(events(socket))),
            }
        })
    }
}

/// The most a message on the live connection may be.
const LIVE_MESSAGE_LIMIT: usize = 64 * 1024;

/// How long opening the live connection may take.
const LIVE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long sending on the live connection may take, waiting for it
/// included: a ping, a Close, or the answer to the server's Close.
const LIVE_SEND_TIMEOUT: Duration = Duration::from_secs(2);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// What the server says on the socket. Reading it also sends the pongs that
/// answer the server's pings, and the answer to the server's Close.
fn events(socket: Socket) -> LiveSocket {
    // Split, so a ping or a close needn't wait for a read under way: the
    // reading half is the stream's own, and the sending half is shared.
    let (sending, reading) = futures::StreamExt::split(socket);
    let sending = Arc::new(tokio::sync::Mutex::new(sending));
    let answering = Arc::clone(&sending);
    let events = futures::stream::unfold(Some(reading), move |reading| {
        let answering = Arc::clone(&answering);
        async move {
            let mut reading = reading?;
            let event = match reading.next().await? {
                Ok(Message::Text(text)) => LiveEvent::Text(text.as_str().to_owned()),
                Ok(Message::Close(frame)) => {
                    // tungstenite has queued the answering Close: send it.
                    let mut sending = answering.lock().await;
                    let flush = futures::SinkExt::flush(&mut *sending);
                    let _ = tokio::time::timeout(LIVE_SEND_TIMEOUT, flush).await;
                    let code = frame.map(|f| u16::from(f.code));
                    return Some((LiveEvent::Closed(code), None));
                }
                Ok(Message::Pong(payload)) => LiveEvent::Pong(payload.to_vec()),
                Ok(_) => LiveEvent::Heard,
                Err(error) => {
                    tracing::debug!(%error, "lost the live connection");
                    return None;
                }
            };
            Some((event, Some(reading)))
        }
    });
    let pinging = Arc::clone(&sending);
    let ping = move |payload: Vec<u8>| -> BoxFuture<bool> {
        let sending = Arc::clone(&pinging);
        // The wait for the sending half counts too: a read the engine
        // stopped polling may hold it, answering the server's Close.
        let ping = async move {
            let mut sending = sending.lock().await;
            futures::SinkExt::send(&mut *sending, Message::Ping(payload.into())).await
        };
        Box::pin(async move {
            matches!(
                tokio::time::timeout(LIVE_SEND_TIMEOUT, ping).await,
                Ok(Ok(()))
            )
        })
    };
    LiveSocket::new(events, ping, move || {
        Box::pin(async move {
            let mut sending = sending.lock().await;
            let close = futures::SinkExt::close(&mut *sending);
            let _ = tokio::time::timeout(LIVE_SEND_TIMEOUT, close).await;
        })
    })
}

/// A response's headers, names in lower case. Values that aren't text are
/// left out.
fn headers(response: &reqwest::Response) -> Vec<(String, String)> {
    response
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_is_allowed_and_http_only_to_a_loopback_host() {
        let check_url = |url| check_url(url).map(|(_, https)| https);
        assert_eq!(check_url("https://posthouse.email"), Ok(true));
        assert_eq!(check_url("https://posthouse.localhost/"), Ok(true));
        assert_eq!(check_url("http://localhost:3000"), Ok(false));
        assert_eq!(check_url("http://127.0.0.1:1"), Ok(false));
        assert_eq!(check_url("http://[::1]:8080"), Ok(false));
        assert!(check_url("http://posthouse.email").is_err());
        assert!(check_url("http://127.0.0.2").is_err());
        assert!(check_url("http://localhost.example.com").is_err());
        assert!(check_url("ftp://localhost").is_err());
        assert!(check_url("posthouse.email").is_err());
        assert!(ReqwestTransport::new("http://posthouse.email").is_err());
    }

    #[test]
    fn the_live_connection_is_wss_or_ws_to_a_loopback_host() {
        let live_url = |url| ReqwestTransport::new(url).unwrap().live_url;
        assert_eq!(
            live_url("https://posthouse.email/"),
            "wss://posthouse.email"
        );
        assert_eq!(live_url("http://127.0.0.1:3000"), "ws://127.0.0.1:3000");
        assert_eq!(live_url("http://localhost:3000"), "ws://localhost:3000");
        assert_eq!(live_url("HTTPS://posthouse.email"), "wss://posthouse.email");
        // Forms the URL parser reads as the same server.
        assert_eq!(live_url("https:posthouse.email"), "wss://posthouse.email");
        assert_eq!(live_url("https:/posthouse.email/"), "wss://posthouse.email");
        assert_eq!(live_url("http:127.0.0.1:3000"), "ws://127.0.0.1:3000");
    }

    #[test]
    fn a_request_with_its_own_timeout_is_sent_with_it() {
        let transport = ReqwestTransport::new("https://posthouse.email").unwrap();
        let request = |timeout| Request {
            method: Method::Post,
            path: "/v1/auth/refresh".into(),
            query: Vec::new(),
            headers: Vec::new(),
            body: None,
            timeout,
            stall: None,
        };

        let short = transport.build(request(Some(Duration::from_secs(15))));
        let plain = transport.build(request(None));

        assert_eq!(
            short.build().unwrap().timeout(),
            Some(&Duration::from_secs(15))
        );
        assert_eq!(plain.build().unwrap().timeout(), None);
    }

    /// A server that reads a body of 16 MB in this many parts, with this long before each, then
    /// answers, and how the upload to it went.
    async fn upload_read_in(parts: usize, wait: Duration) -> Result<u16, TransportError> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const LEN: usize = 16 * 1024 * 1024;
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        // So that what isn't read soon stops the sender.
        socket.set_recv_buffer_size(4096).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut left = LEN;
            for _ in 0..parts {
                tokio::time::sleep(wait).await;
                let mut part = vec![0; LEN / parts];
                stream.read_exact(&mut part).await?;
                left -= part.len();
            }
            // The head came first, so as much is left of the body.
            let mut rest = vec![0; left + 1];
            stream.read_exact(&mut rest).await?;
            let answer = b"HTTP/1.1 204 No Content\r\n\r\n";
            stream.write_all(answer).await?;
            std::io::Result::Ok(())
        });
        let sent = ReqwestTransport::new(&url)
            .unwrap()
            .send(Request {
                method: Method::Put,
                path: "/v1/raw".into(),
                query: Vec::new(),
                headers: vec![("content-type".into(), "message/rfc822".into())],
                body: Some(vec![b'x'; LEN]),
                timeout: None,
                stall: Some(Duration::from_millis(400)),
            })
            .await;
        server.abort();
        sent.map(|response| response.status)
    }

    /// The whole of a small body is handed over at once, to a server that never says a word, or that
    /// stops part-way through its answer.
    #[tokio::test]
    async fn a_small_upload_is_given_up_as_soon_as_a_large_one() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for begins in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0; 4096]).await;
                if begins {
                    let head = b"HTTP/1.1 422 No\r\ncontent-length: 10\r\n\r\n{";
                    stream.write_all(head).await.unwrap();
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
            });
            let sending = ReqwestTransport::new(&url).unwrap().send(Request {
                method: Method::Put,
                path: "/v1/raw".into(),
                query: Vec::new(),
                headers: Vec::new(),
                body: Some(b"small".to_vec()),
                timeout: None,
                stall: Some(Duration::from_millis(300)),
            });
            let sent = tokio::time::timeout(Duration::from_secs(5), sending).await;
            assert!(sent.expect("it waits for good").is_err());
            server.abort();
        }
    }

    #[tokio::test]
    async fn an_upload_goes_on_while_it_moves_and_ends_once_it_stops() {
        // Over twice as long as it may stand still.
        let slow = upload_read_in(16, Duration::from_millis(60)).await;
        assert_eq!(slow, Ok(204));
        let stuck = upload_read_in(1, Duration::from_secs(30)).await;
        assert!(stuck.is_err());
    }

    /// A WebSocket server on a loopback port that accepts one socket, and
    /// the transport that reaches it.
    async fn loopback() -> (
        ReqwestTransport,
        tokio::task::JoinHandle<WebSocketStream<TcpStream>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        });
        (ReqwestTransport::new(&url).unwrap(), server)
    }

    fn live_request() -> Request {
        Request {
            method: Method::Get,
            path: "/v1/live".into(),
            query: Vec::new(),
            headers: vec![("authorization".into(), "Bearer pha_1".into())],
            body: None,
            timeout: None,
            stall: None,
        }
    }

    async fn open(transport: &ReqwestTransport) -> LiveSocket {
        match transport.live(live_request()).await.unwrap() {
            LiveAnswer::Open(socket) => socket,
            _ => panic!("the socket didn't open"),
        }
    }

    /// The next frame the server reads, within 10 seconds.
    async fn read(server: &mut WebSocketStream<TcpStream>) -> Option<Message> {
        let read = tokio::time::timeout(Duration::from_secs(10), server.next());
        read.await.ok().flatten().and_then(Result::ok)
    }

    #[tokio::test]
    async fn a_close_from_the_server_is_answered() {
        let (transport, server) = loopback().await;
        let mut socket = open(&transport).await;
        let mut server = server.await.unwrap();

        server.close(None).await.unwrap();
        assert_eq!(socket.next().await, Some(LiveEvent::Closed(None)));

        assert!(matches!(read(&mut server).await, Some(Message::Close(_))));
    }

    #[tokio::test]
    async fn closing_sends_a_close() {
        let (transport, server) = loopback().await;
        let socket = open(&transport).await;
        let mut server = server.await.unwrap();

        socket.close().await;

        assert!(matches!(read(&mut server).await, Some(Message::Close(_))));
    }

    #[tokio::test]
    async fn closing_while_a_read_waits_sends_a_close() {
        let (transport, server) = loopback().await;
        let mut socket = open(&transport).await;
        let mut server = server.await.unwrap();
        // A read the engine gave up on, as a stop does.
        let waiting = tokio::time::timeout(Duration::from_millis(50), socket.next()).await;
        assert!(waiting.is_err());

        socket.close().await;

        assert!(matches!(read(&mut server).await, Some(Message::Close(_))));
    }

    #[tokio::test]
    async fn a_ping_while_a_read_waits_brings_back_the_servers_pong() {
        let (transport, server) = loopback().await;
        let mut socket = open(&transport).await;
        let mut server = server.await.unwrap();
        // A read given up on, as a wake from sleep does.
        let waiting = tokio::time::timeout(Duration::from_millis(50), socket.next()).await;
        assert!(waiting.is_err());

        assert!(socket.ping(b"7".to_vec()).await);

        assert!(matches!(read(&mut server).await, Some(Message::Ping(_))));
        // tungstenite sends the pong it queued as it reads.
        futures::SinkExt::flush(&mut server).await.unwrap();
        let heard = tokio::time::timeout(Duration::from_secs(10), socket.next()).await;
        assert_eq!(heard.ok().flatten(), Some(LiveEvent::Pong(b"7".to_vec())));
    }
}

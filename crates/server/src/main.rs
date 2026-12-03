//! The Posthouse server: the API, the website, and the ingest, delivery and
//! scheduler workers, in one binary.
//!
//!     posthouse-server migrate   bring the database up to date, then exit
//!     posthouse-server serve     serve HTTP until stopped
//!
//! Both read `DATABASE_URL`; `serve` also reads `POSTHOUSE_AUDIT_DATABASE_URL`
//! for the audit trail's own role, and listens on `POSTHOUSE_LISTEN`
//! (default `127.0.0.1:8080`, behind Caddy), and reads its passkey settings
//! from `POSTHOUSE_RP_ID` and `POSTHOUSE_ORIGIN`. Its domain checks need
//! `POSTHOUSE_DQS_KEY`, Spamhaus's key, or it won't start: the local stack
//! sets `POSTHOUSE_DBL_SERVER` and `POSTHOUSE_RDAP=stand-in` in its place
//! (see `Settings::from_env`). Logs go to standard error,
//! filtered by `RUST_LOG` (default `info`). The server never migrates on its
//! own when it starts: the deploy runs `migrate` first (docs/adr/0011).

use posthouse_server::state::{AppState, Settings};
use posthouse_server::{audit, cleanup, db, http, jobs};
use std::error::Error;
use std::net::SocketAddr;
use std::process::ExitCode;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

const USAGE: &str = "usage: posthouse-server migrate | serve";

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(log_filter())
        .with_writer(std::io::stderr)
        .init();
    let command = std::env::args().nth(1);
    let result = match command.as_deref() {
        Some("migrate") => migrate().await,
        Some("serve") => serve().await,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("posthouse-server: {error}");
            ExitCode::FAILURE
        }
    }
}

/// What to log: `RUST_LOG`, or `info`. Never the DNS resolver's own logs,
/// whatever `RUST_LOG` says: they name each query, and a blocklist query
/// carries Spamhaus's key.
fn log_filter() -> EnvFilter {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    ["hickory_proto", "hickory_net", "hickory_resolver"]
        .into_iter()
        .fold(filter, |filter, target| {
            filter.add_directive(format!("{target}=off").parse().expect("a valid directive"))
        })
}

async fn migrate() -> Result<(), Box<dyn Error>> {
    let db = db::connect().await?;
    db::MIGRATOR.run(&db).await?;
    println!("Database is up to date.");
    Ok(())
}

async fn serve() -> Result<(), Box<dyn Error>> {
    let db = db::connect().await?;
    let audit_db = db::connect_audit(&db).await?;
    // Without its months every audited write fails, so a role that can't keep
    // them stops the server now, not months from now.
    audit::keep_months(&audit_db)
        .await
        .map_err(|error| format!("couldn't keep the audit trail's months: {error}"))?;
    let mut state = AppState::new(db, Settings::from_env()?).map_err(|error| error.to_string())?;
    state.audit_db = audit_db;
    tokio::spawn(cleanup::every_hour(state.clone()));
    let (stop, stopping) = watch::channel(false);
    let mut workers = jobs::start(state.db.clone(), jobs::every_kind(&state.checks), stopping);
    let address = std::env::var("POSTHOUSE_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&address).await?;
    tracing::info!("listening on {address}");
    let app = http::router(state).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            // The workers stop with the website and API, each finishing its
            // job first.
            let _ = stop.send(true);
        })
        .await?;
    while workers.join_next().await.is_some() {}
    Ok(())
}

/// Resolves on Ctrl-C, or when systemd stops the service.
async fn shutdown_signal() {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("can listen for SIGTERM");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}

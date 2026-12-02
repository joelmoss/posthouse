//! The Posthouse server: the API, the website, and the ingest, delivery and
//! scheduler workers, in one binary.
//!
//!     posthouse-server migrate   bring the database up to date, then exit
//!     posthouse-server serve     serve HTTP until stopped
//!
//! Both read `DATABASE_URL`; `serve` listens on `POSTHOUSE_LISTEN`
//! (default `127.0.0.1:8080`). The server never migrates on its own when it
//! starts: the deploy runs `migrate` first (docs/adr/0011).

use posthouse_server::{db, http};
use std::error::Error;
use std::process::ExitCode;

const USAGE: &str = "usage: posthouse-server migrate | serve";

#[tokio::main]
async fn main() -> ExitCode {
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

async fn migrate() -> Result<(), Box<dyn Error>> {
    let db = db::connect().await?;
    db::MIGRATOR.run(&db).await?;
    println!("Database is up to date.");
    Ok(())
}

async fn serve() -> Result<(), Box<dyn Error>> {
    let db = db::connect().await?;
    let address = std::env::var("POSTHOUSE_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&address).await?;
    println!("Listening on {address}");
    axum::serve(listener, http::router(db))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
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

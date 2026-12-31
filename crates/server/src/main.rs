//! The Posthouse server: the API, the website, and the ingest, delivery and
//! scheduler workers, in one binary.
//!
//!     posthouse-server migrate   bring the database up to date, then exit
//!     posthouse-server serve     serve HTTP until stopped
//!     posthouse-server missing-raw
//!                                print the name of each stored message that
//!                                a Message or an unfinished Delivery needs
//!                                and the object storage lacks, then exit
//!                                (docs/deleted-mail.md)
//!
//! and the operator's commands, which `operator` lists.
//!
//! All read `DATABASE_URL`. `missing-raw` reads the same settings as `serve`.
//! `migrate` refuses a database holding a migration it doesn't have, unless
//! `POSTHOUSE_IGNORE_MISSING_MIGRATIONS` is `yes`, which only the local stack
//! sets (docs/adr/0020). `serve` also reads `POSTHOUSE_AUDIT_DATABASE_URL` for
//! the audit trail's own role, and listens on `POSTHOUSE_LISTEN`
//! (default `127.0.0.1:8080`, behind Caddy), and reads its passkey settings
//! from `POSTHOUSE_RP_ID` and `POSTHOUSE_ORIGIN`. It answers Postfix's
//! recipient lookups on `POSTHOUSE_SOCKETMAP_LISTEN` (default
//! `127.0.0.1:7025`), and takes the mail Postfix delivers over LMTP on
//! `POSTHOUSE_LMTP_LISTEN` (default `127.0.0.1:2424`), both of which only
//! Postfix may reach. The outbound Postfix's reports that it gave up on a
//! message come on `POSTHOUSE_REPORTS_LISTEN` (default `127.0.0.1:2425`),
//! which only it may reach. It hands what it sends to the outbound Postfix at
//! `POSTHOUSE_OUTBOUND` (default `127.0.0.1:2526`), and has it scored by
//! Rspamd's scanning worker at `POSTHOUSE_RSPAMD` (default
//! `127.0.0.1:11333`). Its domain checks need
//! `POSTHOUSE_DQS_KEY`, Spamhaus's key, or it won't start: the local stack
//! sets `POSTHOUSE_DBL_SERVER`, `POSTHOUSE_RDAP=stand-in` and
//! `POSTHOUSE_CHECKER_DNS` in its place. DKIM keys need
//! `POSTHOUSE_MASTER_KEY`, and `POSTHOUSE_CLOUDFLARE_TOKEN` and
//! `POSTHOUSE_CLOUDFLARE_ZONE_ID` to publish them, which the local stack
//! replaces with `POSTHOUSE_DKIM_PUBLISH=log`. Stored mail needs the object
//! storage's `POSTHOUSE_S3_*` settings, and unfinished uploads a folder,
//! `POSTHOUSE_UPLOADS_FOLDER`, and sending its daily limits,
//! `POSTHOUSE_INITIAL_DAILY_LIMIT` and `POSTHOUSE_DAILY_LIMIT` (see
//! `Settings::from_env`). The admin pages are off unless the
//! `POSTHOUSE_ADMIN_*` settings are there (`admin`). Logs go to standard error, filtered by
//! `RUST_LOG` (default `info`), and their warnings and errors, and any panic, to Sentry when
//! `SENTRY_DSN` is set (`report`). The server never migrates on its own when it starts: the deploy
//! runs `migrate` first (docs/adr/0011).

use posthouse_server::deliver::Edge;
use posthouse_server::delivery_report::Reports;
use posthouse_server::ingest::Ingest;
use posthouse_server::lmtp::Lmtp;
use posthouse_server::outbound::Outbound;
use posthouse_server::rspamd::Rspamd;
use posthouse_server::state::{AppState, Settings};
use posthouse_server::storage::blobs::S3;
use posthouse_server::storage::{Storage, clean_up};
use posthouse_server::{
    admin, audit, cleanup, daily_limit, db, deliver, history, http, jobs, live, operator, report,
    sending, socketmap,
};
use std::error::Error;
use std::io::Write;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use tokio::sync::watch;
use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::util::SubscriberInitExt;

const USAGE: &str = "usage: posthouse-server migrate | serve | missing-raw";

fn main() -> ExitCode {
    // Empty counts as unset, so a template can leave it blank.
    let dsn = match std::env::var("SENTRY_DSN")
        .ok()
        .filter(|dsn| !dsn.trim().is_empty())
        .map(|dsn| dsn.parse())
        .transpose()
    {
        Ok(dsn) => dsn,
        Err(error) => {
            eprintln!("posthouse-server: SENTRY_DSN is not a DSN: {error}");
            return ExitCode::FAILURE;
        }
    };
    // Before the runtime starts, so its threads report to the same client.
    // Dropped last, which sends what is still queued.
    let _sentry = sentry::init(report::options(dsn));
    start_logging();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("posthouse-server: couldn't start the runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(done) = runtime.block_on(operator::run(&args)) {
        return done;
    }
    let command = args.first();
    let result = runtime.block_on(async {
        match command.map(String::as_str) {
            Some("migrate") => Some(migrate().await),
            Some("serve") => Some(serve().await),
            Some("missing-raw") => Some(missing_raw().await),
            _ => None,
        }
    });
    let Some(result) = result else {
        eprintln!("{USAGE}\n{}", operator::USAGE);
        return ExitCode::from(2);
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // Through tracing, so it reaches Sentry too: the guard sends it
            // when it drops, on the way out.
            tracing::error!("posthouse-server: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Logs to standard error what `RUST_LOG` asks for, or `info`, and to Sentry.
fn start_logging() {
    let asked = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    report::subscriber(asked, std::io::stderr).init();
}

async fn migrate() -> Result<(), Box<dyn Error>> {
    let ignore_missing = match std::env::var("POSTHOUSE_IGNORE_MISSING_MIGRATIONS").as_deref() {
        Err(_) => false,
        Ok("yes") => true,
        Ok(other) => {
            return Err(format!(
                "POSTHOUSE_IGNORE_MISSING_MIGRATIONS is {other:?}: set it to yes, on the local stack only, or leave it unset"
            )
            .into());
        }
    };
    let db = db::connect().await?;
    db::migrate(&db, ignore_missing).await?;
    println!("Database is up to date.");
    Ok(())
}

/// Prints object names, one a line, and nothing else on standard output, so
/// posthouse-ops' `bin/mail-bucket recover` can read them.
async fn missing_raw() -> Result<(), Box<dyn Error>> {
    let settings = Settings::from_env()?;
    let storage = Storage {
        blobs: Arc::new(S3::new(&settings.s3)?),
        master_key: settings.master_key,
    };
    let missing = storage
        .missing(&db::connect().await?)
        .await
        .map_err(|error| error.to_string())?;
    let mut out = std::io::stdout().lock();
    for name in missing {
        writeln!(out, "{name}")?;
    }
    Ok(())
}

async fn serve() -> Result<(), Box<dyn Error>> {
    let db = db::connect_to_serve().await?;
    let audit_db = db::connect_audit(&db).await?;
    // Without its months every audited write fails, so a role that can't keep
    // them stops the server now, not months from now.
    audit::keep_months(&audit_db)
        .await
        .map_err(|error| format!("couldn't keep the audit trail's months: {error}"))?;
    // So the log says at once when the database has been restored.
    history::current(&mut *db.acquire().await?).await?;
    daily_limit::catch_up(&db).await?;
    if !sending::is_on(&db).await? {
        tracing::info!("sending is off: posthouse-server turn-sending-on turns it on");
    }
    let mut state = AppState::new(db, Settings::from_env()?).map_err(|error| error.to_string())?;
    state.audit_db = audit_db;
    let (stop, stopping) = watch::channel(false);
    state.stopping = stopping.clone();
    tokio::spawn(cleanup::every_hour(state.clone()));
    let edge = Edge {
        outbound: Outbound::at(
            &std::env::var("POSTHOUSE_OUTBOUND").unwrap_or_else(|_| "127.0.0.1:2526".into()),
        ),
        rspamd: Rspamd::at(
            &std::env::var("POSTHOUSE_RSPAMD").unwrap_or_else(|_| "127.0.0.1:11333".into()),
        )?,
    };
    let mut workers = jobs::start(
        state.db.clone(),
        deliver::kinds(
            clean_up::kinds(
                jobs::every_kind(&state.checks, &state.storage),
                &state.db,
                &state.storage,
            ),
            &state.db,
            &state.storage,
            &edge,
        ),
        stopping.clone(),
    );
    let socketmap_address =
        std::env::var("POSTHOUSE_SOCKETMAP_LISTEN").unwrap_or_else(|_| "127.0.0.1:7025".into());
    let socketmap_listener = tokio::net::TcpListener::bind(&socketmap_address)
        .await
        .map_err(|error| format!("couldn't listen for Postfix on {socketmap_address}: {error}"))?;
    let lmtp_address =
        std::env::var("POSTHOUSE_LMTP_LISTEN").unwrap_or_else(|_| "127.0.0.1:2424".into());
    let lmtp_listener = tokio::net::TcpListener::bind(&lmtp_address)
        .await
        .map_err(|error| {
            format!("couldn't listen for Postfix's deliveries on {lmtp_address}: {error}")
        })?;
    let reports_address =
        std::env::var("POSTHOUSE_REPORTS_LISTEN").unwrap_or_else(|_| "127.0.0.1:2425".into());
    let reports_listener = tokio::net::TcpListener::bind(&reports_address)
        .await
        .map_err(|error| {
            format!(
                "couldn't listen for the outbound Postfix's reports on {reports_address}: {error}"
            )
        })?;
    let address = std::env::var("POSTHOUSE_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&address).await?;
    tracing::info!(
        "listening on {address}, and for Postfix on {socketmap_address} (lookups), {lmtp_address} (mail) and {reports_address} (reports)"
    );
    let lookups = tokio::spawn(socketmap::serve(
        socketmap_listener,
        state.db.clone(),
        stopping.clone(),
    ));
    let deliveries = tokio::spawn(
        Lmtp::new(Ingest::new(state.db.clone(), state.storage.clone()))
            .serve(lmtp_listener, stopping.clone()),
    );
    let reports = tokio::spawn(
        Lmtp::for_reports(Reports::new(state.db.clone(), state.storage.clone()))
            .serve(reports_listener, stopping.clone()),
    );
    let nudges = live::listen(state.db.clone(), state.live.clone(), stopping.clone())
        .await
        .map_err(|error| format!("couldn't listen for nudges: {error}"))?;
    let admin = admin::start(&state, stopping.clone())
        .map_err(|error| format!("couldn't serve the admin pages: {error}"))?;
    let finishing = state.finishing.clone();
    let app = http::router(state).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            // The workers stop with the website and API, each finishing its
            // job first, and so do Postfix's lookups and deliveries, each
            // delivery under way finishing first.
            let _ = stop.send(true);
        })
        .await?;
    // Uploads whose last byte has come, though their Devices have gone.
    finishing.finished().await;
    while workers.join_next().await.is_some() {}
    let _ = lookups.await;
    let _ = deliveries.await;
    let _ = reports.await;
    let _ = nudges.await;
    if let Some(admin) = admin {
        let _ = admin.await;
    }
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

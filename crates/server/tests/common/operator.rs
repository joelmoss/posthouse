//! The operator's commands, run as an operator runs them.

use sqlx::PgPool;
use std::io::Write;
use std::process::{Command, Output, Stdio};

/// Runs the server's own program on this database, with this on its standard input.
pub async fn operator(db: &PgPool, args: &[&str], typed: &'static str) -> Output {
    let name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(db)
        .await
        .unwrap();
    let mut url = url::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    url.set_path(&name);
    let mut command = Command::new(env!("CARGO_BIN_EXE_posthouse-server"));
    command
        .args(args)
        .env("DATABASE_URL", url.as_str())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tokio::task::spawn_blocking(move || {
        let mut running = command.spawn().unwrap();
        // One that never reads it may have ended already.
        let _ = running.stdin.take().unwrap().write_all(typed.as_bytes());
        running.wait_with_output().unwrap()
    })
    .await
    .unwrap()
}

/// What the command said, if it worked.
pub async fn said(db: &PgPool, args: &[&str], typed: &'static str) -> String {
    let ran = operator(db, args, typed).await;
    let wrong = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{args:?}: {wrong}");
    String::from_utf8(ran.stdout).unwrap().trim_end().to_owned()
}

//! The operator's commands, which Joel runs on the server
//! (docs/sending-mail.md). Each prints what it did to him, and logs nothing
//! he typed: what goes wrong is on his screen, not in Sentry.

use std::error::Error;
use std::process::ExitCode;

use sqlx::PgPool;
use uuid::Uuid;

use crate::audit::Actor;
use crate::state::Settings;
use crate::{db, deliver, sending};

pub const USAGE: &str = "       posthouse-server allow-sending <workspace ID or Domain> <reason>
       posthouse-server pause-sending <workspace ID or Domain> <reason>
       posthouse-server send-file <From Address> <message file>";

/// Runs the operator's command these arguments name. Gives nothing if they
/// name none, or one of them wrongly.
pub async fn run(args: &[String]) -> Option<ExitCode> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // The reason may be given as one argument or as several words.
    let done = match args[..] {
        ["allow-sending", workspace, ref reason @ ..] if !reason.is_empty() => {
            allow_sending(workspace, &reason.join(" ")).await
        }
        ["pause-sending", workspace, ref reason @ ..] if !reason.is_empty() => {
            pause_sending(workspace, &reason.join(" ")).await
        }
        ["send-file", address, path] => send_file(address, path).await,
        _ => return None,
    };
    Some(match done {
        Ok(said) => {
            println!("{said}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("posthouse-server: {error}");
            ExitCode::FAILURE
        }
    })
}

async fn allow_sending(workspace: &str, reason: &str) -> Result<String, Box<dyn Error>> {
    let (db, id, reason) = prepare(workspace, reason).await?;
    Ok(match sending::allow(&db, id, &reason).await? {
        Some(waiting) => {
            format!("Workspace {id} may send. Deliveries that were waiting: {waiting}.")
        }
        None => format!("Workspace {id} may send already, so nothing changed."),
    })
}

async fn pause_sending(workspace: &str, reason: &str) -> Result<String, Box<dyn Error>> {
    let (db, id, reason) = prepare(workspace, reason).await?;
    Ok(if sending::pause(&db, id, &reason).await? {
        format!("Workspace {id} can't send. Its waiting Deliveries are held.")
    } else {
        format!("Workspace {id} couldn't send, so nothing changed.")
    })
}

/// The database, the Workspace, and the reason as the audit trail keeps it:
/// on one line.
async fn prepare(workspace: &str, reason: &str) -> Result<(PgPool, Uuid, String), Box<dyn Error>> {
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    if reason.is_empty() {
        return Err("give a reason, for the audit trail".into());
    }
    let db = db::connect().await?;
    let id = sending::find_workspace(&mut *db.acquire().await?, workspace)
        .await?
        .ok_or("no Workspace has that ID, or has that Domain past Unverified")?;
    Ok((db, id, reason))
}

async fn send_file(address: &str, path: &str) -> Result<String, Box<dyn Error>> {
    let raw = std::fs::read(path).map_err(|error| format!("couldn't read the file: {error}"))?;
    let storage = Settings::from_env()?
        .storage()
        .map_err(|error| error.to_string())?;
    let db = db::connect().await?;
    let actor = Actor::Operator("send a message file".into());
    let raw = posthouse_mime::with_crlf(raw);
    let delivery_id = deliver::send(&db, &storage, &actor, address, raw).await?;
    Ok(format!(
        "Delivery {delivery_id} is waiting. The server hands it to the outbound Postfix."
    ))
}

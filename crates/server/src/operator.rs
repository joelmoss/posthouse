//! The operator's commands, which Joel runs on the server
//! (docs/sending-mail.md). Each prints what it did to him, and logs nothing
//! he typed: what goes wrong is on his screen, not in Sentry.

use std::error::Error;
use std::num::NonZeroU32;
use std::process::ExitCode;

use sqlx::PgPool;
use uuid::Uuid;

use crate::audit::{self, Actor};
use crate::deliver::{Refused, Settle, Settling};
use crate::state::{self, Settings};
use crate::suppressed::{self, Which};
use crate::{daily_limit, db, deliver, own_domain, sending};

pub const USAGE: &str = "       posthouse-server turn-sending-on <reason>
       posthouse-server allow-sending <workspace ID or Domain> <reason>
       posthouse-server pause-sending <workspace ID or Domain> <reason>
       posthouse-server set-daily-limit <workspace ID or Domain> <recipients>|normal <reason>
       posthouse-server send-file <From Address> <message file>
       posthouse-server list-uncertain
       posthouse-server resend-delivery <Delivery ID>:<handover> <reason>
       posthouse-server close-delivery <Delivery ID>:<handover> sent|not-sent <reason>
       posthouse-server list-suppressed <workspace ID or Domain>
       posthouse-server clear-suppressed <workspace ID or Domain> <address> <reason>
                        with - for the address, it is read from standard input
       posthouse-server add-own-domain <Address> <Sign-in address> <name> <reason>
                        the name goes on its mail, in quotes if it has a space";

/// Runs the operator's command these arguments name. Gives nothing if they
/// name none, or one of them wrongly.
pub async fn run(args: &[String]) -> Option<ExitCode> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // The reason may be given as one argument or as several words.
    let done = match args[..] {
        ["turn-sending-on", ref reason @ ..] if !reason.is_empty() => {
            turn_sending_on(&reason.join(" ")).await
        }
        ["allow-sending", workspace, ref reason @ ..] if !reason.is_empty() => {
            allow_sending(workspace, &reason.join(" ")).await
        }
        ["pause-sending", workspace, ref reason @ ..] if !reason.is_empty() => {
            pause_sending(workspace, &reason.join(" ")).await
        }
        ["set-daily-limit", workspace, limit, ref reason @ ..] if !reason.is_empty() => {
            set_daily_limit(workspace, limit, &reason.join(" ")).await
        }
        ["send-file", address, path] => send_file(address, path).await,
        ["list-uncertain"] => list_uncertain().await,
        ["resend-delivery", delivery, ref reason @ ..] if !reason.is_empty() => {
            settle(delivery, Settle::Resend, &reason.join(" ")).await
        }
        ["close-delivery", delivery, "sent", ref reason @ ..] if !reason.is_empty() => {
            settle(delivery, Settle::Sent, &reason.join(" ")).await
        }
        ["close-delivery", delivery, "not-sent", ref reason @ ..] if !reason.is_empty() => {
            settle(delivery, Settle::NotSent, &reason.join(" ")).await
        }
        ["list-suppressed", workspace] => list_suppressed(workspace).await,
        ["clear-suppressed", workspace, address, ref reason @ ..] if !reason.is_empty() => {
            clear_suppressed(workspace, address, &reason.join(" ")).await
        }
        [
            "add-own-domain",
            address,
            sign_in_address,
            name,
            ref reason @ ..,
        ] if !reason.is_empty() => {
            add_own_domain(address, sign_in_address, name, &reason.join(" ")).await
        }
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

async fn turn_sending_on(reason: &str) -> Result<String, Box<dyn Error>> {
    let reason = one_line(reason)?;
    Ok(
        match sending::turn_on(&db::connect().await?, &reason).await? {
            Some(waiting) => format!("Sending is on. Deliveries that were waiting: {waiting}."),
            None => "Sending is on already, so nothing changed.".into(),
        },
    )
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

async fn set_daily_limit(
    workspace: &str,
    limit: &str,
    reason: &str,
) -> Result<String, Box<dyn Error>> {
    let limit = match limit {
        "normal" => None,
        number => Some(number.parse::<NonZeroU32>().map_err(|_| {
            "give the limit as a whole number of recipients a day, 1 or more, or as normal for the \
             server's own. pause-sending stops a Workspace"
        })?),
    };
    let (db, id, reason) = prepare(workspace, reason).await?;
    let now = match limit {
        Some(limit) => format!("Workspace {id} can send to {limit} recipients a day"),
        None => format!("Workspace {id} has the server's own daily limits"),
    };
    Ok(if daily_limit::set(&db, id, limit, &reason).await? {
        format!("{now}.")
    } else {
        format!("{now} already, so nothing changed.")
    })
}

/// The database, the Workspace, and the reason as the audit trail keeps it:
/// on one line.
async fn prepare(workspace: &str, reason: &str) -> Result<(PgPool, Uuid, String), Box<dyn Error>> {
    let reason = one_line(reason)?;
    let (db, id) = find(workspace).await?;
    Ok((db, id, reason))
}

/// The database, and the Workspace.
async fn find(workspace: &str) -> Result<(PgPool, Uuid), Box<dyn Error>> {
    let db = db::connect().await?;
    let id = sending::find_workspace(&mut *db.acquire().await?, workspace)
        .await?
        .ok_or("no Workspace has that ID, or has that Domain past Unverified")?;
    Ok((db, id))
}

/// The reason for a change to do with somebody's mail, as the audit trail keeps it.
fn about_mail(reason: &str) -> Result<String, Box<dyn Error>> {
    if audit::names_an_address(reason) {
        return Err("give a reason with no address in it, since the audit trail keeps it".into());
    }
    one_line(reason)
}

/// The reason as the audit trail keeps it.
fn one_line(reason: &str) -> Result<String, Box<dyn Error>> {
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    if reason.is_empty() {
        return Err("give a reason, for the audit trail".into());
    }
    Ok(reason)
}

async fn list_uncertain() -> Result<String, Box<dyn Error>> {
    let uncertain = deliver::list_uncertain(&db::connect().await?).await?;
    if uncertain.is_empty() {
        return Ok("No Delivery is uncertain.".into());
    }
    let lines: Vec<String> = uncertain.iter().map(ToString::to_string).collect();
    Ok(lines.join("\n"))
}

/// Settles the Delivery `named`, as `list-uncertain` and Postfix's log name
/// it.
async fn settle(named: &str, how: Settle, reason: &str) -> Result<String, Box<dyn Error>> {
    let reason = about_mail(reason)?;
    let (id, handover) = named
        .split_once(':')
        .and_then(|(id, handover)| Some((id.parse::<Uuid>().ok()?, handover.parse().ok()?)))
        .ok_or("name the Delivery as list-uncertain does, <Delivery ID>:<handover>")?;
    let acting = Actor::Operator(reason).into();
    let settled = deliver::settle(&db::connect().await?, id, handover, how, None, &acting).await?;
    if settled != Settling::Done {
        return Err(
            "nothing changed: that handover isn't uncertain, or isn't any more. \
             See list-uncertain."
                .into(),
        );
    }
    Ok(match how {
        Settle::Resend => format!("Delivery {id} is waiting, and will be handed over again."),
        Settle::Sent => format!("Delivery {id} is closed as sent."),
        Settle::NotSent => format!("Delivery {id} is closed as not sent."),
    })
}

async fn list_suppressed(workspace: &str) -> Result<String, Box<dyn Error>> {
    let (db, id) = find(workspace).await?;
    let suppressed = suppressed::list(&db, id).await?;
    if suppressed.is_empty() {
        return Ok(format!("Workspace {id} has no Suppressed addresses."));
    }
    let lines: Vec<String> = suppressed.iter().map(ToString::to_string).collect();
    Ok(lines.join("\n"))
}

async fn clear_suppressed(
    workspace: &str,
    address: &str,
    reason: &str,
) -> Result<String, Box<dyn Error>> {
    let reason = about_mail(reason)?;
    // As bin/operator gives it, since the server's own log keeps what is on the command line.
    let mut typed = String::new();
    if address == "-" {
        std::io::stdin().read_line(&mut typed)?;
    }
    let address = if address == "-" {
        typed.trim()
    } else {
        address
    };
    if address.is_empty() {
        return Err("give an address to clear".into());
    }
    let (db, id) = find(workspace).await?;
    let acting = Actor::Operator(reason).into();
    Ok(
        if suppressed::clear(&db, id, Which::Address(address), &acting).await? {
            format!("Workspace {id} may send to that address again.")
        } else {
            format!("That isn't a Suppressed address of Workspace {id}, so nothing changed.")
        },
    )
}

async fn add_own_domain(
    address: &str,
    sign_in_address: &str,
    name: &str,
    reason: &str,
) -> Result<String, Box<dyn Error>> {
    let reason = one_line(reason)?;
    let checks = state::checks(&Settings::from_env()?).map_err(|error| error.to_string())?;
    let db = db::connect().await?;
    let added = own_domain::add(&db, &checks, address, sign_in_address, name, &reason).await?;
    Ok(added.to_string())
}

async fn send_file(address: &str, path: &str) -> Result<String, Box<dyn Error>> {
    let raw = std::fs::read(path).map_err(|error| format!("couldn't read the file: {error}"))?;
    let settings = Settings::from_env()?;
    let storage = settings.storage().map_err(|error| error.to_string())?;
    let limits = settings.daily_limits;
    let db = db::connect().await?;
    let actor = Actor::Operator("send a message file".into());
    let raw = posthouse_mime::with_crlf(raw);
    let sent = deliver::send(&db, &storage, limits, &actor, address, raw).await;
    let delivery_id = sent.map_err(|refused| match &refused {
        // Only here, on his screen, is anybody named.
        Refused::Suppressed(who) => format!("{refused}: {}", who.0.join(", ")).into(),
        _ => Box::<dyn Error>::from(refused),
    })?;
    Ok(format!(
        "Delivery {delivery_id} is waiting. The server hands it to the outbound Postfix."
    ))
}

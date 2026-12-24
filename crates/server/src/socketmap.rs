//! What the two Postfix instances ask about recipients, through their
//! socketmap tables. The inbound one asks whether each recipient's Domain and
//! Address exist (docs/receiving-mail.md), and the outbound one whether each
//! one's mail comes back to us (docs/sending-mail.md).
//!
//! A request is a netstring holding a map name and a key, such as
//! `11:domain a.b,`, and the reply is a netstring holding a status and its
//! text: `OK <value>`, `NOTFOUND `, or `TEMP <reason>`, which Postfix turns
//! into a 4xx reply so the sender tries again later. Postfix keeps a
//! connection open for many requests.

use sqlx::PgPool;

use crate::address::BaseAddress;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// The longest request read. Postfix's keys are addresses, at most a few
/// hundred bytes.
const MAX_REQUEST: usize = 1024;

/// How long a lookup may take before Postfix is told to try again later.
/// Postfix waits on each one, and a recipient takes three, so a slow
/// database mustn't hold every SMTP session it has.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// What the server answers to one request.
#[derive(Debug, PartialEq, Eq)]
enum Reply {
    Found(String),
    NotFound,
    Temporary(&'static str),
}

impl Reply {
    fn text(&self) -> String {
        match self {
            Self::Found(value) => format!("OK {value}"),
            Self::NotFound => "NOTFOUND ".to_owned(),
            Self::Temporary(reason) => format!("TEMP {reason}"),
        }
    }
}

/// Answers Postfix's lookups on `listener` until `stop` turns true.
pub async fn serve(listener: TcpListener, db: PgPool, stop: watch::Receiver<bool>) {
    let mut stopping = stop.clone();
    loop {
        tokio::select! {
            biased;
            () = stopped(&mut stopping) => return,
            accepted = listener.accept() => match accepted {
                Ok((conn, _)) => {
                    tokio::spawn(answer(conn, db.clone(), stop.clone()));
                }
                Err(error) => {
                    // Such as running out of file handles, which fails
                    // again at once: wait, rather than spin.
                    tracing::warn!(%error, "couldn't accept a socketmap connection");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            },
        }
    }
}

/// Resolves once the server stops.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopping| *stopping).await;
}

/// Answers one connection's requests, in turn, until Postfix closes it, it
/// sends something that isn't a request, or the server stops.
async fn answer(conn: TcpStream, db: PgPool, mut stop: watch::Receiver<bool>) {
    let (read, mut write) = conn.into_split();
    let mut read = BufReader::new(read);
    loop {
        let request = tokio::select! {
            // Once the server stops, no further request is answered.
            biased;
            () = stopped(&mut stop) => return,
            request = read_netstring(&mut read) => request,
        };
        let Some(request) = request else { return };
        let reply = lookup(&db, &request).await.text();
        let netstring = format!("{}:{reply},", reply.len());
        if write.write_all(netstring.as_bytes()).await.is_err() {
            return;
        }
    }
}

/// Reads one netstring, or nothing at the end of the connection or on
/// anything malformed or too long.
async fn read_netstring(read: &mut (impl AsyncReadExt + Unpin)) -> Option<String> {
    let mut length = 0usize;
    let mut digits = 0;
    loop {
        let byte = read.read_u8().await.ok()?;
        match byte {
            b'0'..=b'9' if digits < 5 => {
                length = length * 10 + usize::from(byte - b'0');
                digits += 1;
            }
            b':' if digits > 0 => break,
            _ => return None,
        }
    }
    if length > MAX_REQUEST {
        return None;
    }
    let mut data = vec![0; length + 1];
    read.read_exact(&mut data).await.ok()?;
    if data.pop() != Some(b',') {
        return None;
    }
    String::from_utf8(data).ok()
}

async fn lookup(db: &PgPool, request: &str) -> Reply {
    let Some((map, key)) = request.split_once(' ') else {
        return Reply::NotFound;
    };
    let key = key.to_ascii_lowercase();
    let found = async {
        match map {
            "domain" => domain(db, &key).await,
            "mailbox" => mailbox(db, &key).await,
            "recipient" => recipient(db, &key).await,
            "receiving" => receiving(db, &key).await,
            _ => Ok(Reply::NotFound),
        }
    };
    match tokio::time::timeout(LOOKUP_TIMEOUT, found).await {
        Ok(Ok(reply)) => reply,
        Ok(Err(error)) => {
            tracing::warn!(%error, "couldn't answer a socketmap lookup");
            Reply::Temporary("lookup failed")
        }
        Err(_) => {
            tracing::warn!("a socketmap lookup took too long");
            Reply::Temporary("lookup timed out")
        }
    }
}

/// Mail is taken for a Domain that is Verified or later.
async fn domain(db: &PgPool, name: &str) -> sqlx::Result<Reply> {
    let taken = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM domains WHERE name = $1 AND stage <> 'unverified') AS "taken!""#,
        name
    )
    .fetch_one(db)
    .await?;
    Ok(if taken {
        Reply::Found(name.to_owned())
    } else {
        Reply::NotFound
    })
}

/// What is known of a recipient.
#[derive(Debug, PartialEq, Eq)]
enum Known {
    /// Its domain is Unverified, or not Posthouse's at all.
    NotTaken,
    /// Its Domain is Verified or later, but has no such Address.
    NoSuchAddress,
    /// Its Address exists at a Domain that is Verified or later.
    Address,
}

async fn known(db: &PgPool, recipient: &BaseAddress) -> sqlx::Result<Known> {
    let known = sqlx::query!(
        r#"SELECT d.id IS NOT NULL AS "domain!",
                  EXISTS (SELECT 1 FROM addresses a
                          WHERE a.domain_id = d.id AND a.local_part = $2) AS "address!"
           FROM (SELECT 1) AS one
           LEFT JOIN domains d ON d.name = $1 AND d.stage <> 'unverified'"#,
        recipient.domain,
        recipient.local_part
    )
    .fetch_one(db)
    .await?;
    Ok(match (known.domain, known.address) {
        (false, _) => Known::NotTaken,
        (true, false) => Known::NoSuchAddress,
        (true, true) => Known::Address,
    })
}

/// Postfix's list of the Addresses mail is taken for: the base Address.
async fn mailbox(db: &PgPool, key: &str) -> sqlx::Result<Reply> {
    let Some(recipient) = BaseAddress::of(key) else {
        return Ok(Reply::NotFound);
    };
    Ok(match known(db, &recipient).await? {
        Known::Address => Reply::Found(recipient.address()),
        Known::NoSuchAddress | Known::NotTaken => Reply::NotFound,
    })
}

/// Postfix's recipient access check, which refuses an unknown Address at a
/// Domain mail is taken for, in words of our own. Every other recipient is
/// left to the checks after it: Postfix refuses an Unverified or unknown
/// Domain's as relaying.
async fn recipient(db: &PgPool, key: &str) -> sqlx::Result<Reply> {
    let Some(recipient) = BaseAddress::of(key) else {
        return Ok(Reply::NotFound);
    };
    Ok(match known(db, &recipient).await? {
        Known::NoSuchAddress => Reply::Found("550 5.1.1 No such address".to_owned()),
        Known::Address | Known::NotTaken => Reply::NotFound,
    })
}

/// The outbound Postfix's question: whether this recipient's Domain is
/// Receiving, so its mail comes to us. Only the Domain counts, since at any
/// other the Address of the same name here gets no mail yet.
async fn receiving(db: &PgPool, key: &str) -> sqlx::Result<Reply> {
    // Postfix goes on to ask of the domain alone, and the names above it.
    let Some((_, domain)) = key.rsplit_once('@') else {
        return Ok(Reply::NotFound);
    };
    let receiving = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM domains WHERE name = $1 AND stage = 'receiving') AS "receiving!""#,
        domain
    )
    .fetch_one(db)
    .await?;
    Ok(if receiving {
        Reply::Found(domain.to_owned())
    } else {
        Reply::NotFound
    })
}

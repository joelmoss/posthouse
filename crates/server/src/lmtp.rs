//! The LMTP listener Postfix delivers accepted mail to (RFC 2033,
//! docs/receiving-mail.md). Each message goes to the ingest worker, and
//! Postfix gets one reply for each recipient after its data.
//!
//! The outbound Postfix's reports that it gave up on a message come to a second
//! listener ([`Lmtp::for_reports`], docs/sending-mail.md), which speaks the
//! same protocol, and which no mail from outside is ever sent to.
//!
//! Each listens on loopback, or Docker's bridge locally, with no
//! authentication: only Postfix may reach it.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;

use crate::delivery_report::Reports;
use crate::ingest::Ingest;

/// Postfix's `message_size_limit`, in bytes (edge/postfix/main.cf).
pub const POSTFIX_SIZE_LIMIT: usize = 50 * 1024 * 1024;
/// The largest message taken, in bytes: Postfix's limit, and room for the
/// headers Postfix and Rspamd add after Postfix checks it. Each message is
/// held whole in memory while it is delivered.
pub const MAX_SIZE: usize = POSTFIX_SIZE_LIMIT + 1024 * 1024;
/// The most messages delivered at once, as Postfix's transport allows.
pub const MAX_DELIVERIES: usize = 4;
/// The most recipients one transaction may name.
const MAX_RECIPIENTS: usize = 100;
/// The longest command line read, in bytes.
const MAX_COMMAND: u64 = 4096;
/// How much of a line of data is read at once, in bytes.
const DATA_CHUNK: u64 = 64 * 1024;
/// How long Postfix may stay silent before the connection is closed.
const IDLE: Duration = Duration::from_secs(5 * 60);

/// The listener, and the limits it keeps.
pub struct Lmtp {
    takes: Takes,
    max_size: usize,
    deliveries: Arc<Semaphore>,
}

/// What a listener's messages are, and what they are given to.
enum Takes {
    Mail(Ingest),
    Reports(Reports),
}

impl Lmtp {
    /// A listener for mail, which the inbound Postfix has accepted.
    pub fn new(ingest: Ingest) -> Self {
        Self::taking(Takes::Mail(ingest))
    }

    /// A listener for the outbound Postfix's own reports, and nothing else.
    pub fn for_reports(reports: Reports) -> Self {
        Self::taking(Takes::Reports(reports))
    }

    fn taking(takes: Takes) -> Self {
        Self {
            takes,
            max_size: MAX_SIZE,
            deliveries: Arc::new(Semaphore::new(MAX_DELIVERIES)),
        }
    }

    /// The same, taking messages of at most `bytes`.
    pub fn max_size(mut self, bytes: usize) -> Self {
        self.max_size = bytes;
        self
    }

    /// The same, delivering at most `count` messages at once.
    pub fn max_deliveries(mut self, count: usize) -> Self {
        self.deliveries = Arc::new(Semaphore::new(count));
        self
    }

    /// Takes Postfix's deliveries on `listener` until `stop` turns true,
    /// then waits for those under way to finish.
    pub async fn serve(self, listener: TcpListener, stop: watch::Receiver<bool>) {
        let this = Arc::new(self);
        let mut connections = JoinSet::new();
        let mut stopping = stop.clone();
        loop {
            tokio::select! {
                biased;
                () = stopped(&mut stopping) => break,
                accepted = listener.accept() => match accepted {
                    Ok((conn, _)) => {
                        connections.spawn(this.clone().answer(conn, stop.clone()));
                    }
                    Err(error) => {
                        tracing::warn!(%error, "couldn't accept an LMTP connection");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                },
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
        }
        while connections.join_next().await.is_some() {}
    }

    /// Answers one connection until Postfix quits or goes silent, or the
    /// server stops. A delivery under way finishes first; once the server
    /// stops, the next command, even one inside a transaction, is answered
    /// 421, and Postfix tries again later.
    async fn answer(self: Arc<Self>, conn: TcpStream, mut stop: watch::Receiver<bool>) {
        let (read, mut write) = conn.into_split();
        let mut read = BufReader::new(read);
        let mut session = Session::default();
        if write
            .write_all(b"220 posthouse LMTP ready\r\n")
            .await
            .is_err()
        {
            return;
        }
        loop {
            let line = tokio::select! {
                biased;
                () = stopped(&mut stop) => {
                    let _ = write.write_all(b"421 4.3.2 Shutting down\r\n").await;
                    return;
                }
                line = tokio::time::timeout(IDLE, read_command(&mut read)) => line,
            };
            let Ok(Some(line)) = line else { return };
            let reply = match self
                .command(&mut session, &line, &mut read, &mut write)
                .await
            {
                Step::Reply(reply) => reply,
                Step::Replied => continue,
                Step::Quit => {
                    let _ = write.write_all(b"221 2.0.0 Bye\r\n").await;
                    return;
                }
                Step::Close => return,
            };
            if write
                .write_all(format!("{reply}\r\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    }

    async fn command(
        &self,
        session: &mut Session,
        line: &str,
        read: &mut (impl AsyncBufRead + Unpin),
        write: &mut (impl AsyncWriteExt + Unpin),
    ) -> Step {
        let verb = line
            .split([' ', ':'])
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        let argument = line[verb.len().min(line.len())..].trim_start();
        match verb.as_str() {
            "LHLO" => {
                *session = Session {
                    greeted: true,
                    ..Session::default()
                };
                Step::Reply(format!(
                    "250-posthouse\r\n250-PIPELINING\r\n250-ENHANCEDSTATUSCODES\r\n\
                     250-8BITMIME\r\n250-SMTPUTF8\r\n250 SIZE {}",
                    self.max_size
                ))
            }
            "MAIL" => {
                if !session.greeted || session.mail {
                    return Step::Reply("503 5.5.1 Bad sequence of commands".into());
                }
                let Some((sender, params)) = keyword(argument, "FROM:").and_then(path) else {
                    return Step::Reply("501 5.5.4 Syntax: MAIL FROM:<address>".into());
                };
                // A report's envelope has no sender, so that nothing answers it.
                if matches!(self.takes, Takes::Reports(_)) && !sender.is_empty() {
                    tracing::warn!("refused mail that isn't a report, sent to where reports go");
                    return Step::Reply("550 5.7.1 Only reports are taken here".into());
                }
                let size = params.split_whitespace().find_map(|param| {
                    let (name, value) = param.split_once('=')?;
                    name.eq_ignore_ascii_case("SIZE")
                        .then(|| value.parse::<u64>().ok())
                        .flatten()
                });
                if size.is_some_and(|size| size > self.max_size as u64) {
                    return Step::Reply("552 5.3.4 Message too big".into());
                }
                session.mail = true;
                Step::Reply("250 2.1.0 Ok".into())
            }
            "RCPT" => {
                if !session.mail {
                    return Step::Reply("503 5.5.1 Bad sequence of commands".into());
                }
                let address = keyword(argument, "TO:")
                    .and_then(path)
                    .map(|(address, _)| address)
                    .filter(|address| !address.is_empty());
                let Some(address) = address else {
                    return Step::Reply("501 5.1.3 Syntax: RCPT TO:<address>".into());
                };
                if session.recipients.len() >= MAX_RECIPIENTS {
                    return Step::Reply("452 4.5.3 Too many recipients".into());
                }
                session.recipients.push(address.to_owned());
                Step::Reply("250 2.1.5 Ok".into())
            }
            "DATA" => {
                if session.recipients.is_empty() {
                    return Step::Reply("503 5.5.1 Bad sequence of commands".into());
                }
                let Ok(_permit) = self.deliveries.clone().try_acquire_owned() else {
                    tracing::warn!("refused a delivery: too many at once");
                    return Step::Reply("451 4.3.2 Too many deliveries at once".into());
                };
                if write.write_all(b"354 Go ahead\r\n").await.is_err() {
                    return Step::Close;
                }
                let Ok(Some(data)) = read_data(read, self.max_size).await else {
                    return Step::Close;
                };
                let recipients = std::mem::take(&mut session.recipients);
                session.mail = false;
                let replies: Vec<String> = match data {
                    Data::TooBig => {
                        tracing::warn!("refused a message over the size limit");
                        vec!["552 5.3.4 Message too big".to_owned(); recipients.len()]
                    }
                    Data::Message(raw) => match &self.takes {
                        Takes::Mail(ingest) => ingest.deliver(raw, &recipients).await,
                        // It goes to the Mailbox of the Delivery it names,
                        // whoever it is addressed to.
                        Takes::Reports(reports) => vec![reports.take(raw).await; recipients.len()],
                    }
                    .into_iter()
                    .map(|outcome| outcome.reply().to_owned())
                    .collect(),
                };
                let text: String = replies.iter().map(|r| format!("{r}\r\n")).collect();
                if write.write_all(text.as_bytes()).await.is_err() {
                    return Step::Close;
                }
                Step::Replied
            }
            "RSET" => {
                session.mail = false;
                session.recipients.clear();
                Step::Reply("250 2.0.0 Ok".into())
            }
            "NOOP" => Step::Reply("250 2.0.0 Ok".into()),
            "QUIT" => Step::Quit,
            "VRFY" => Step::Reply("252 2.5.0 Cannot verify".into()),
            _ => Step::Reply("500 5.5.2 Unknown command".into()),
        }
    }
}

/// What a connection has been told so far.
#[derive(Default)]
struct Session {
    greeted: bool,
    mail: bool,
    recipients: Vec<String>,
}

/// What follows a command.
enum Step {
    Reply(String),
    /// The replies are written already.
    Replied,
    Quit,
    Close,
}

/// A message's data.
enum Data {
    Message(Bytes),
    TooBig,
}

/// Resolves once the server stops.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopping| *stopping).await;
}

/// What follows `keyword`, such as `FROM:`, in any case.
fn keyword<'a>(text: &'a str, keyword: &str) -> Option<&'a str> {
    let head = text.get(..keyword.len())?;
    head.eq_ignore_ascii_case(keyword)
        .then(|| text[keyword.len()..].trim_start())
}

/// `<address> params`, as the address and the params. The address may be
/// empty, as a bounce's sender is. A `>` inside a quoted local part, such as
/// `"joel+news>2026"@example.com`, doesn't end it.
fn path(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix('<')?;
    let (mut quoted, mut escaped) = (false, false);
    for (i, c) in rest.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '>' if !quoted => return Some((&rest[..i], rest[i + 1..].trim())),
            _ => {}
        }
    }
    None
}

/// One command line without its line ending, or nothing at the end of the
/// connection or on a line too long or not UTF-8.
async fn read_command(read: &mut (impl AsyncBufRead + Unpin)) -> Option<String> {
    let mut line = Vec::new();
    read.take(MAX_COMMAND)
        .read_until(b'\n', &mut line)
        .await
        .ok()?;
    if line.last() != Some(&b'\n') {
        return None;
    }
    line.pop();
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line).ok()
}

/// A message's data, up to the line holding only a dot, with the dots that
/// begin its lines unstuffed. Past `max_size`, the rest is read and thrown
/// away. Nothing if the connection ends or goes silent first.
async fn read_data(
    read: &mut (impl AsyncBufRead + Unpin),
    max_size: usize,
) -> std::io::Result<Option<Data>> {
    let mut data = Vec::new();
    let mut too_big = false;
    let mut line_start = true;
    let mut chunk = Vec::new();
    loop {
        chunk.clear();
        let mut limited = (&mut *read).take(DATA_CHUNK);
        let Ok(count) = tokio::time::timeout(IDLE, limited.read_until(b'\n', &mut chunk)).await
        else {
            return Ok(None);
        };
        if count? == 0 {
            return Ok(None);
        }
        let mut bytes = &chunk[..];
        if line_start {
            if bytes == b".\r\n" || bytes == b".\n" {
                break;
            }
            if bytes.first() == Some(&b'.') {
                bytes = &bytes[1..];
            }
        }
        line_start = chunk.last() == Some(&b'\n');
        if too_big {
            continue;
        }
        if data.len() + bytes.len() > max_size {
            too_big = true;
            data = Vec::new();
            continue;
        }
        data.extend_from_slice(bytes);
    }
    Ok(Some(if too_big {
        Data::TooBig
    } else {
        Data::Message(Bytes::from(data))
    }))
}

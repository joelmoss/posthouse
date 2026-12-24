//! Handing a message to the outbound Postfix, over SMTP (docs/sending-mail.md).
//!
//! It comes in two steps, so the caller always knows how far a failure got.
//! [`Outbound::open`] names the sender and every recipient: if it fails,
//! nobody is sent the message. [`Accepted::give`] then gives the message.
//! Postfix takes it only once it has read the line that ends it, so a failure
//! before that line is sent still means nobody is sent it. After that, only
//! Postfix's answer can say: without one, the error is [`Error::Lost`].
//!
//! A client of our own, like the LMTP listener on the way in, rather than a
//! crate: it speaks to one known server on loopback, with no TLS or sign-in,
//! and a crate's `send` hides which of the two steps failed.
//!
//! Postfix's replies repeat addresses, so an error holds only their codes.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

/// How long Postfix may take to accept the sender and every recipient, and
/// then to read the message.
const STEP: Duration = Duration::from_secs(60);
/// How long it may take to answer once it has the message. With the steps
/// before, less than a job's time limit.
const ANSWER: Duration = Duration::from_secs(150);
/// The longest reply line read, in bytes.
const MAX_REPLY: u64 = 4096;

/// Where the outbound Postfix listens.
#[derive(Clone, Debug)]
pub struct Outbound {
    address: Arc<str>,
}

/// What went wrong, with no address in it.
#[derive(Debug)]
pub enum Error {
    /// The connection failed, or Postfix took too long, while doing this.
    /// Postfix doesn't have the message.
    Connection {
        doing: &'static str,
        error: std::io::Error,
    },
    /// Postfix refused this, and doesn't have the message.
    Refused { what: &'static str, reply: Reply },
    /// The whole message was given, and no answer came that can be read.
    /// Postfix may or may not have it.
    Lost(std::io::Error),
}

impl Error {
    /// Whether trying again would get the same answer: a 5xx reply.
    pub fn is_permanent(&self) -> bool {
        matches!(self, Self::Refused { reply, .. } if (500..600).contains(&reply.code))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connection { doing, error } => {
                write!(
                    f,
                    "the connection to the outbound Postfix failed while {doing}: {error}"
                )
            }
            Self::Refused { what, reply } => {
                write!(f, "the outbound Postfix refused {what}: {reply}")
            }
            Self::Lost(error) => {
                write!(
                    f,
                    "the outbound Postfix was given the message, and its answer was lost: {error}"
                )
            }
        }
    }
}

impl std::error::Error for Error {}

/// A reply's codes, such as `550 5.1.1`. Its text isn't kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub code: u16,
    /// Its enhanced status code (RFC 3463), if it has one.
    pub status: Option<String>,
}

impl fmt::Display for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.code)?;
        match &self.status {
            Some(status) => write!(f, " {status}"),
            None => Ok(()),
        }
    }
}

/// A connection on which Postfix has accepted the sender and every
/// recipient, and waits for the message.
pub struct Accepted {
    connection: Connection,
}

impl Outbound {
    /// The outbound Postfix at this host and port.
    pub fn at(address: &str) -> Self {
        Self {
            address: address.into(),
        }
    }

    /// Connects, and names the sender and every recipient of a message.
    /// Postfix is asked for the message only if it accepts them all, so if
    /// it refuses one, nobody is sent it.
    ///
    /// Any report Postfix writes about the message gives `envelope_id` back
    /// (RFC 3461). It may hold only printable ASCII, with no `+` or `=`.
    pub async fn open(
        &self,
        sender: &str,
        recipients: &[String],
        envelope_id: &str,
        message: &[u8],
    ) -> Result<Accepted, Error> {
        within(
            STEP,
            "naming the recipients",
            self.name(sender, recipients, envelope_id, message),
        )
        .await
    }

    async fn name(
        &self,
        sender: &str,
        recipients: &[String],
        envelope_id: &str,
        message: &[u8],
    ) -> Result<Accepted, Error> {
        let stream = TcpStream::connect(&*self.address)
            .await
            .map_err(failed("connecting"))?;
        let (read, write) = stream.into_split();
        let mut connection = Connection {
            read: BufReader::new(read),
            write: BufWriter::new(write),
        };
        connection.expect("the connection", 220).await?;
        connection
            .ask("the greeting", "EHLO posthouse", 250)
            .await?;
        let mut mail = format!(
            "MAIL FROM:<{sender}> SIZE={} ENVID={envelope_id}",
            message.len()
        );
        if !message.is_ascii() {
            mail.push_str(" BODY=8BITMIME");
        }
        // Only for an address that needs it: Postfix returns such a message
        // when the recipient's server can't take one.
        if !sender.is_ascii() || !recipients.iter().all(|address| address.is_ascii()) {
            mail.push_str(" SMTPUTF8");
        }
        connection.ask("the sender", &mail, 250).await?;
        for recipient in recipients {
            connection
                .ask("a recipient", &format!("RCPT TO:<{recipient}>"), 250)
                .await?;
        }
        connection.ask("the message", "DATA", 354).await?;
        Ok(Accepted { connection })
    }
}

impl Accepted {
    /// Gives Postfix the message, whose lines end in CRLF, and returns the
    /// ID Postfix queued it under. From here Postfix has it, and tries until
    /// its own queue gives up. After any error but [`Error::Lost`], it
    /// doesn't have it.
    pub async fn give(mut self, message: &[u8]) -> Result<Option<String>, Error> {
        within(STEP, "giving the message", async {
            self.connection
                .write_message(message)
                .await
                .map_err(failed("giving the message"))
        })
        .await?;
        // From the first byte of the line that ends it, Postfix may have it.
        let answered = tokio::time::timeout(ANSWER, async {
            self.connection.write.write_all(b".\r\n").await?;
            self.connection.write.flush().await?;
            self.connection.reply().await
        });
        let (code, text) = answered
            .await
            .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
            .map_err(Error::Lost)?;
        // It has answered, so a goodbye that fails changes nothing.
        let _ = self.connection.write_line("QUIT").await;
        match code {
            200..300 => Ok(queue_id(&text)),
            400..600 => Err(refused("the message", code, &text)),
            _ => Err(Error::Lost(std::io::ErrorKind::InvalidData.into())),
        }
    }
}

/// Runs `step`, as a failed connection if it takes longer than `limit`.
async fn within<T>(
    limit: Duration,
    doing: &'static str,
    step: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::time::timeout(limit, step)
        .await
        .unwrap_or_else(|_| Err(failed(doing)(std::io::ErrorKind::TimedOut.into())))
}

fn failed(doing: &'static str) -> impl Fn(std::io::Error) -> Error {
    move |error| Error::Connection { doing, error }
}

struct Connection {
    read: BufReader<OwnedReadHalf>,
    write: BufWriter<OwnedWriteHalf>,
}

impl Connection {
    /// Sends a command, and fails unless the reply has the `wanted` code.
    async fn ask(&mut self, what: &'static str, line: &str, wanted: u16) -> Result<(), Error> {
        self.write_line(line).await.map_err(failed("asking"))?;
        self.expect(what, wanted).await
    }

    async fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        self.write.write_all(line.as_bytes()).await?;
        self.write.write_all(b"\r\n").await?;
        self.write.flush().await
    }

    /// Reads a reply, and fails unless it has the `wanted` code, saying
    /// goodbye first.
    async fn expect(&mut self, what: &'static str, wanted: u16) -> Result<(), Error> {
        let (code, text) = self.reply().await.map_err(failed("waiting for a reply"))?;
        if code == wanted {
            return Ok(());
        }
        let _ = self.write_line("QUIT").await;
        Err(refused(what, code, &text))
    }

    /// A reply's code, and the text of its last line.
    async fn reply(&mut self) -> std::io::Result<(u16, String)> {
        loop {
            let mut line = Vec::new();
            (&mut self.read)
                .take(MAX_REPLY)
                .read_until(b'\n', &mut line)
                .await?;
            if line.last() != Some(&b'\n') {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end();
            let code = line.get(..3).and_then(|code| code.parse().ok());
            match (code, line.as_bytes().get(3)) {
                // More lines follow.
                (Some(_), Some(b'-')) => {}
                (Some(code), None) => return Ok((code, String::new())),
                (Some(code), Some(b' ')) => return Ok((code, line[4..].to_owned())),
                _ => return Err(std::io::ErrorKind::InvalidData.into()),
            }
        }
    }

    /// Writes the message, a dot put before each line that starts with one,
    /// but not the line that ends it.
    async fn write_message(&mut self, message: &[u8]) -> std::io::Result<()> {
        for line in message.split_inclusive(|&byte| byte == b'\n') {
            if line.first() == Some(&b'.') {
                self.write.write_all(b".").await?;
            }
            self.write.write_all(line).await?;
        }
        if !message.ends_with(b"\r\n") {
            self.write.write_all(b"\r\n").await?;
        }
        self.write.flush().await
    }
}

fn refused(what: &'static str, code: u16, text: &str) -> Error {
    let status = text.split(' ').next().filter(|word| is_status(word));
    Error::Refused {
        what,
        reply: Reply {
            code,
            status: status.map(str::to_owned),
        },
    }
}

/// Whether a word is an enhanced status code, such as `5.1.1`.
pub(crate) fn is_status(word: &str) -> bool {
    let mut parts = 0;
    for part in word.split('.') {
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        parts += 1;
    }
    parts == 3
}

/// The queue ID in `2.0.0 Ok: queued as <id>`. Only letters and digits, as
/// Postfix's are, since it is logged.
fn queue_id(text: &str) -> Option<String> {
    let (_, id) = text.rsplit_once("queued as ")?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| id.to_owned())
}

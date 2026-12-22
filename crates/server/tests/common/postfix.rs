//! A stand-in for the outbound Postfix, which keeps what it is handed.

use posthouse_server::outbound::Outbound;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

/// A message it was given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handed {
    /// The whole MAIL command.
    pub mail: String,
    pub recipients: Vec<String>,
    /// As the server meant it, with the dots SMTP adds taken off.
    pub message: String,
}

/// What it does once it is asked to take a message (`DATA`).
#[derive(Clone, Copy, Debug, Default)]
pub enum OnData {
    /// Reads the message, and takes it.
    #[default]
    Take,
    /// Never answers, so it is given nothing.
    Silent,
    /// Asks for the message once told to, and takes it.
    Wait,
    /// Asks for the message, then reads none of it.
    Deaf,
    /// Asks for the message, then closes the connection.
    Close,
    /// Reads the message, then gives this reply.
    Reply(&'static str),
    /// Reads the message, then closes the connection.
    CloseAfter,
    /// Reads the message, then gives this reply once told to.
    Hold(&'static str),
}

/// How it takes a message.
pub const TAKEN: &str = "250 2.0.0 Ok: queued as 4jtsmw4D7PzBYjv";

#[derive(Default)]
struct Kept {
    handed: Vec<Handed>,
    /// The recipient refused, and the codes of the reply.
    refusing: Option<(String, String)>,
    on_data: OnData,
    asked: usize,
    goodbyes: usize,
}

pub struct Postfix {
    pub outbound: Outbound,
    kept: Arc<Mutex<Kept>>,
    go_on: Arc<Notify>,
}

impl Postfix {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let outbound = Outbound::at(&listener.local_addr().unwrap().to_string());
        let kept = Arc::<Mutex<Kept>>::default();
        let go_on = Arc::<Notify>::default();
        tokio::spawn({
            let (kept, go_on) = (kept.clone(), go_on.clone());
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(answer(stream, kept.clone(), go_on.clone()));
                }
            }
        });
        Self {
            outbound,
            kept,
            go_on,
        }
    }

    /// Refuses this recipient from now on, with these codes, or none.
    pub fn refuse(&self, refusal: Option<(&str, &str)>) {
        self.kept.lock().unwrap().refusing =
            refusal.map(|(recipient, codes)| (recipient.to_owned(), codes.to_owned()));
    }

    /// What it does with messages from now on.
    pub fn on_data(&self, on_data: OnData) {
        self.kept.lock().unwrap().on_data = on_data;
    }

    /// Lets [`OnData::Hold`] or [`OnData::Wait`] go on.
    pub fn go_on(&self) {
        self.go_on.notify_one();
    }

    /// Waits until it has been asked to take this many messages.
    pub async fn until_asked(&self, count: usize) {
        self.until(|kept| kept.asked >= count).await;
    }

    /// Waits until it has been given this many whole messages.
    pub async fn until_handed(&self, count: usize) {
        self.until(|kept| kept.handed.len() >= count).await;
    }

    /// Waits until the server has read its answer to this many messages.
    pub async fn until_goodbyes(&self, count: usize) {
        self.until(|kept| kept.goodbyes >= count).await;
    }

    async fn until(&self, done: impl Fn(&Kept) -> bool) {
        for _ in 0..500 {
            if done(&self.kept.lock().unwrap()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the outbound Postfix's stand-in waited too long");
    }

    /// Every whole message it has been given, whatever it answered.
    pub fn handed(&self) -> Vec<Handed> {
        self.kept.lock().unwrap().handed.clone()
    }
}

async fn answer(stream: TcpStream, kept: Arc<Mutex<Kept>>, go_on: Arc<Notify>) -> Option<()> {
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    write.write_all(b"220 out.test ESMTP\r\n").await.ok()?;
    let (mut mail, mut recipients) = (String::new(), Vec::new());
    loop {
        let line = line(&mut read).await?;
        let reply = if line.starts_with("EHLO ") {
            "250-out.test\r\n250 8BITMIME".to_owned()
        } else if line.starts_with("MAIL ") {
            mail = line;
            "250 2.1.0 Ok".to_owned()
        } else if let Some(address) = line.strip_prefix("RCPT TO:") {
            let address = address.trim_matches(['<', '>']).to_owned();
            let refusing = kept.lock().unwrap().refusing.clone();
            match refusing {
                Some((refused, codes)) if refused == address => {
                    format!("{codes} <{address}>: Recipient address rejected")
                }
                _ => {
                    recipients.push(address);
                    "250 2.1.5 Ok".to_owned()
                }
            }
        } else if line == "DATA" {
            let on_data = kept.lock().unwrap().on_data;
            kept.lock().unwrap().asked += 1;
            match on_data {
                OnData::Silent => std::future::pending::<()>().await,
                OnData::Wait => go_on.notified().await,
                _ => {}
            }
            write.write_all(b"354 Go ahead\r\n").await.ok()?;
            match on_data {
                OnData::Deaf => std::future::pending::<()>().await,
                OnData::Close => return None,
                _ => {}
            }
            let mut message = String::new();
            loop {
                let line = self::line(&mut read).await?;
                if line == "." {
                    break;
                }
                message.push_str(line.strip_prefix('.').unwrap_or(&line));
                message.push_str("\r\n");
            }
            kept.lock().unwrap().handed.push(Handed {
                mail: std::mem::take(&mut mail),
                recipients: std::mem::take(&mut recipients),
                message,
            });
            match on_data {
                OnData::CloseAfter => return None,
                OnData::Reply(reply) => reply.to_owned(),
                OnData::Hold(reply) => {
                    go_on.notified().await;
                    reply.to_owned()
                }
                _ => TAKEN.to_owned(),
            }
        } else if line == "QUIT" {
            kept.lock().unwrap().goodbyes += 1;
            return None;
        } else {
            return None;
        };
        write
            .write_all(format!("{reply}\r\n").as_bytes())
            .await
            .ok()?;
    }
}

/// A line without its CRLF, or nothing once the connection ends.
async fn line(read: &mut (impl AsyncBufReadExt + Unpin)) -> Option<String> {
    let mut line = String::new();
    read.read_line(&mut line).await.ok()?;
    line.strip_suffix("\r\n").map(str::to_owned)
}

//! A stand-in for the outbound Postfix, which keeps what it is handed.

use posthouse_server::outbound::Outbound;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// A message it was given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handed {
    /// The whole MAIL command.
    pub mail: String,
    pub recipients: Vec<String>,
    /// As the server meant it, with the dots SMTP adds taken off.
    pub message: String,
}

#[derive(Default)]
struct Kept {
    handed: Vec<Handed>,
    refusing: Option<String>,
}

pub struct Postfix {
    pub outbound: Outbound,
    kept: Arc<Mutex<Kept>>,
}

impl Postfix {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let outbound = Outbound::at(&listener.local_addr().unwrap().to_string());
        let kept = Arc::<Mutex<Kept>>::default();
        tokio::spawn({
            let kept = kept.clone();
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(answer(stream, kept.clone()));
                }
            }
        });
        Self { outbound, kept }
    }

    /// Refuses this recipient from now on, or none.
    pub fn refuse(&self, recipient: Option<&str>) {
        self.kept.lock().unwrap().refusing = recipient.map(str::to_owned);
    }

    /// Every message it has been given.
    pub fn handed(&self) -> Vec<Handed> {
        self.kept.lock().unwrap().handed.clone()
    }
}

async fn answer(stream: TcpStream, kept: Arc<Mutex<Kept>>) -> Option<()> {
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
            if kept.lock().unwrap().refusing.as_ref() == Some(&address) {
                format!("550 5.1.1 <{address}>: Recipient address rejected")
            } else {
                recipients.push(address);
                "250 2.1.5 Ok".to_owned()
            }
        } else if line == "DATA" {
            write.write_all(b"354 Go ahead\r\n").await.ok()?;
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
            "250 2.0.0 Ok: queued as 4jtsmw4D7PzBYjv".to_owned()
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

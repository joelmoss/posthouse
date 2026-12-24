//! Having Rspamd score what is sent (docs/sending-mail.md). It is given a
//! copy over HTTP once Postfix has the message, so whatever it thinks, it can
//! neither change the message nor refuse it. Nor is it told the envelope,
//! which it would log.

use std::fmt::Display;
use std::time::Duration;

use bytes::Bytes;
use serde::Deserialize;

/// How long it may take. A `deliver` job waits for it, and has a limit of its
/// own.
const TIMEOUT: Duration = Duration::from_secs(10);

/// Rspamd's scanning worker.
#[derive(Clone, Debug)]
pub struct Rspamd {
    client: reqwest::Client,
    url: String,
}

/// What it made of a message.
#[derive(Debug, Deserialize)]
pub struct Verdict {
    pub score: f64,
    /// What it would have done, such as `no action` or `reject`.
    pub action: String,
}

impl Rspamd {
    /// The scanning worker at this host and port.
    pub fn at(address: &str) -> reqwest::Result<Self> {
        Ok(Self {
            // Straight to it: a proxy set for the server isn't for this.
            client: reqwest::Client::builder()
                .timeout(TIMEOUT)
                .no_proxy()
                .build()?,
            url: format!("http://{address}/checkv2"),
        })
    }

    /// Scores a message. Rspamd logs its own line about it, under this name.
    pub async fn score(&self, name: impl Display, message: Bytes) -> reqwest::Result<Verdict> {
        self.client
            .post(&self.url)
            .header("Queue-Id", name.to_string())
            // As mail of one's own, whose text counts and not how it came.
            .header("User", "posthouse")
            .body(message)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }
}

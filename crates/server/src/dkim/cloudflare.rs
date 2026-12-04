//! Publishing DKIM keys through Cloudflare's API, in the
//! `posthousemail.net` zone, with a token that can only edit DNS in that
//! zone.

use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use url::Url;

use super::{PublishFailed, Publisher};

/// Cloudflare's API.
pub const API: &str = "https://api.cloudflare.com/client/v4/";

/// How long one request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest string a TXT record holds (RFC 1035); a longer value is sent
/// as several.
const TXT_STRING: usize = 255;

pub struct Cloudflare {
    client: reqwest::Client,
    api: Url,
    token: String,
    zone_id: String,
}

/// The parts of Cloudflare's answers used here.
#[derive(Deserialize)]
struct Answer {
    success: bool,
    #[serde(default)]
    errors: Vec<ApiError>,
    #[serde(default)]
    result: Value,
}

#[derive(Deserialize)]
struct ApiError {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct Found {
    id: String,
}

impl Cloudflare {
    /// Through the API at `api`, such as [`API`], editing the zone
    /// `zone_id` with `token`.
    pub fn new(
        api: Url,
        token: String,
        zone_id: String,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()?;
        Ok(Self {
            client,
            api,
            token,
            zone_id,
        })
    }

    fn url(&self, path: &str) -> Result<Url, PublishFailed> {
        self.api
            .join(&format!("zones/{}/{path}", self.zone_id))
            .map_err(|_| PublishFailed("Cloudflare's API address isn't valid".into()))
    }

    /// Sends a request and reads Cloudflare's answer, in words of our own
    /// and Cloudflare's errors, never the token.
    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Value, PublishFailed> {
        let response = request
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|error| {
                PublishFailed(if error.is_timeout() {
                    "Cloudflare took too long to answer".into()
                } else {
                    "couldn't reach Cloudflare".into()
                })
            })?;
        let status = response.status();
        let answer: Answer = response.json().await.map_err(|_| {
            PublishFailed(format!(
                "Cloudflare answered {status} with something unreadable"
            ))
        })?;
        if !status.is_success() || !answer.success {
            let errors: Vec<String> = answer
                .errors
                .iter()
                .map(|error| format!("{} {}", error.code, error.message))
                .collect();
            return Err(PublishFailed(format!(
                "Cloudflare answered {status}: {}",
                errors.join("; ")
            )));
        }
        Ok(answer.result)
    }

    /// The IDs of the TXT records at `name`.
    async fn records(&self, name: &str) -> Result<Vec<String>, PublishFailed> {
        let mut url = self.url("dns_records")?;
        url.query_pairs_mut()
            .append_pair("type", "TXT")
            .append_pair("name.exact", name)
            .append_pair("match", "all")
            .append_pair("per_page", "100");
        let result = self.send(self.client.get(url)).await?;
        let found: Vec<Found> = serde_json::from_value(result)
            .map_err(|_| PublishFailed("Cloudflare's list of records was unreadable".into()))?;
        Ok(found.into_iter().map(|found| found.id).collect())
    }

    async fn delete(&self, id: &str) -> Result<(), PublishFailed> {
        let url = self.url(&format!("dns_records/{id}"))?;
        self.send(self.client.delete(url)).await?;
        Ok(())
    }
}

/// A TXT value as Cloudflare takes it: quoted strings of at most 255
/// bytes, such as `"v=DKIM1; …" "…"`. A DKIM record is plain ASCII.
pub fn quoted(value: &str) -> String {
    value
        .as_bytes()
        .chunks(TXT_STRING)
        .map(|chunk| format!("\"{}\"", String::from_utf8_lossy(chunk)))
        .collect::<Vec<_>>()
        .join(" ")
}

impl Publisher for Cloudflare {
    fn publish<'a>(
        &'a self,
        name: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<(), PublishFailed>> {
        Box::pin(async move {
            let body = json!({
                "type": "TXT",
                "name": name,
                "content": quoted(value),
                "ttl": 1,
                "comment": "A Posthouse Domain's DKIM key",
            });
            let found = self.records(name).await?;
            // One record: the first found is overwritten, and any others,
            // such as from an earlier try, removed.
            match found.split_first() {
                None => {
                    let url = self.url("dns_records")?;
                    self.send(self.client.post(url).json(&body)).await?;
                }
                Some((first, rest)) => {
                    let url = self.url(&format!("dns_records/{first}"))?;
                    self.send(self.client.put(url).json(&body)).await?;
                    for id in rest {
                        self.delete(id).await?;
                    }
                }
            }
            Ok(())
        })
    }

    fn remove<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(), PublishFailed>> {
        Box::pin(async move {
            for id in self.records(name).await? {
                self.delete(&id).await?;
            }
            Ok(())
        })
    }
}

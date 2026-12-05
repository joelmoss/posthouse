//! The seam every request goes through. `ReqwestTransport` sends it over
//! HTTPS; the tests put a fake server here. Headers are set above the seam,
//! so a transport only carries them.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

/// A future a transport returns.
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// One request. Its `Debug` shows the method and path only, since the
/// headers carry a token and the body may carry a password.
#[derive(Clone)]
pub struct Request {
    pub method: Method,
    /// From `/v1/` on, such as `/v1/me`.
    pub path: String,
    pub query: Vec<(String, String)>,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    /// A JSON body.
    pub body: Option<Vec<u8>>,
}

impl Request {
    /// The value of a header, by its name in any case.
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} {}", self.method, self.path)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Response {
    pub status: u16,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// The value of a header, by its name in any case.
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }
}

fn find_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// The request didn't get an answer: no network, a timeout, or a broken
/// connection.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("no answer: {0}")]
pub struct TransportError(pub String);

/// Sends requests to the server.
pub trait Transport: Send + Sync + 'static {
    fn send(&self, request: Request) -> BoxFuture<Result<Response, TransportError>>;
}

/// HTTPS through `reqwest`, with rustls and the platform's certificate
/// verifier.
pub struct ReqwestTransport {
    client: reqwest::Client,
    /// Such as `https://posthouse.email`, with no `/` at the end.
    server_url: String,
}

impl ReqwestTransport {
    pub fn new(server_url: &str) -> Result<ReqwestTransport, TransportError> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| TransportError(e.without_url().to_string()))?;
        Ok(ReqwestTransport {
            client,
            server_url: server_url.trim_end_matches('/').to_owned(),
        })
    }
}

impl Transport for ReqwestTransport {
    fn send(&self, request: Request) -> BoxFuture<Result<Response, TransportError>> {
        let method = match request.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
        };
        let mut builder = self
            .client
            .request(method, format!("{}{}", self.server_url, request.path))
            .query(&request.query);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        if let Some(body) = request.body {
            builder = builder
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body);
        }
        // Errors drop the URL: its query can hold a cursor, which is fine,
        // but nothing in a log should need checking.
        let failed = |e: reqwest::Error| TransportError(e.without_url().to_string());
        Box::pin(async move {
            let response = builder.send().await.map_err(failed)?;
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .filter_map(|(name, value)| {
                    Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
                })
                .collect();
            let body = response.bytes().await.map_err(failed)?.to_vec();
            Ok(Response {
                status,
                headers,
                body,
            })
        })
    }
}

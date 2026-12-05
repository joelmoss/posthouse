//! The seam every request goes through. `ReqwestTransport` sends it over
//! HTTPS; the tests put a fake server here. Headers are set above the seam,
//! so a transport only carries them.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use futures::Stream;

/// A future a transport returns.
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// A download's body, a chunk at a time. An error cuts it off.
pub type BodyStream = Pin<Box<dyn Stream<Item = Result<Vec<u8>, TransportError>> + Send + 'static>>;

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
    /// How long this request may take, in place of the transport's own
    /// limit.
    pub timeout: Option<Duration>,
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

/// An answer whose body comes a chunk at a time, so a download that is cut
/// off keeps what it got.
pub struct Streamed {
    pub status: u16,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: BodyStream,
}

impl Streamed {
    /// The value of a header, by its name in any case.
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header(&self.headers, name)
    }

    /// The whole body, as a [`Response`].
    pub async fn collect(self) -> Result<Response, TransportError> {
        use futures::TryStreamExt;
        let body = self.body.try_concat().await?;
        Ok(Response {
            status: self.status,
            headers: self.headers,
            body,
        })
    }
}

/// Sends requests to the server.
pub trait Transport: Send + Sync + 'static {
    fn send(&self, request: Request) -> BoxFuture<Result<Response, TransportError>>;

    /// Sends a request whose answer may be large, such as a raw message,
    /// and gives its body as it comes. By default, the whole answer comes
    /// as one chunk.
    fn download(&self, request: Request) -> BoxFuture<Result<Streamed, TransportError>> {
        let answer = self.send(request);
        Box::pin(async move {
            let response = answer.await?;
            Ok(Streamed {
                status: response.status,
                headers: response.headers,
                body: Box::pin(futures::stream::iter([Ok(response.body)])),
            })
        })
    }
}

/// HTTPS through `reqwest`, with rustls and the platform's certificate
/// verifier. Answers may come compressed with gzip or zstd.
pub struct ReqwestTransport {
    client: reqwest::Client,
    /// Such as `https://posthouse.email`, with no `/` at the end.
    server_url: String,
}

impl ReqwestTransport {
    /// Refuses a server URL that isn't `https`, so no password or token goes
    /// in clear (sync spec, section 1). Only a loopback host (`localhost`,
    /// `127.0.0.1` or `::1`), as the local stack and the tests use, may be
    /// `http`.
    pub fn new(server_url: &str) -> Result<ReqwestTransport, TransportError> {
        let https = check_url(server_url)?;
        let client = reqwest::Client::builder()
            .https_only(https)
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

/// Whether the server URL is `https`; an error unless it is, or is `http`
/// to a loopback host.
fn check_url(server_url: &str) -> Result<bool, TransportError> {
    let url = reqwest::Url::parse(server_url)
        .map_err(|e| TransportError(format!("the server URL can't be read: {e}")))?;
    // The URL parser lowers a host's case and writes IP addresses one way,
    // with brackets round IPv6.
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match url.scheme() {
        "https" => Ok(true),
        "http" if loopback => Ok(false),
        scheme => Err(TransportError(format!(
            "the server URL must be https, not {scheme}"
        ))),
    }
}

impl ReqwestTransport {
    fn build(&self, request: Request) -> reqwest::RequestBuilder {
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
        if let Some(timeout) = request.timeout {
            builder = builder.timeout(timeout);
        }
        builder
    }
}

impl Transport for ReqwestTransport {
    fn download(&self, request: Request) -> BoxFuture<Result<Streamed, TransportError>> {
        let builder = self.build(request);
        let failed = |e: reqwest::Error| TransportError(e.without_url().to_string());
        Box::pin(async move {
            let response = builder.send().await.map_err(failed)?;
            let status = response.status().as_u16();
            let headers = headers(&response);
            // Ends after the first error, which cuts the body off.
            let body = futures::stream::unfold(Some(response), move |response| async move {
                let mut response = response?;
                match response.chunk().await {
                    Ok(Some(chunk)) => Some((Ok(chunk.to_vec()), Some(response))),
                    Ok(None) => None,
                    Err(e) => Some((Err(failed(e)), None)),
                }
            });
            Ok(Streamed {
                status,
                headers,
                body: Box::pin(body),
            })
        })
    }

    fn send(&self, request: Request) -> BoxFuture<Result<Response, TransportError>> {
        let builder = self.build(request);
        // Errors drop the URL: its query can hold a cursor, which is fine,
        // but nothing in a log should need checking.
        let failed = |e: reqwest::Error| TransportError(e.without_url().to_string());
        Box::pin(async move {
            let response = builder.send().await.map_err(failed)?;
            let status = response.status().as_u16();
            let headers = headers(&response);
            let body = response.bytes().await.map_err(failed)?.to_vec();
            Ok(Response {
                status,
                headers,
                body,
            })
        })
    }
}

/// A response's headers, names in lower case. Values that aren't text are
/// left out.
fn headers(response: &reqwest::Response) -> Vec<(String, String)> {
    response
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_is_allowed_and_http_only_to_a_loopback_host() {
        assert_eq!(check_url("https://posthouse.email"), Ok(true));
        assert_eq!(check_url("https://posthouse.localhost/"), Ok(true));
        assert_eq!(check_url("http://localhost:3000"), Ok(false));
        assert_eq!(check_url("http://127.0.0.1:1"), Ok(false));
        assert_eq!(check_url("http://[::1]:8080"), Ok(false));
        assert!(check_url("http://posthouse.email").is_err());
        assert!(check_url("http://127.0.0.2").is_err());
        assert!(check_url("http://localhost.example.com").is_err());
        assert!(check_url("ftp://localhost").is_err());
        assert!(check_url("posthouse.email").is_err());
        assert!(ReqwestTransport::new("http://posthouse.email").is_err());
    }

    #[test]
    fn a_request_with_its_own_timeout_is_sent_with_it() {
        let transport = ReqwestTransport::new("https://posthouse.email").unwrap();
        let request = |timeout| Request {
            method: Method::Post,
            path: "/v1/auth/refresh".into(),
            query: Vec::new(),
            headers: Vec::new(),
            body: None,
            timeout,
        };

        let short = transport.build(request(Some(Duration::from_secs(15))));
        let plain = transport.build(request(None));

        assert_eq!(
            short.build().unwrap().timeout(),
            Some(&Duration::from_secs(15))
        );
        assert_eq!(plain.build().unwrap().timeout(), None);
    }
}

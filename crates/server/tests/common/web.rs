//! The website as a browser sees it: pages, forms and the session cookie.

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use posthouse_server::state::Settings;
use serde_json::Value;
use tower::ServiceExt;

/// The cookie that names a Website session.
pub const SESSION_COOKIE: &str = "__Host-session";

/// What those who sign up in tests call themselves.
pub const NAME: &str = "Joel Moss";

pub struct Page {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub text: String,
}

impl Page {
    /// Where a redirect goes.
    pub fn location(&self) -> &str {
        self.headers
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_else(|| panic!("no Location ({}): {}", self.status, self.text))
    }

    /// The session cookie this answer sets, as `name=value` to send back.
    pub fn session(&self) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter_map(|cookie| cookie.split(';').next())
            .find(|pair| {
                pair.strip_prefix(SESSION_COOKIE)
                    .and_then(|rest| rest.strip_prefix('='))
                    .is_some_and(|value| !value.is_empty())
            })
            .map(str::to_owned)
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.text)
            .unwrap_or_else(|_| panic!("not JSON ({}): {}", self.status, self.text))
    }
}

/// The website's own origin, which a browser sends on its posts.
pub fn origin() -> String {
    Settings::default().origin.origin().ascii_serialization()
}

pub async fn load(app: &Router, request: Request<Body>) -> Page {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Page {
        status,
        headers,
        text: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

fn with_session(
    builder: axum::http::request::Builder,
    session: Option<&str>,
) -> axum::http::request::Builder {
    match session {
        Some(cookie) => builder.header(header::COOKIE, cookie),
        None => builder,
    }
}

/// Opens a page, as a browser following a link.
pub async fn get_page(app: &Router, path: &str, session: Option<&str>) -> Page {
    let request = with_session(Request::builder().uri(path), session)
        .header("sec-fetch-site", "same-origin")
        .body(Body::empty())
        .unwrap();
    load(app, request).await
}

/// Submits a form on one of the website's own pages.
pub async fn submit(
    app: &Router,
    path: &str,
    fields: &[(&str, &str)],
    session: Option<&str>,
) -> Page {
    submit_from(app, path, fields, session, &origin()).await
}

/// Submits a form from a page at `from`.
pub async fn submit_from(
    app: &Router,
    path: &str,
    fields: &[(&str, &str)],
    session: Option<&str>,
    from: &str,
) -> Page {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish();
    let request = with_session(Request::builder().method("POST").uri(path), session)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::ORIGIN, from)
        .body(Body::from(body))
        .unwrap();
    load(app, request).await
}

/// Sends JSON as the website's passkey script does.
pub async fn post_script(app: &Router, path: &str, body: Value, session: Option<&str>) -> Page {
    let request = with_session(Request::builder().method("POST").uri(path), session)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ORIGIN, origin())
        .body(Body::from(body.to_string()))
        .unwrap();
    load(app, request).await
}

/// Signs up through the website's form, which must succeed. The session
/// cookie it sets.
pub async fn sign_up(app: &Router, address: &str, password: &str) -> String {
    let page = submit(
        app,
        "/sign-up",
        &[("name", NAME), ("address", address), ("password", password)],
        None,
    )
    .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.text);
    page.session().expect("a session cookie")
}

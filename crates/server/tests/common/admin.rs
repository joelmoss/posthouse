//! The admin pages, as `tailscale serve` passes requests on to them.

use super::web::{Page, load};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use posthouse_server::admin::{self, Settings};
use posthouse_server::state::{AppState, Settings as ServerSettings};
use sqlx::PgPool;

pub const ORIGIN: &str = "https://mx1.example.ts.net:8443";
pub const OPERATOR: &str = "operator@example.com";
/// Someone else who is allowed in.
pub const COLLEAGUE: &str = "colleague@example.com";

pub fn settings() -> Settings {
    Settings {
        socket: "/nowhere".into(),
        origin: ORIGIN.into(),
        logins: vec![OPERATOR.into(), COLLEAGUE.into()],
    }
}

pub fn pages(db: &PgPool) -> Router {
    pages_at(db, ORIGIN)
}

/// The pages, served at this address.
pub fn pages_at(db: &PgPool, origin: &str) -> Router {
    let state = AppState::new(db.clone(), ServerSettings::default()).expect("valid settings");
    let origin = origin.into();
    admin::router(
        state,
        Settings {
            origin,
            ..settings()
        },
    )
}

/// A request as `tailscale serve` passes it on from this person.
pub fn from(login: &str, method: &str, path: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header("tailscale-user-login", login)
        .header("x-forwarded-for", "100.64.0.7")
}

pub async fn open(db: &PgPool, path: &str) -> Page {
    let request = from(OPERATOR, "GET", path).body(Body::empty()).unwrap();
    load(&pages(db), request).await
}

/// Submits a form with these fields, as this person.
pub async fn submit(
    db: &PgPool,
    login: &str,
    path: &str,
    fields: &[(&str, &str)],
    origin: Option<&str>,
) -> Page {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish();
    let mut request =
        from(login, "POST", path).header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(origin) = origin {
        request = request.header(header::ORIGIN, origin);
    }
    load(&pages(db), request.body(Body::from(body)).unwrap()).await
}

/// Submits a form that holds a reason, and the state its page showed if it names one.
pub async fn post_reason(
    db: &PgPool,
    path: &str,
    reason: &str,
    seen: Option<&str>,
    origin: Option<&str>,
) -> Page {
    let mut fields = vec![("reason", reason)];
    fields.extend(seen.map(|seen| ("seen", seen)));
    submit(db, OPERATOR, path, &fields, origin).await
}

/// Asserts that the page has each of these, one after another.
#[track_caller]
pub fn assert_in_order(page: &Page, wanted: &[&str]) {
    let mut rest = page.text.as_str();
    for wanted in wanted {
        let Some((_, after)) = rest.split_once(wanted) else {
            panic!("no {wanted:?} where it should be: {}", page.text);
        };
        rest = after;
    }
}

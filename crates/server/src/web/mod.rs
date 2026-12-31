//! The website, posthouse.email: pages rendered by the server from the
//! templates in `web/templates`, and a small script for passkeys.
//!
//! Every post must come from the website's own pages. Browsers say where a
//! request comes from in `Origin` or `Sec-Fetch-Site`, so a form on another
//! site can't post here with the visitor's session cookie. A post that says
//! neither is refused too.

mod domains;
mod home;
mod mailboxes;
mod passkeys;
pub mod session;
mod sign_in;
mod sign_up;

use askama::Template;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, ORIGIN, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};

use crate::db;
use crate::problem::DATABASE_RETRY_AFTER;
use crate::state::AppState;

/// Forms and the passkey script send little.
pub(crate) const BODY_LIMIT: usize = 16 * 1024;

/// The website's routes.
pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/", get(home::home))
        .route("/sign-out", post(home::sign_out))
        .route("/sign-in", get(sign_in::form).post(sign_in::with_password))
        .route("/sign-up", get(sign_up::form).post(sign_up::submit))
        .route("/sign-up/passkey", get(sign_up::passkey))
        .route("/domains/{id}", get(domains::page))
        .route("/domains/{id}/check", post(domains::check_now))
        .route(
            "/mailboxes/{id}",
            get(mailboxes::page).post(mailboxes::rename),
        )
        .route("/passkeys/add", get(passkeys::add_page))
        .route("/passkeys/begin", post(passkeys::begin))
        .route("/passkeys/finish", post(passkeys::finish))
        .route(
            "/sign-in/passkey/begin",
            post(crate::auth::passkeys::begin_sign_in),
        )
        .route("/sign-in/passkey/finish", post(passkeys::sign_in))
        .route("/assets/passkeys.js", get(passkey_script))
        .route("/assets/records.js", get(records_script))
        .route(
            "/.well-known/apple-app-site-association",
            get(apple_app_site_association),
        )
        .merge(look())
        .layer(middleware::from_fn_with_state(state, same_origin))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
}

/// The stylesheet, icons and word mark every page uses, the admin pages'
/// too.
pub(crate) fn look() -> Router<AppState> {
    Router::new()
        .route("/assets/site.css", get(stylesheet))
        .route("/favicon.ico", get(favicon_ico))
        .route("/assets/favicon.svg", get(favicon_svg))
        .route("/apple-touch-icon.png", get(touch_icon))
        .route("/assets/lockup.svg", get(lockup))
}

/// Refuses a post from anywhere but the website's own pages.
async fn same_origin(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let safe = matches!(*request.method(), Method::GET | Method::HEAD);
    if !safe && !from_own_page(request.headers(), &state.website_origin) {
        return PageError::new(StatusCode::FORBIDDEN, "That form came from another site.")
            .into_response();
    }
    next.run(request).await
}

/// Whether a post came from a page at `origin`, as the browser says.
pub(crate) fn from_own_page(headers: &HeaderMap, origin: &str) -> bool {
    if let Some(sender) = headers.get(ORIGIN) {
        return sender.as_bytes() == origin.as_bytes();
    }
    // Browsers send Origin on every post, and Sec-Fetch-Site too. A post
    // that says neither is refused, so the check never rests on a guess.
    headers
        .get("sec-fetch-site")
        .is_some_and(|site| matches!(site.as_bytes(), b"same-origin" | b"none"))
}

async fn stylesheet() -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "text/css; charset=utf-8"),
            (CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../../../../web/assets/site.css"),
    )
}

async fn passkey_script() -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../../../../web/assets/passkeys.js"),
    )
}

/// The icons and word mark are built by `brand/build.py`.
/// Browsers ask for `/favicon.ico` and `/apple-touch-icon.png` on their own,
/// so those two live at the root.
const BRAND_CACHE: &str = "public, max-age=86400";

async fn favicon_ico() -> impl IntoResponse {
    (
        [(CONTENT_TYPE, "image/x-icon"), (CACHE_CONTROL, BRAND_CACHE)],
        include_bytes!("../../../../brand/web/favicon.ico").as_slice(),
    )
}

async fn favicon_svg() -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "image/svg+xml"),
            (CACHE_CONTROL, BRAND_CACHE),
        ],
        include_bytes!("../../../../brand/web/favicon.svg").as_slice(),
    )
}

async fn touch_icon() -> impl IntoResponse {
    (
        [(CONTENT_TYPE, "image/png"), (CACHE_CONTROL, BRAND_CACHE)],
        include_bytes!("../../../../brand/web/apple-touch-icon.png").as_slice(),
    )
}

/// The mark and word mark for the masthead, in `currentColor`: the
/// stylesheet paints it through a mask, so one file serves both themes.
async fn lockup() -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "image/svg+xml"),
            (CACHE_CONTROL, BRAND_CACHE),
        ],
        include_bytes!("../../../../brand/wordmark/lockup.svg").as_slice(),
    )
}

/// The Mac app's ID: the team ID, then the bundle ID, as `apple/project.yml`
/// sets them. A change to either there must change this too.
const MAC_APP_ID: &str = "B898J443L9.email.posthouse.mac";

/// Names the apps that may use passkeys for this domain, so the Mac app's
/// passkey sheet offers the passkeys made on the website. Apple's devices
/// fetch it, through Apple's cache or, for posthouse.localhost in developer
/// mode, straight from here. It must be JSON and never a redirect.
async fn apple_app_site_association() -> impl IntoResponse {
    let file = serde_json::json!({ "webcredentials": { "apps": [MAC_APP_ID] } });
    ([(CONTENT_TYPE, "application/json")], file.to_string())
}

async fn records_script() -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../../../../web/assets/records.js"),
    )
}

#[derive(Template)]
#[template(path = "add_passkey.html")]
struct AddPasskeyPage {
    after_sign_up: bool,
    /// Where to go once the passkey is added or skipped.
    next: String,
}

/// Renders a page, or a plain error if the template can't be rendered.
pub(crate) fn render(page: &impl Template) -> Response {
    match page.render() {
        Ok(html) => Html(html).into_response(),
        Err(error) => PageError::internal(error).into_response(),
    }
}

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorPage {
    message: &'static str,
}

/// A page that couldn't be shown, and why, for the visitor.
#[derive(Debug)]
pub struct PageError {
    status: StatusCode,
    message: &'static str,
}

impl PageError {
    /// The database can't be reached.
    pub const UNAVAILABLE: Self = Self::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "Posthouse is busy. Try again in a moment.",
    );

    pub const fn new(status: StatusCode, message: &'static str) -> Self {
        Self { status, message }
    }

    /// Something went wrong on our side. The details go to the log.
    pub fn internal(error: impl std::fmt::Display) -> Self {
        tracing::error!("{error}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Something went wrong on our side. Try again in a moment.",
        )
    }
}

impl From<sqlx::Error> for PageError {
    fn from(error: sqlx::Error) -> Self {
        if !db::is_unreachable(&error) {
            return Self::internal(error);
        }
        tracing::error!("{error}");
        Self::UNAVAILABLE
    }
}

impl IntoResponse for PageError {
    fn into_response(self) -> Response {
        let page = ErrorPage {
            message: self.message,
        };
        let html = page.render().unwrap_or_else(|_| self.message.to_owned());
        let mut response = (self.status, Html(html)).into_response();
        if self.status == StatusCode::SERVICE_UNAVAILABLE {
            let headers = response.headers_mut();
            headers.insert(RETRY_AFTER, HeaderValue::from(DATABASE_RETRY_AFTER));
        }
        response
    }
}

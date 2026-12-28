//! The HTTP routes: the API under `/v1`, the health check and the website.

use axum::Router;
use axum::extract::{DefaultBodyLimit, MatchedPath, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use std::time::Duration;
use tower_http::compression::CompressionLayer;
use tower_http::trace::{DefaultOnResponse, TraceLayer};
use tracing::Level;

use crate::problem::Problem;
use crate::state::AppState;
use crate::{actions, auth, live, me, raw, sync, uploads, web};

/// Requests to the API are small. Only an upload may be larger, and it checks its own size.
const API_BODY_LIMIT: usize = 64 * 1024;

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .nest("/auth", auth::routes())
        .route("/me", get(me::me))
        .route("/mailboxes/{mailbox_id}/labels", get(sync::labels))
        .route("/mailboxes/{mailbox_id}/messages", get(sync::messages))
        .route("/mailboxes/{mailbox_id}/changes", get(sync::changes))
        .route("/mailboxes/{mailbox_id}/actions", post(actions::apply_all))
        // With gzip or zstd, when the request allows it.
        .layer(CompressionLayer::new())
        // Downloads aren't compressed, so a Range counts bytes of the
        // message itself.
        .route(
            "/mailboxes/{mailbox_id}/raw/{hash}",
            get(raw::message).head(uploads::held).put(uploads::upload),
        )
        .route("/mailboxes/{mailbox_id}/raw/{hash}/body", get(raw::body))
        .route(
            "/mailboxes/{mailbox_id}/raw/{hash}/parts/{part}",
            get(raw::part),
        )
        .route("/live", get(live::live))
        .fallback(async || Problem::not_found())
        .method_not_allowed_fallback(async || Problem::method_not_allowed())
        .layer(middleware::from_fn(require_app_version))
        .layer(DefaultBodyLimit::max(API_BODY_LIMIT));

    logged(
        Router::new()
            .route("/health", get(health))
            .nest("/v1", api)
            .merge(web::routes(state.clone()))
            .with_state(state),
    )
}

/// Logs one line per request: method, route, status and duration. Never
/// headers, bodies or query strings, which carry tokens, passwords and mail,
/// and never the path a route matched, such as
/// `/v1/mailboxes/{mailbox_id}/raw/{hash}`, whose hash would tell anyone
/// reading the logs which messages a Mailbox holds. Only a path no route
/// matched is logged as it came.
pub(crate) fn logged(router: Router) -> Router {
    router.layer(
        TraceLayer::new_for_http()
            .make_span_with(|request: &Request| {
                let path = match request.extensions().get::<MatchedPath>() {
                    Some(route) => route.as_str(),
                    None => request.uri().path(),
                };
                tracing::info_span!("request", method = %request.method(), path)
            })
            .on_request(())
            .on_response(DefaultOnResponse::new().level(Level::INFO)),
    )
}

/// For monitoring: healthy while Postgres answers within two seconds.
async fn health(State(state): State<AppState>) -> StatusCode {
    let answer = tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query("SELECT 1").execute(&state.db),
    );
    match answer.await {
        Ok(Ok(_)) => StatusCode::OK,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// Every API request names the app and its version, such as
/// `mac 1.4.0 (212)` (docs/specs/sync-protocol.md, section 1). No version is
/// too old yet, so nothing answers `426` until one is.
async fn require_app_version(request: Request, next: Next) -> Result<Response, Problem> {
    let valid = request
        .headers()
        .get("posthouse-app")
        .and_then(|value| value.to_str().ok())
        .is_some_and(is_app_version);
    if !valid {
        return Err(Problem::bad_request());
    }
    Ok(next.run(request).await)
}

fn is_app_version(value: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut parts = value.splitn(3, ' ');
    let (Some(app), Some(version), Some(build)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let semver: Vec<&str> = version.split('.').collect();
    matches!(app, "mac" | "ios")
        && semver.len() == 3
        && semver.iter().all(|part| digits(part))
        && build
            .strip_prefix('(')
            .and_then(|b| b.strip_suffix(')'))
            .is_some_and(digits)
}

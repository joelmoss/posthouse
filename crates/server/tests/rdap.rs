//! Looking up a domain's age through the registries' RDAP servers, found
//! through IANA's list, against a stand-in registry served here.

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use posthouse_server::checks::Rdap;
use posthouse_server::checks::rdap::{Registration, Registries};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use url::Url;

/// Serves IANA's list, naming this server for `.example` and `.co.uk`, and a
/// registry with a few domains. Returns its address and how many times the
/// list was fetched.
async fn registry() -> (Url, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let fetched = Arc::new(AtomicUsize::new(0));
    let counter = fetched.clone();
    let list = json!({
        "version": "1.0",
        "services": [
            [["example"], [format!("{base}rdap")]],
            [["uk", "co.uk"], [format!("{base}uk/")]],
        ]
    });
    let app = Router::new()
        .route(
            "/dns.json",
            get(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                let list = list.clone();
                async move { axum::Json(list) }
            }),
        )
        .route(
            "/rdap/domain/{name}",
            get(|axum::extract::Path(name): axum::extract::Path<String>| async move {
                match name.as_str() {
                    "old.example" => axum::Json(json!({
                        "objectClassName": "domain",
                        "events": [
                            { "eventAction": "last changed", "eventDate": "2024-05-01T00:00:00Z" },
                            { "eventAction": "registration", "eventDate": "1999-03-04T05:06:07Z" }
                        ]
                    }))
                    .into_response(),
                    "naive.example" => axum::Json(json!({
                        "events": [{ "eventAction": "registration", "eventDate": "2003-02-01T00:00:00" }]
                    }))
                    .into_response(),
                    "undated.example" => {
                        axum::Json(json!({ "objectClassName": "domain" })).into_response()
                    }
                    "broken.example" => StatusCode::BAD_GATEWAY.into_response(),
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }),
        )
        .route(
            "/uk/domain/{name}",
            get(|| async {
                axum::Json(json!({
                    "events": [{ "eventAction": "registration", "eventDate": "2001-01-01T00:00:00Z" }]
                }))
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (Url::parse(&format!("{base}dns.json")).unwrap(), fetched)
}

#[tokio::test]
async fn a_registry_says_when_a_domain_was_registered() {
    let (list, fetched) = registry().await;
    let registries = Registries::new(list).unwrap();

    assert_eq!(
        registries.registration("old.example").await,
        Ok(Registration::On("1999-03-04T05:06:07Z".parse().unwrap()))
    );
    assert_eq!(
        registries.registration("example.co.uk").await,
        Ok(Registration::On("2001-01-01T00:00:00Z".parse().unwrap()))
    );
    // No time zone: taken as UTC.
    assert_eq!(
        registries.registration("naive.example").await,
        Ok(Registration::On("2003-02-01T00:00:00Z".parse().unwrap()))
    );
    assert_eq!(
        registries.registration("undated.example").await,
        Ok(Registration::NoDate)
    );
    assert_eq!(
        registries.registration("missing.example").await,
        Ok(Registration::NotFound)
    );
    assert_eq!(
        registries.registration("example.org").await,
        Ok(Registration::NoServer)
    );
    assert!(registries.registration("broken.example").await.is_err());
    // IANA's list is kept, not fetched for each lookup.
    assert_eq!(fetched.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_list_that_cannot_be_fetched_is_a_failure_to_retry() {
    let (list, _) = registry().await;
    let registries = Registries::new(list.join("/missing.json").unwrap()).unwrap();

    assert!(registries.registration("old.example").await.is_err());
}

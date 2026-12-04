//! Publishing DKIM keys through Cloudflare's API, against a stand-in for
//! its DNS records endpoints served here.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use posthouse_server::dkim::Publisher;
use posthouse_server::dkim::cloudflare::{Cloudflare, quoted};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use url::Url;

const ZONE: &str = "zone123";
const TOKEN: &str = "a-secret-token";
const NAME: &str = "ph1.0190a4e2-7c1d-7000-8000-000000000001.dkim.posthousemail.net";

/// The zone's TXT records: ID, name and content.
#[derive(Clone, Default)]
struct Zone {
    records: Arc<Mutex<Vec<(String, String, String)>>>,
    next: Arc<Mutex<u32>>,
    /// Answer every request with this error.
    failing: Arc<Mutex<bool>>,
}

impl Zone {
    fn add(&self, name: &str, content: &str) -> String {
        let mut next = self.next.lock().unwrap();
        *next += 1;
        let id = format!("rec{next}");
        self.records
            .lock()
            .unwrap()
            .push((id.clone(), name.to_owned(), content.to_owned()));
        id
    }

    fn at(&self, name: &str) -> Vec<String> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, n, _)| n == name)
            .map(|(_, _, content)| content.clone())
            .collect()
    }
}

fn ok(result: Value) -> Response {
    axum::Json(json!({ "success": true, "errors": [], "messages": [], "result": result }))
        .into_response()
}

/// Refuses a request without the token, or to another zone, or any request
/// while the zone is failing.
fn refused(zone: &Zone, headers: &HeaderMap, zone_id: &str) -> Option<Response> {
    if *zone.failing.lock().unwrap() {
        let body = json!({ "success": false, "errors": [{ "code": 10000, "message": "Authentication error" }], "result": null });
        return Some((StatusCode::FORBIDDEN, axum::Json(body)).into_response());
    }
    let bearer = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok());
    (bearer != Some(&format!("Bearer {TOKEN}")) || zone_id != ZONE)
        .then(|| StatusCode::UNAUTHORIZED.into_response())
}

async fn list(
    State(zone): State<Zone>,
    headers: HeaderMap,
    Path(zone_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Some(refused) = refused(&zone, &headers, &zone_id) {
        return refused;
    }
    assert_eq!(query.get("type").map(String::as_str), Some("TXT"));
    let name = query.get("name.exact").expect("an exact name");
    let found: Vec<Value> = zone
        .records
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, n, _)| n == name)
        .map(|(id, name, content)| json!({ "id": id, "type": "TXT", "name": name, "content": content }))
        .collect();
    ok(json!(found))
}

async fn create(
    State(zone): State<Zone>,
    headers: HeaderMap,
    Path(zone_id): Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Some(refused) = refused(&zone, &headers, &zone_id) {
        return refused;
    }
    assert_eq!(body["type"], "TXT");
    let id = zone.add(
        body["name"].as_str().unwrap(),
        body["content"].as_str().unwrap(),
    );
    ok(json!({ "id": id }))
}

async fn overwrite(
    State(zone): State<Zone>,
    headers: HeaderMap,
    Path((zone_id, id)): Path<(String, String)>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Some(refused) = refused(&zone, &headers, &zone_id) {
        return refused;
    }
    let mut records = zone.records.lock().unwrap();
    let Some(record) = records.iter_mut().find(|(i, _, _)| *i == id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    record.1 = body["name"].as_str().unwrap().to_owned();
    record.2 = body["content"].as_str().unwrap().to_owned();
    ok(json!({ "id": id }))
}

async fn delete(
    State(zone): State<Zone>,
    headers: HeaderMap,
    Path((zone_id, id)): Path<(String, String)>,
) -> Response {
    if let Some(refused) = refused(&zone, &headers, &zone_id) {
        return refused;
    }
    zone.records.lock().unwrap().retain(|(i, _, _)| *i != id);
    ok(json!({ "id": id }))
}

/// Serves the stand-in API, and gives the publisher using it.
async fn cloudflare() -> (Cloudflare, Zone) {
    let zone = Zone::default();
    let app = Router::new()
        .route(
            "/client/v4/zones/{zone}/dns_records",
            get(list).post(create),
        )
        .route(
            "/client/v4/zones/{zone}/dns_records/{id}",
            put(overwrite).delete(delete),
        )
        .with_state(zone.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = Url::parse(&format!(
        "http://{}/client/v4/",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let publisher = Cloudflare::new(api, TOKEN.into(), ZONE.into()).unwrap();
    (publisher, zone)
}

/// A DKIM record as long as a 2048-bit key's.
fn long_record() -> String {
    format!("v=DKIM1; k=rsa; p={}", "A".repeat(392))
}

#[test]
fn a_long_value_is_sent_as_quoted_strings_of_at_most_255_bytes() {
    let record = long_record();
    let sent = quoted(&record);
    let strings: Vec<&str> = sent
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap()
        .split("\" \"")
        .collect();
    assert_eq!(strings.len(), 2);
    assert_eq!(strings[0].len(), 255);
    assert_eq!(strings.concat(), record);
    assert_eq!(quoted("v=DKIM1"), "\"v=DKIM1\"");
}

#[tokio::test]
async fn publishing_creates_the_record() {
    let (cloudflare, zone) = cloudflare().await;

    cloudflare.publish(NAME, &long_record()).await.unwrap();

    assert_eq!(zone.at(NAME), [quoted(&long_record())]);
}

#[tokio::test]
async fn publishing_again_leaves_one_record_with_the_new_value() {
    let (cloudflare, zone) = cloudflare().await;
    // Two left by earlier tries, and another name's, which stays.
    zone.add(NAME, "\"v=DKIM1; k=rsa; p=OLD1\"");
    zone.add(NAME, "\"v=DKIM1; k=rsa; p=OLD2\"");
    zone.add("ph2.other.dkim.posthousemail.net", "\"v=DKIM1; p=KEEP\"");

    cloudflare
        .publish(NAME, "v=DKIM1; k=rsa; p=NEW")
        .await
        .unwrap();

    assert_eq!(zone.at(NAME), ["\"v=DKIM1; k=rsa; p=NEW\""]);
    assert_eq!(
        zone.at("ph2.other.dkim.posthousemail.net"),
        ["\"v=DKIM1; p=KEEP\""]
    );
}

#[tokio::test]
async fn removing_deletes_every_record_at_the_name_and_none_is_fine() {
    let (cloudflare, zone) = cloudflare().await;
    zone.add(NAME, "\"one\"");
    zone.add(NAME, "\"two\"");
    zone.add("ph2.other.dkim.posthousemail.net", "\"keep\"");

    cloudflare.remove(NAME).await.unwrap();
    cloudflare.remove(NAME).await.unwrap();

    assert!(zone.at(NAME).is_empty());
    assert_eq!(zone.at("ph2.other.dkim.posthousemail.net"), ["\"keep\""]);
}

#[tokio::test]
async fn a_refusal_says_what_cloudflare_said_but_never_the_token() {
    let (cloudflare, zone) = cloudflare().await;
    *zone.failing.lock().unwrap() = true;

    let error = cloudflare.publish(NAME, "v=DKIM1").await.unwrap_err();

    assert!(error.0.contains("403"), "{error}");
    assert!(error.0.contains("Authentication error"), "{error}");
    assert!(!error.0.contains(TOKEN), "{error}");
}

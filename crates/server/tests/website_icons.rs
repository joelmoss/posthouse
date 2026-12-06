//! The website's icons and word mark, built by `brand/build.py`.

use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{Request, StatusCode};
use posthouse_server::http::router;
use posthouse_server::state::{AppState, Settings};
use sqlx::PgPool;
use tower::ServiceExt;

async fn get(path: &str) -> (StatusCode, String, Vec<u8>) {
    // The icons need no database.
    let db = PgPool::connect_lazy("postgres://posthouse@127.0.0.1:1/none").unwrap();
    let response = router(AppState::new(db, Settings::default()).unwrap())
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let kind = response.headers()[CONTENT_TYPE]
        .to_str()
        .unwrap()
        .to_owned();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, kind, body.to_vec())
}

#[tokio::test]
async fn serves_the_brand_icons() {
    let icons = [
        (
            "/favicon.ico",
            "image/x-icon",
            "../../brand/web/favicon.ico",
        ),
        (
            "/assets/favicon.svg",
            "image/svg+xml",
            "../../brand/web/favicon.svg",
        ),
        (
            "/apple-touch-icon.png",
            "image/png",
            "../../brand/web/apple-touch-icon.png",
        ),
        (
            "/assets/lockup.svg",
            "image/svg+xml",
            "../../brand/wordmark/lockup.svg",
        ),
    ];
    for (path, expected_kind, file) in icons {
        let (status, kind, body) = get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(kind, expected_kind, "{path}");
        let on_disk = std::fs::read(format!("{}/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        assert_eq!(body, on_disk, "{path}");
    }
}

#[tokio::test]
async fn pages_link_the_icons() {
    let (status, _, body) = get("/sign-in").await;
    assert_eq!(status, StatusCode::OK);
    let page = String::from_utf8(body).unwrap();
    for link in [
        r#"<link rel="icon" href="/favicon.ico" sizes="32x32">"#,
        r#"<link rel="icon" href="/assets/favicon.svg" type="image/svg+xml">"#,
        r#"<link rel="apple-touch-icon" href="/apple-touch-icon.png">"#,
    ] {
        assert!(page.contains(link), "{link}");
    }
}

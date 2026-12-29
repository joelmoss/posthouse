//! Reviews opened as the domain checks do, and decided as a person does.

use posthouse_server::audit::{self, Actor};
use posthouse_server::checks;
use posthouse_server::checks::reviews::{Decided, Decision, Reason};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub async fn domain(db: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM domains")
        .fetch_one(db)
        .await
        .unwrap()
}

/// Opens a Review of the one Domain, on a transaction of the caller's.
pub async fn open_on(conn: &mut PgConnection, domain: Uuid, reason: Reason) {
    checks::reviews::raise(conn, domain, reason, json!({}))
        .await
        .unwrap();
}

/// Opens a Review of the one Domain.
pub async fn open(db: &PgPool, reason: Reason) -> Uuid {
    let domain = domain(db).await;
    let mut tx = audit::begin(db, &Actor::Operator("tests".into()).into())
        .await
        .unwrap();
    open_on(&mut tx, domain, reason).await;
    tx.commit().await.unwrap();
    sqlx::query_scalar("SELECT id FROM domain_reviews ORDER BY raised_at DESC LIMIT 1")
        .fetch_one(db)
        .await
        .unwrap()
}

pub async fn decide(db: &PgPool, review: Uuid, decision: Decision) -> Decided {
    let acting = Actor::Operator("ann@example.net: we have talked".into()).into();
    checks::reviews::decide(db, review, decision, &acting)
        .await
        .unwrap()
}

pub async fn clear(db: &PgPool, review: Uuid) {
    assert_eq!(decide(db, review, Decision::Clear).await, Decided::Done);
}

pub async fn decide_against(db: &PgPool, review: Uuid) {
    assert_eq!(decide(db, review, Decision::Against).await, Decided::Done);
}

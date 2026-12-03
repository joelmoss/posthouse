//! Reviews: what the domain checks found that a person should look at. M2's
//! review page resolves them; until then each is logged as a warning, and
//! read with SQL.

use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

/// Why a Domain needs a review.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// Listed by Spamhaus as an abused legitimate domain: let through.
    DblAbused,
    /// Listed as spam, phishing, malware or botnet, found by a lookup
    /// retried after sign-up: never Verified.
    DblListed,
    /// The blocklist lookup kept failing, so the Domain can't become
    /// Verified until a person looks at it.
    DblUnknown,
    /// Registered less than 30 days ago.
    NewDomain,
    /// Its registry wouldn't say when it was registered.
    AgeUnknown,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DblAbused => "dbl_abused",
            Self::DblListed => "dbl_listed",
            Self::DblUnknown => "dbl_unknown",
            Self::NewDomain => "new_domain",
            Self::AgeUnknown => "age_unknown",
        }
    }
}

/// Raises a review of the Domain, and logs it as a warning. Does nothing if
/// the Domain is gone.
pub async fn raise(
    conn: &mut PgConnection,
    domain_id: Uuid,
    reason: Reason,
    details: Value,
) -> sqlx::Result<()> {
    let raised = sqlx::query!(
        "INSERT INTO domain_reviews (workspace_id, domain_id, reason, details)
         SELECT workspace_id, id, $2, $3 FROM domains WHERE id = $1
         RETURNING id, (SELECT name FROM domains WHERE id = $1) AS name",
        domain_id,
        reason.as_str(),
        details
    )
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(raised) = raised {
        tracing::warn!(
            review_id = %raised.id,
            %domain_id,
            domain = raised.name.as_deref().unwrap_or_default(),
            reason = reason.as_str(),
            %details,
            "a domain needs a review"
        );
    }
    Ok(())
}

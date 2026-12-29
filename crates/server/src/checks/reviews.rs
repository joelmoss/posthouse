//! Reviews: what the domain checks found that a person should look at (docs/domain-checks.md).
//! While one is open, its Domain sends nothing. A person clears it, or decides against the Domain,
//! on the admin pages.
//!
//! # The order of locks
//!
//! Opening a Review takes the Domain's row, and `deliver` shares it as it marks a Delivery, so one
//! of the two comes first and the other sees it. Nothing that holds the row of a Domain that can
//! send may wait for a `deliver` job: the job waits for its mark, which waits for the row, and
//! Postgres can't see that circle. So [`decide`] takes, in this order:
//!
//! 1. only for a Domain that is Unverified, its `domain-check` job and then its row. Deleting its
//!    Workspace takes that row first too (`sign_up`). No job marks a Delivery of such a Domain;
//! 2. the Workspace, as a send does once it has its Mailbox;
//! 3. the Review;
//! 4. the `deliver` jobs;
//! 5. the Deliveries.

use serde_json::Value;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::checker;
use super::dbl::Listings;
use super::records::Stage;
use crate::audit::{self, Acting};
use crate::{delivery_report, history, jobs, sending};

/// Why a Domain needs a review.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// Listed by Spamhaus as an abused legitimate domain: it can still become Verified.
    DblAbused,
    /// Listed as spam, phishing, malware or botnet, found by a lookup after sign-up: an Unverified
    /// Domain isn't Verified until this is cleared.
    DblListed,
    /// The blocklist lookup kept failing, so the Domain can't become Verified until a lookup is
    /// clean, or a person clears this.
    DblUnknown,
    /// Registered less than 30 days ago.
    NewDomain,
    /// Its registry wouldn't say when it was registered.
    AgeUnknown,
}

impl Reason {
    pub fn parse(stored: &str) -> Option<Self> {
        Some(match stored {
            "dbl_abused" => Self::DblAbused,
            "dbl_listed" => Self::DblListed,
            "dbl_unknown" => Self::DblUnknown,
            "new_domain" => Self::NewDomain,
            "age_unknown" => Self::AgeUnknown,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::DblAbused => "dbl_abused",
            Self::DblListed => "dbl_listed",
            Self::DblUnknown => "dbl_unknown",
            Self::NewDomain => "new_domain",
            Self::AgeUnknown => "age_unknown",
        }
    }

    /// Whether it is of a listing on the blocklist, of which a Domain can have several.
    pub fn is_listing(self) -> bool {
        matches!(self, Self::DblAbused | Self::DblListed)
    }

    /// Whether clearing it stands in for a clean blocklist lookup, on a Domain that has had none.
    pub fn stands_in_for_clean(self) -> bool {
        matches!(self, Self::DblListed | Self::DblUnknown)
    }
}

/// Where a Review has got to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Open,
    Cleared,
    DecidedAgainst,
}

impl State {
    pub fn parse(stored: &str) -> Option<Self> {
        Some(match stored {
            "open" => Self::Open,
            "cleared" => Self::Cleared,
            "decided_against" => Self::DecidedAgainst,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Cleared => "cleared",
            Self::DecidedAgainst => "decided_against",
        }
    }
}

/// How a Domain's Reviews stop it sending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    /// One is open.
    InReview,
    /// One was decided against, whatever the others say.
    Refused,
}

impl Hold {
    /// What `held_by_review` says, which is nothing if no Review stops it.
    pub fn parse(said: Option<&str>) -> Option<Self> {
        match said? {
            "refused" => Some(Self::Refused),
            _ => Some(Self::InReview),
        }
    }
}

/// Raises a review of the Domain, and logs it. Does nothing if the Domain is gone, or has had one
/// for this reason, whatever became of that: what was found once and looked at is no news. A
/// listing is another matter ([`raise_listing`]).
///
/// It holds the Domain's row from here to the end of the transaction, so that no Delivery is marked
/// as handing over meanwhile (`deliver`).
pub async fn raise(
    conn: &mut PgConnection,
    domain_id: Uuid,
    reason: Reason,
    details: Value,
) -> sqlx::Result<()> {
    let Some(domain) = sqlx::query!(
        "SELECT name, stage FROM domains WHERE id = $1 FOR NO KEY UPDATE",
        domain_id
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(());
    };
    if !reason.is_listing() && has_had(conn, domain_id, reason).await? {
        return Ok(());
    }
    let holds_mail = Stage::parse(&domain.stage) >= Some(Stage::SendingReady);
    // Its Deliveries are held from now, not from when this transaction began.
    let review_id = sqlx::query_scalar!(
        "INSERT INTO domain_reviews (workspace_id, domain_id, reason, details, raised_at, alerted_at)
         SELECT workspace_id, id, $2, $3, clock_timestamp(), CASE WHEN $4 THEN now() END
         FROM domains WHERE id = $1
         RETURNING id",
        domain_id,
        reason.as_str(),
        details,
        holds_mail
    )
    .fetch_one(conn)
    .await?;
    let (domain, reason) = (domain.name, reason.as_str());
    if holds_mail {
        // An error, since Sentry emails Joel about nothing less, and its mail waits for a person.
        tracing::error!(%review_id, %domain_id, domain, reason, %details, "a domain needs a review");
    } else {
        tracing::warn!(%review_id, %domain_id, domain, reason, %details, "a domain needs a review");
    }
    Ok(())
}

/// Whether the Domain has had a Review for this reason.
async fn has_had(conn: &mut PgConnection, domain_id: Uuid, reason: Reason) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM domain_reviews WHERE domain_id = $1 AND reason = $2)
               AS "had!""#,
        domain_id,
        reason.as_str()
    )
    .fetch_one(conn)
    .await
}

/// Tells Joel, once, that a Domain that can send has an open Review he hasn't been told of, so its
/// mail waits for a person. The caller holds the Domain's row.
pub async fn tell_of_held(
    conn: &mut PgConnection,
    domain_id: Uuid,
    domain: &str,
) -> sqlx::Result<()> {
    let untold = sqlx::query_scalar!(
        "UPDATE domain_reviews SET alerted_at = now()
         WHERE domain_id = $1 AND state = 'open' AND alerted_at IS NULL
         RETURNING id",
        domain_id
    )
    .fetch_all(conn)
    .await?;
    if let Some(review_id) = untold.into_iter().min() {
        tracing::error!(
            %review_id, %domain_id, domain,
            "a domain that is ready to send is in review, so its mail is held"
        );
    }
    Ok(())
}

/// Raises a review of what the blocklist lists, but for what a person has the same one of to
/// decide, has decided against, or has cleared and has been listed ever since
/// ([`Listings::but_for`]).
pub async fn raise_listing(
    conn: &mut PgConnection,
    domain_id: Uuid,
    listings: &Listings,
) -> sqlx::Result<()> {
    // Before it looks for others, so that two that find one listing raise it once.
    sqlx::query!(
        "SELECT id FROM domains WHERE id = $1 FOR NO KEY UPDATE",
        domain_id
    )
    .fetch_optional(&mut *conn)
    .await?;
    let known: Vec<(Uuid, Listings)> = sqlx::query!(
        "SELECT r.id, r.details FROM domain_reviews r JOIN domains d ON d.id = r.domain_id
         WHERE d.id = $1 AND r.reason IN ('dbl_abused', 'dbl_listed')
           AND (r.state <> 'cleared'
                OR d.dbl_unlisted_at IS NULL OR d.dbl_unlisted_at < r.raised_at)",
        domain_id
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .filter_map(|review| Some((review.id, serde_json::from_value(review.details).ok()?)))
    .collect();
    for (review_id, known) in &known {
        if let Some(answered) = known.answered_by(listings) {
            sqlx::query!(
                "UPDATE domain_reviews SET details = $2 WHERE id = $1",
                review_id,
                details(&answered)?
            )
            .execute(&mut *conn)
            .await?;
        }
    }
    let known: Vec<&Listings> = known.iter().map(|(_, known)| known).collect();
    let Some(news) = listings.but_for(&known) else {
        return Ok(());
    };
    let reason = if news.first.listing.abused() {
        Reason::DblAbused
    } else {
        Reason::DblListed
    };
    raise(conn, domain_id, reason, details(&news)?).await
}

fn details(listings: &Listings) -> sqlx::Result<Value> {
    serde_json::to_value(listings).map_err(|error| sqlx::Error::Encode(error.into()))
}

/// Notes that both of the Domain's names were looked up and neither is listed. One whose lookup had
/// failed as a listing was found isn't part of that listing, then.
pub(super) async fn every_name_answered(
    conn: &mut PgConnection,
    domain_id: Uuid,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE domain_reviews SET details = details - 'unanswered'
         WHERE domain_id = $1 AND details ? 'unanswered'",
        domain_id
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Whether a listing as spam, phishing, malware or botnet stops the Domain becoming Verified: one
/// that no person has cleared.
pub(super) async fn listed(conn: &mut PgConnection, domain_id: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM domain_reviews
                          WHERE domain_id = $1 AND reason = 'dbl_listed' AND state <> 'cleared')
               AS "listed!""#,
        domain_id
    )
    .fetch_one(conn)
    .await
}

/// What a person decides about a Review.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Clear,
    Against,
}

/// What [`decide`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decided {
    /// It is decided.
    Done,
    /// It isn't as it was seen, or can't be decided so, and nothing was changed.
    Already(State),
    /// There is no such Review: it goes with its Domain.
    Gone,
}

/// Decides a Review that was `seen` in this state, as `acting` says, which gives the reason. If it
/// is in another by now, nothing is changed: whoever decides may not know of that. An open one can
/// be cleared or decided against. One decided against can still be cleared, since a person can be
/// wrong. One cleared stays so.
///
/// Clearing the last that holds the Domain brings its waiting Deliveries forward to now. Deciding
/// against it fails them, and tells their senders. Those Postfix has, or may have, are left alone.
pub async fn decide(
    db: &PgPool,
    review_id: Uuid,
    seen: State,
    decision: Decision,
    acting: &Acting<'_>,
) -> sqlx::Result<Decided> {
    let mut conn = db.acquire().await?;
    let Some(about) = sqlx::query!(
        "SELECT workspace_id, domain_id, reason FROM domain_reviews WHERE id = $1",
        review_id
    )
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(Decided::Gone);
    };
    let domain_id = about.domain_id;
    // If the database was just restored, this makes its older Deliveries uncertain first, so none
    // that may have gone is failed as if it hadn't.
    history::current(&mut conn).await?;
    drop(conn);

    let clearing = decision == Decision::Clear;
    let stands_in =
        clearing && Reason::parse(&about.reason).is_some_and(Reason::stands_in_for_clean);
    let Some(mut tx) = begin(db, domain_id, stands_in, acting).await? else {
        return Ok(Decided::Gone);
    };
    // Those who decide the Domain's Reviews take turns, so the last to clear one sees that no other
    // is left. So do its sends, its pauses, and this.
    sqlx::query!(
        "SELECT id FROM workspaces WHERE id = $1 FOR NO KEY UPDATE",
        about.workspace_id
    )
    .fetch_optional(&mut *tx)
    .await?;
    let decided = sqlx::query!(
        "UPDATE domain_reviews
         SET state = CASE WHEN $2 THEN 'cleared' ELSE 'decided_against' END, decided_at = now()
         WHERE id = $1 AND state = $3
           AND (state = 'open' OR ($2 AND state = 'decided_against'))",
        review_id,
        clearing,
        seen.as_str()
    )
    .execute(&mut *tx)
    .await?;
    if decided.rows_affected() == 0 {
        let state =
            sqlx::query_scalar!("SELECT state FROM domain_reviews WHERE id = $1", review_id)
                .fetch_optional(&mut *tx)
                .await?;
        return Ok(state
            .and_then(|state| State::parse(&state))
            .map_or(Decided::Gone, Decided::Already));
    }
    let deliveries = if clearing {
        release(&mut tx, review_id, domain_id, stands_in).await?
    } else {
        refuse(&mut tx, domain_id).await?
    };
    tx.commit().await?;
    tracing::info!(%review_id, %domain_id, ?decision, deliveries, "a Review was decided");
    Ok(Decided::Done)
}

/// Begins the transaction that decides a Review of this Domain. It holds the Domain's row only if
/// the Domain is Unverified. Nothing if the Domain is gone.
async fn begin(
    db: &PgPool,
    domain_id: Uuid,
    stands_in: bool,
    acting: &Acting<'_>,
) -> sqlx::Result<Option<Transaction<'static, Postgres>>> {
    loop {
        let mut tx = audit::begin(db, acting).await?;
        let unverified = sqlx::query_scalar!(
            r#"SELECT stage = 'unverified' AS "unverified!" FROM domains WHERE id = $1"#,
            domain_id
        )
        .fetch_optional(&mut *tx)
        .await?;
        match unverified {
            None => return Ok(None),
            Some(false) => return Ok(Some(tx)),
            Some(true) => {}
        }
        if stands_in {
            // Its Checks may have ended with the listing. Before anything is held, since this waits
            // for one that is running, which holds the Domain.
            jobs::queue_or_bring_forward(&mut tx, checker::now(domain_id)).await?;
        }
        let still = sqlx::query_scalar!(
            r#"SELECT stage = 'unverified' AS "unverified!" FROM domains WHERE id = $1
               FOR NO KEY UPDATE"#,
            domain_id
        )
        .fetch_optional(&mut *tx)
        .await?;
        match still {
            None => return Ok(None),
            Some(true) => return Ok(Some(tx)),
            // A Check verified it meanwhile, so its row must be let go. It is never Unverified
            // again, so this goes round once.
            Some(false) => tx.rollback().await?,
        }
    }
}

/// What clearing a Review does to its Domain. Returns how many of the Domain's Deliveries it
/// brought forward.
async fn release(
    conn: &mut PgConnection,
    review_id: Uuid,
    domain_id: Uuid,
    stands_in: bool,
) -> sqlx::Result<usize> {
    let waiting = sqlx::query_scalar!(
        "SELECT d.id FROM deliveries d
         JOIN domains m ON m.workspace_id = d.workspace_id
                       AND m.name = lower(split_part(d.sender, '@', 2))
         WHERE m.id = $1 AND d.state = 'waiting' AND held_by_review(m.id) IS NULL
         ORDER BY d.id",
        domain_id
    )
    .fetch_all(&mut *conn)
    .await?;
    sending::bring_forward(conn, &waiting).await?;
    if stands_in {
        sqlx::query!(
            "UPDATE domains SET dbl_clean_at = now() WHERE id = $1 AND dbl_clean_at IS NULL",
            domain_id
        )
        .execute(&mut *conn)
        .await?;
    }
    // Each Review takes off its own time, though another goes on, and whether or not a pause
    // overlaps it. What two holds share is then taken off twice, but no more than all the time
    // there was, so it never ends up past now. By the clock, since this may have waited for a job,
    // and they were held meanwhile.
    sqlx::query!(
        "UPDATE deliveries d
         SET trying_since = d.trying_since
                            + (clock_timestamp() - greatest(d.trying_since, r.raised_at))
         FROM domain_reviews r JOIN domains m ON m.id = r.domain_id
         WHERE r.id = $1 AND d.workspace_id = m.workspace_id
           AND m.name = lower(split_part(d.sender, '@', 2))
           AND d.state IN ('waiting', 'handing_over')",
        review_id
    )
    .execute(conn)
    .await?;
    Ok(waiting.len())
}

/// Fails the Domain's waiting Deliveries, and tells their senders. Returns how many there were.
async fn refuse(conn: &mut PgConnection, domain_id: Uuid) -> sqlx::Result<usize> {
    let failed = sqlx::query_scalar!(
        "UPDATE deliveries d SET state = 'failed', state_changed_at = now()
         FROM domains m
         WHERE m.id = $1 AND d.workspace_id = m.workspace_id
           AND m.name = lower(split_part(d.sender, '@', 2)) AND d.state = 'waiting'
         RETURNING d.id",
        domain_id
    )
    .fetch_all(&mut *conn)
    .await?;
    for &delivery_id in &failed {
        jobs::queue(conn, delivery_report::job_for_refused(delivery_id)).await?;
    }
    Ok(failed.len())
}

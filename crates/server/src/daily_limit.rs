//! How many recipients a Workspace can send to in a day (docs/sending-mail.md, "The daily limit").
//!
//! It is lower until [`NEW_FOR`] has passed since the Workspace was first allowed to send, and an
//! operator can set one Workspace's. A day is one of UTC's. Making a Delivery counts its recipients
//! in the same transaction, so a send that is refused, or that fails, counts nothing.

use std::num::NonZeroU32;

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::audit::{self, Actor};
use crate::deliver::Refused;

/// In seconds.
const DAY: i64 = 24 * 60 * 60;
/// How long the lower limit lasts from when a Workspace was first allowed to send.
const NEW_FOR: i64 = 14 * DAY;

/// The limits of every Workspace that has none of its own, which are settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DailyLimits {
    /// For its first 14 days of sending.
    pub new: NonZeroU32,
    /// After them, and never less.
    pub normal: NonZeroU32,
}

impl DailyLimits {
    /// The local stack's, as `bin/dev` sets them.
    pub const LOCAL: Self = Self {
        new: NonZeroU32::new(1000).expect("not 0"),
        normal: NonZeroU32::new(5000).expect("not 0"),
    };
}

/// What decides whether a Workspace can send to some more. Times are in Unix seconds.
struct Allowance {
    now: i64,
    /// How many recipients it has sent to today.
    used: i64,
    /// The limit an operator set.
    own: Option<i64>,
    /// When the lower limit ends.
    rises_at: i64,
    limits: DailyLimits,
}

impl Allowance {
    fn limit_at(&self, at: i64) -> i64 {
        self.own.unwrap_or_else(|| {
            let DailyLimits { new, normal } = self.limits;
            let limit = if at < self.rises_at { new } else { normal };
            limit.get().into()
        })
    }

    /// The earliest that this many could be sent to, if nothing else is sent first, or nothing if
    /// no day's limit is that high. It is when a day begins or when the limit rises, since only
    /// then can more be sent.
    fn earliest(&self, recipients: i64) -> Option<i64> {
        let tomorrow = (self.now.div_euclid(DAY) + 1) * DAY;
        let mut moments = [tomorrow, self.rises_at];
        moments.sort_unstable();
        moments.into_iter().find(|&at| {
            let used = if at < tomorrow { self.used } else { 0 };
            at > self.now && used + recipients <= self.limit_at(at)
        })
    }

    fn check(&self, recipients: i64) -> Result<(), Refused> {
        let limit = self.limit_at(self.now);
        if self.used + recipients <= limit {
            return Ok(());
        }
        Err(Refused::DailyLimit {
            recipients,
            // An operator may have lowered it since.
            left: (limit - self.used).max(0),
            limit,
            retry_at: self.earliest(recipients),
        })
    }
}

/// Counts a Delivery to this many recipients from this Mailbox towards its Workspace's day, or
/// refuses it, and then writes nothing. The transaction must hold the Workspace's row, as
/// `deliver::may_send` leaves it, so that no two sends can both take what is left.
///
/// One that `may_have_gone` already, before a restore, is counted and never refused.
pub(crate) async fn count(
    conn: &mut PgConnection,
    mailbox_id: Uuid,
    recipients: usize,
    limits: DailyLimits,
    may_have_gone: bool,
) -> Result<(), Refused> {
    let recipients = i64::try_from(recipients).expect("a message has few recipients");
    // The clock is read once, and only now that the Workspace is held: the transaction may have
    // begun yesterday.
    let found = sqlx::query!(
        r#"WITH clock AS MATERIALIZED (SELECT clock_timestamp() AS now)
           SELECT w.id, w.daily_limit,
                  ceil(extract(epoch FROM w.sending_first_allowed_at))::bigint AS first_allowed_at,
                  floor(extract(epoch FROM clock.now))::bigint AS "now!",
                  coalesce((SELECT r.recipients FROM daily_recipients r
                            WHERE r.workspace_id = w.id
                              AND r.day = (clock.now AT TIME ZONE 'UTC')::date), 0) AS "used!"
           FROM mailboxes m JOIN workspaces w ON w.id = m.workspace_id CROSS JOIN clock
           WHERE m.id = $1"#,
        mailbox_id
    )
    .fetch_one(&mut *conn)
    .await?;
    if !may_have_gone {
        let allowance = Allowance {
            now: found.now,
            used: found.used,
            own: found.daily_limit,
            // A Workspace that was never allowed to send is refused before this.
            rises_at: found.first_allowed_at.unwrap_or(found.now) + NEW_FOR,
            limits,
        };
        allowance.check(recipients)?;
    }
    sqlx::query!(
        "INSERT INTO daily_recipients (workspace_id, day, recipients)
         VALUES ($1, (to_timestamp($2::bigint) AT TIME ZONE 'UTC')::date, $3)
         ON CONFLICT (workspace_id) DO UPDATE
         SET day = excluded.day, recipients = excluded.recipients",
        found.id,
        found.now,
        found.used + recipients
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Counts what was sent today that hasn't been, as the server starts and before it lets anybody
/// send. A build from before the count sends without it, while it is migrated for a newer one or
/// after a rollback. It never lowers a count, since a Delivery goes with its Mailbox and its count
/// doesn't.
pub async fn catch_up(db: &PgPool) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO daily_recipients (workspace_id, day, recipients)
         SELECT workspace_id, (now() AT TIME ZONE 'UTC')::date, sum(cardinality(recipients))
         FROM deliveries
         WHERE created_at >= date_trunc('day', now(), 'UTC')
         GROUP BY workspace_id
         ON CONFLICT (workspace_id) DO UPDATE
         SET day = excluded.day, recipients = excluded.recipients
         WHERE (daily_recipients.day, daily_recipients.recipients)
               < (excluded.day, excluded.recipients)"
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Sets the Workspace's own limit, for this reason, or takes it away, so that the server's settings
/// decide again. It takes effect with the next send. Returns whether that changed anything.
pub async fn set(
    db: &PgPool,
    workspace_id: Uuid,
    limit: Option<NonZeroU32>,
    reason: &str,
) -> sqlx::Result<bool> {
    let mut tx = audit::begin(db, &Actor::Operator(reason.to_owned()).into()).await?;
    let changed = sqlx::query!(
        "UPDATE workspaces SET daily_limit = $2 WHERE id = $1 AND daily_limit IS DISTINCT FROM $2",
        workspace_id,
        limit.map(|limit| i64::from(limit.get()))
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(changed.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::{Allowance, DAY, DailyLimits};
    use std::num::NonZeroU32;

    /// Noon on some day, with limits of 30 and then 200.
    fn at_noon(used: i64, own: Option<i64>, rises_in: i64) -> Allowance {
        let now = 20_000 * DAY + DAY / 2;
        Allowance {
            now,
            used,
            own,
            rises_at: now + rises_in,
            limits: DailyLimits {
                new: NonZeroU32::new(30).unwrap(),
                normal: NonZeroU32::new(200).unwrap(),
            },
        }
    }

    const MIDNIGHT: i64 = 20_001 * DAY;

    #[test]
    fn the_limit_can_be_reached_and_not_passed() {
        assert!(at_noon(10, None, DAY).check(20).is_ok());
        assert!(at_noon(10, None, DAY).check(21).is_err());
        // It rises the moment the 14 days are over.
        assert!(at_noon(180, None, 1).check(20).is_err());
        assert!(at_noon(180, None, 0).check(20).is_ok());
        assert!(at_noon(180, None, 0).check(21).is_err());
        // One an operator set holds before and after that.
        for rises_in in [DAY, -DAY] {
            assert!(at_noon(5, Some(10), rises_in).check(5).is_ok());
            assert!(at_noon(5, Some(10), rises_in).check(6).is_err());
        }
    }

    #[test]
    fn it_can_go_when_a_day_begins_or_the_limit_rises() {
        let hour = DAY / 24;
        for (used, own, rises_in, recipients, earliest) in [
            // Tomorrow, whether the limit has risen or not.
            (30, None, 3 * DAY, 30, Some(MIDNIGHT)),
            (200, None, -DAY, 200, Some(MIDNIGHT)),
            // More than a new Workspace's whole day.
            (0, None, 3 * DAY, 31, Some(MIDNIGHT + 2 * DAY + DAY / 2)),
            // It rises later today, and what was sent today still counts.
            (30, None, hour, 170, Some(MIDNIGHT - 11 * hour)),
            (30, None, hour, 171, Some(MIDNIGHT)),
            // Just as the day begins.
            (0, None, DAY / 2, 200, Some(MIDNIGHT)),
            // No day's limit is that high.
            (0, None, 3 * DAY, 201, None),
            (0, None, -DAY, 201, None),
            // One an operator set never rises.
            (10, Some(10), 3 * DAY, 10, Some(MIDNIGHT)),
            (0, Some(10), 3 * DAY, 11, None),
            // It was lowered below what was sent today.
            (90, Some(10), hour, 1, Some(MIDNIGHT)),
        ] {
            let allowance = at_noon(used, own, rises_in);
            assert_eq!(
                allowance.earliest(recipients),
                earliest,
                "{recipients} more than {used}, of {own:?}, rising in {rises_in}"
            );
        }
    }
}

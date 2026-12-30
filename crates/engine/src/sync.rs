//! The sync client: the transport, signed-in calls and tokens, syncing each
//! Mailbox, the live connection, and backing off (docs/engine.md, "Sync").

pub(crate) mod client;
pub(crate) mod live;
pub(crate) mod mailbox;
pub mod transport;
pub(crate) mod uploads;

use std::time::Duration;

pub use client::AppVersion;

/// The first wait after a failure.
const FIRST_WAIT: Duration = Duration::from_secs(1);

/// The longest wait.
const LONGEST_WAIT: Duration = Duration::from_secs(5 * 60);

/// The wait before try `attempt` (from 0): 1 second, doubling, up to 5
/// minutes, then shortened by up to half by `jitter`, a number from 0 to 1
/// (sync spec, section 10).
pub(crate) fn backoff(attempt: u32, jitter: f64) -> Duration {
    backoff_up_to(LONGEST_WAIT, attempt, jitter)
}

/// The same, but doubling only up to `longest`.
pub(crate) fn backoff_up_to(longest: Duration, attempt: u32, jitter: f64) -> Duration {
    let wait = FIRST_WAIT
        .saturating_mul(2_u32.saturating_pow(attempt.min(31)))
        .min(longest);
    wait.mul_f64(1.0 - jitter.clamp(0.0, 1.0) / 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_from_one_second_up_to_five_minutes() {
        let waits: Vec<u64> = (0..12).map(|n| backoff(n, 0.0).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300, 300]);
        assert_eq!(backoff(u32::MAX, 0.0), LONGEST_WAIT);
    }

    #[test]
    fn jitter_shortens_a_wait_by_up_to_half() {
        assert_eq!(backoff(3, 1.0), Duration::from_secs(4));
        assert_eq!(backoff(3, 0.5), Duration::from_secs(6));
    }
}

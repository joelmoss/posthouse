//! What reaches Sentry from the server's logs. In a test binary of its own:
//! each test sets a subscriber for its own thread, and tracing can decide
//! that no one wants a log line if another test on a thread with no
//! subscriber reaches it at the same moment.

use posthouse_server::report;
use tracing_subscriber::filter::EnvFilter;
use uuid::Uuid;

/// The events Sentry would get while `log` runs, through the server's own
/// options and layer, as JSON.
fn reported(log: impl FnOnce()) -> Vec<String> {
    let mut options = report::options(None);
    // The test transport needs a DSN to send anything.
    options.dsn = Some("https://public@sentry.invalid/1".parse().unwrap());
    let events = sentry::test::with_captured_events_options(
        || {
            let subscriber = report::subscriber(EnvFilter::new("info"), std::io::sink);
            tracing::subscriber::with_default(subscriber, log);
        },
        options,
    );
    events
        .iter()
        .map(|event| serde_json::to_string(event).unwrap())
        .collect()
}

#[test]
fn an_error_arrives_redacted_with_only_allow_listed_fields() {
    let mailbox_id = Uuid::now_v7();
    let token = format!("phr_{}", "x".repeat(43));

    let events = reported(|| {
        tracing::error!(
            target: "posthouse_server::ingest",
            %mailbox_id,
            kind = "domain-check",
            uncertain = 3_u64,
            address = "unlisted-field",
            details = "unlisted-field",
            error = format!("refused joel@example.com\nDETAIL:  Key (name)=(joel) exists, {token}"),
            "couldn't deliver to joel@example.com"
        );
    });

    let [event] = events.as_slice() else {
        panic!("expected one event, got {events:?}");
    };
    assert!(event.contains(&mailbox_id.to_string()), "{event}");
    assert!(event.contains("domain-check"), "{event}");
    assert!(event.contains(r#""uncertain":3"#), "{event}");
    assert!(event.contains("couldn't deliver to [address]"), "{event}");
    assert!(event.contains("refused [address]"), "{event}");
    for kept_out in ["joel@example.com", "unlisted-field", "(joel)", &token] {
        assert!(!event.contains(kept_out), "{kept_out} in {event}");
    }
}

/// Joel is emailed about a new issue, and not about each event in one. So each Delivery that a
/// Device first tried before a restore is an issue of its own, which its daily repeats join.
#[test]
fn each_delivery_first_tried_before_a_restore_is_an_issue_of_its_own() {
    let deliveries = [Uuid::now_v7(), Uuid::now_v7()];
    let first_tried_in = Uuid::now_v7();
    let events = reported(|| {
        for delivery_id in [deliveries[0], deliveries[1], deliveries[0]] {
            tracing::error!(
                target: "posthouse_server::deliver",
                %delivery_id, %first_tried_in, "a Delivery is uncertain"
            );
        }
        let delivery_id = deliveries[0];
        tracing::error!(target: "posthouse_server::deliver", %delivery_id, "a Delivery is uncertain");
    });

    let fingerprints: Vec<serde_json::Value> = events
        .iter()
        .map(|event| {
            let event: serde_json::Value = serde_json::from_str(event).unwrap();
            event["fingerprint"].clone()
        })
        .collect();
    let [first, second, repeated, other] = fingerprints.as_slice() else {
        panic!("expected four events, got {events:?}");
    };
    for (fingerprint, delivery) in [(first, deliveries[0]), (second, deliveries[1])] {
        assert_eq!(fingerprint[1], delivery.to_string());
    }
    assert_ne!(first, second);
    assert_eq!(first, repeated);
    assert!(other.is_null(), "grouped by where it was logged: {other}");
}

/// So is each Review that stops a Domain's mail, or Joel would hear only of the first.
#[test]
fn each_review_joel_is_told_of_is_an_issue_of_its_own() {
    let reviews = [Uuid::now_v7(), Uuid::now_v7()];
    let events = reported(|| {
        for review_id in reviews {
            tracing::error!(target: "posthouse_server::checks", %review_id, "a domain needs a review");
        }
        let review_id = reviews[0];
        tracing::warn!(target: "posthouse_server::checks", %review_id, "a domain needs a review");
    });

    let fingerprints: Vec<serde_json::Value> = events
        .iter()
        .map(|event| {
            let event: serde_json::Value = serde_json::from_str(event).unwrap();
            event["fingerprint"].clone()
        })
        .collect();
    let [first, second, warning] = fingerprints.as_slice() else {
        panic!("expected three events, got {events:?}");
    };
    assert_eq!(first[1], reviews[0].to_string());
    assert_eq!(second[1], reviews[1].to_string());
    // Nobody is emailed about a warning, so they stay together.
    assert!(warning.is_null(), "{warning}");
}

#[test]
fn warnings_are_reported_but_not_info() {
    let events = reported(|| {
        tracing::info!(target: "posthouse_server::checks", "all is well");
        tracing::warn!(target: "posthouse_server::checks", "a domain dropped back a stage");
    });

    assert_eq!(events.len(), 1, "{events:?}");
    assert!(events[0].contains("a domain dropped back a stage"));
}

/// As sqlx asks, through the `log` crate, before each query's own line.
#[test]
fn an_error_isnt_lost_after_something_asks_if_a_level_is_logged() {
    tracing_log::LogTracer::init().unwrap();

    let events = reported(|| {
        let _ = log::log_enabled!(target: "sqlx::query", log::Level::Debug);
        tracing::error!(target: "posthouse_server::deliver", "a Delivery is uncertain");
    });

    assert_eq!(events.len(), 1, "{events:?}");
}

#[test]
fn another_crates_warnings_and_errors_are_not_reported() {
    let events = reported(|| {
        tracing::error!(target: "webauthn_rs_core::crypto", "signature verification failed!");
        tracing::warn!(target: "sqlx::query", "slow statement");
    });

    assert!(events.is_empty(), "{events:?}");
}

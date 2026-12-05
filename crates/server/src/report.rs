//! Reporting to Sentry (docs/build-plan.md, "Monitoring"): warnings and
//! errors from `tracing`, and panics, as Sentry errors. No performance
//! tracing, logs or breadcrumbs. With no DSN, nothing is sent.
//!
//! Every event passes through [`scrub`] before it leaves: only allow-listed
//! `tracing` fields are kept, no request or user data, and the text of
//! messages and errors is [`redact`]ed.

use regex::Regex;
use sentry::protocol::{Context, Event, Value};
use sentry::types::Dsn;
use std::sync::{Arc, LazyLock};
use tracing::{Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::registry::LookupSpan;

/// The `tracing` fields that may reach Sentry: IDs, job kinds, attempt
/// counts, outcome codes, Domain names and the text of errors. A field's
/// name means the same at every call site, so a generic name such as `to`
/// or `details` stays off this list.
pub const FIELDS: &[&str] = &[
    // IDs.
    "id",
    "workspace_id",
    "user_id",
    "mailbox_id",
    "device_id",
    "domain_id",
    "review_id",
    "queue_id",
    // Jobs.
    "kind",
    "attempts",
    // Outcome codes.
    "outcome",
    "reason",
    "listing",
    "from_stage",
    "to_stage",
    // Domain names.
    "domain",
    "listed",
    // The text of errors.
    "error",
];

/// The contexts an event may carry: the allow-listed fields, where in the
/// code it was logged, and the SDK's own facts about the machine.
const CONTEXTS: &[&str] = &[
    FIELDS_CONTEXT,
    "Rust Tracing Location",
    "os",
    "rust",
    "device",
];

/// Where `sentry-tracing` puts an event's fields.
const FIELDS_CONTEXT: &str = "Rust Tracing Fields";

/// The client's options. `dsn` is `SENTRY_DSN`'s: with none, nothing is
/// sent.
pub fn options(dsn: Option<Dsn>) -> sentry::ClientOptions {
    let mut options = sentry::ClientOptions::default();
    options.dsn = dsn;
    options.release = sentry::release_name!();
    options.send_default_pii = false;
    // Grouped by where it was logged, not by its text, which varies: by the
    // server's own frames, not tracing's or tokio's.
    options.attach_stacktrace = true;
    options.in_app_include = vec!["posthouse_server"];
    options.max_breadcrumbs = 0;
    options.before_breadcrumb = Some(Arc::new(|_| None));
    options.before_send = Some(Arc::new(|event| Some(scrub(event))));
    options
}

/// The layer that sends `tracing`'s warnings and errors to Sentry. Never
/// the DNS resolver's, whose blocklist queries carry Spamhaus's key, and
/// never tower-http's, whose failed responses `problem::internal` has
/// already logged.
pub fn layer<S>() -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    sentry::integrations::tracing::ErrorLayer::new().with_filter(filter_fn(|metadata| {
        *metadata.level() <= Level::WARN
            && !metadata.target().starts_with("hickory")
            && !metadata.target().starts_with("tower_http")
    }))
}

/// An event as it may leave the server.
pub fn scrub(mut event: Event<'static>) -> Event<'static> {
    event.user = None;
    event.request = None;
    event.breadcrumbs = Default::default();
    event.extra.clear();
    event.tags.retain(|name, _| FIELDS.contains(&name.as_str()));
    for value in event.tags.values_mut() {
        *value = redact(value);
    }
    event.message = event.message.as_deref().map(redact);
    if let Some(entry) = &mut event.logentry {
        entry.message = redact(&entry.message);
        entry.params.clear();
    }
    for exception in &mut event.exception.values {
        exception.value = exception.value.as_deref().map(redact);
    }
    event
        .contexts
        .retain(|name, _| CONTEXTS.contains(&name.as_str()));
    if let Some(Context::Other(fields)) = event.contexts.get_mut(FIELDS_CONTEXT) {
        fields.retain(|name, _| FIELDS.contains(&name.as_str()));
        for value in fields.values_mut() {
            if let Value::String(text) = value {
                *text = redact(text);
            }
        }
    }
    event
}

/// Anything shaped like an email address: a sign-in address, an Address, or
/// a sender or recipient from mail.
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[A-Za-z0-9.!#$%&'*+/=?^_`{|}~-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+")
        .expect("a valid pattern")
});

/// Our access, refresh and Website session tokens (`auth::tokens`,
/// `web::session`).
static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bph[ars]_[A-Za-z0-9_-]+").expect("a valid pattern"));

/// Postgres's `DETAIL` line, which quotes the values of the row, as the
/// error's text has it.
static DETAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)DETAIL:.*$").expect("a valid pattern"));

/// The same, as sqlx's `Debug` of a database error has it.
static DEBUG_DETAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"detail: Some\("(?:[^"\\]|\\.)*"\)"#).expect("a valid pattern"));

/// Error text as it may leave the server: Postgres's `DETAIL` is removed,
/// and anything shaped like an email address or one of our tokens is
/// replaced.
pub fn redact(text: &str) -> String {
    let text = DETAIL.replace_all(text, "DETAIL: [removed]");
    let text = DEBUG_DETAIL.replace_all(&text, "detail: [removed]");
    let text = TOKEN.replace_all(&text, "[token]");
    ADDRESS.replace_all(&text, "[address]").into_owned()
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn redact_replaces_email_addresses() {
        assert_eq!(
            redact("couldn't deliver to <Joel.Moss+x@mail.example.com>, or bob@example.org"),
            "couldn't deliver to <[address]>, or [address]"
        );
    }

    #[test]
    fn redact_replaces_our_tokens() {
        let access = format!("pha_{}", "A".repeat(43));
        let refresh = format!("phr_{}-_9", "b".repeat(40));
        let session = format!("phs_{}", "c".repeat(43));
        assert_eq!(
            redact(&format!(
                "tokens {access}, {refresh} and session={session}."
            )),
            "tokens [token], [token] and session=[token]."
        );
    }

    #[test]
    fn redact_removes_postgres_detail() {
        let text = "duplicate key value violates unique constraint \"addresses_name\"\n\
                    DETAIL:  Key (local_part)=(joel) already exists.\n\
                    HINT:  something";
        assert_eq!(
            redact(text),
            "duplicate key value violates unique constraint \"addresses_name\"\n\
             DETAIL: [removed]\n\
             HINT:  something"
        );
        let debug = r#"PgDatabaseError { message: "duplicate key", detail: Some("Key (local_part)=(\"joel\") already exists."), hint: None }"#;
        assert_eq!(
            redact(debug),
            r#"PgDatabaseError { message: "duplicate key", detail: [removed], hint: None }"#
        );
    }
}

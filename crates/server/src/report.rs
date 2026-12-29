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
use tracing_subscriber::filter::{EnvFilter, FilterExt, dynamic_filter_fn, filter_fn};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;

/// The `tracing` fields that may reach Sentry: IDs, job kinds, counts of
/// attempts and Deliveries, outcome codes, Domain names and the text of
/// errors. A field's name means the same at every call site, so a generic
/// name such as `to` or `details` stays off this list.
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
    "delivery_id",
    "handover",
    // The history a Device first tried a send in, before a restore.
    "first_tried_in",
    // Jobs.
    "kind",
    "attempts",
    // How many Deliveries a restore made uncertain.
    "uncertain",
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

/// Where the server's logs go: what `asked` lets through to `writer`, but never
/// the DNS resolver's own logs. They name each query, and a blocklist query
/// carries Spamhaus's key. That is a filter of its own, so no `RUST_LOG`
/// directive, however specific, can turn them back on. The server's own
/// warnings and errors go to Sentry too, whatever `asked` says.
pub fn subscriber<W>(asked: EnvFilter, writer: W) -> impl Subscriber + Send + Sync
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    let not_resolver = filter_fn(|metadata| !metadata.target().starts_with("hickory"));
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .with_filter(asked.and(not_resolver)),
        )
        .with(layer())
}

/// The layer that sends the server's own warnings and errors to Sentry.
/// Never another crate's: those are written for their own debugging, with
/// fields no allow-list knows, and some, such as webauthn-rs's on each
/// malformed passkey answer, anyone can cause. The DNS resolver's carry
/// Spamhaus's key. Panics still come through the SDK's panic hook.
///
/// Its filter is a dynamic one so that it is asked about every event, as then
/// so is every other layer's. With filters that always let an event through,
/// tracing doesn't ask, and each uses its last answer instead. sqlx asks through
/// the `log` crate whether each query is logged, so that answer was often no, and
/// an error just after a query was lost, from here and from the log.
pub fn layer<S>() -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    sentry::integrations::tracing::ErrorLayer::new().with_filter(
        dynamic_filter_fn(|metadata, _| {
            *metadata.level() <= Level::WARN && metadata.target().starts_with("posthouse_server")
        })
        .with_max_level_hint(Level::WARN),
    )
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
        let panicked = exception
            .mechanism
            .as_ref()
            .is_some_and(|mechanism| mechanism.ty == "panic");
        exception.value = if panicked {
            // What a panic said can quote anything it was handling.
            Some("[panic message removed]".into())
        } else {
            exception.value.as_deref().map(redact)
        };
    }
    event
        .contexts
        .retain(|name, _| CONTEXTS.contains(&name.as_str()));
    if let Some(Context::Other(fields)) = event.contexts.get_mut(FIELDS_CONTEXT) {
        fields.retain(|name, _| FIELDS.contains(&name.as_str()));
        // Each such Delivery is an issue of its own, though all are logged at one place: Joel hears
        // only of a new issue, and settles each by itself.
        if let Some(Value::String(delivery_id)) = fields.get("delivery_id")
            && fields.contains_key("first_tried_in")
        {
            event.fingerprint = vec![
                "first tried before a restore".into(),
                redact(delivery_id).into(),
            ]
            .into();
        }
        // So is each Review he is told of. Nobody is emailed about a warning.
        if let Some(Value::String(review_id)) = fields.get("review_id")
            && event.level == sentry::Level::Error
        {
            event.fingerprint = vec!["a review".into(), redact(review_id).into()].into();
        }
        for value in fields.values_mut() {
            if let Value::String(text) = value {
                *text = redact(text);
            }
        }
    }
    event
}

/// Anything shaped like an email address: a sign-in address, an Address, or
/// a sender or recipient from mail. Any letters, not only ASCII, since mail
/// may carry addresses in any script: it errs on the side of replacing too
/// much.
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"[^\s@<>"'(),;:\[\]]+@[^\s@<>"'(),;:\[\]]+\.[^\s@<>"'(),;:\[\]]+"#)
        .expect("a valid pattern")
});

/// A URL, such as the object storage's in its errors, which names the
/// object and so the Workspace and the message's hash.
static URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Za-z][A-Za-z0-9+.-]*://\S+").expect("a valid pattern"));

/// An IPv4 address.
static IP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}\b").expect("a valid pattern"));

/// What a panic said, which can quote anything it was handling, mail
/// included: everything after "panicked".
static PANIC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)panicked.*").expect("a valid pattern"));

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

/// Error text as it may leave the server: what a panic said and Postgres's
/// `DETAIL` are removed, and anything shaped like a URL, an email address,
/// one of our tokens or an IP address is replaced. Loopback addresses stay:
/// the blocklist answers with them, and they name no one.
pub fn redact(text: &str) -> String {
    let text = PANIC.replace_all(text, "panicked [message removed]");
    let text = DETAIL.replace_all(&text, "DETAIL: [removed]");
    let text = DEBUG_DETAIL.replace_all(&text, "detail: [removed]");
    let text = URL.replace_all(&text, "[url]");
    let text = TOKEN.replace_all(&text, "[token]");
    let text = ADDRESS.replace_all(&text, "[address]");
    IP.replace_all(&text, |found: &regex::Captures| {
        let ip = &found[0];
        if ip.starts_with("127.") {
            ip.to_owned()
        } else {
            "[ip]".to_owned()
        }
    })
    .into_owned()
}

#[cfg(test)]
mod tests {
    use super::{redact, scrub};
    use sentry::protocol::{Event, Exception, Mechanism};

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

    #[test]
    fn redact_replaces_addresses_with_letters_beyond_ascii() {
        assert_eq!(
            redact("couldn't deliver to josé@exämple.de, or 用户@例子.广告"),
            "couldn't deliver to [address], or [address]"
        );
    }

    #[test]
    fn redact_replaces_urls_and_ip_addresses() {
        assert_eq!(
            redact(
                "Error performing PUT https://s3.example.com/posthouse/ws/ab12?x=1 \
                 from 203.0.113.7: the blocklist answered 127.255.255.254"
            ),
            "Error performing PUT [url] \
             from [ip]: the blocklist answered 127.255.255.254"
        );
    }

    #[test]
    fn redact_removes_what_a_panic_said() {
        assert_eq!(
            redact("task 12 panicked with message \"inside 'é' of `Subject: hello`\""),
            "task 12 panicked [message removed]"
        );
        assert_eq!(
            redact("panicked: byte index 3 is not a char boundary"),
            "panicked [message removed]"
        );
    }

    #[test]
    fn scrub_removes_what_a_panic_said() {
        let event = Event {
            exception: vec![Exception {
                ty: "panic".into(),
                value: Some("byte index 3 is inside 'é' of `Subject: hello`".into()),
                mechanism: Some(Mechanism {
                    ty: "panic".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }]
            .into(),
            ..Default::default()
        };

        let scrubbed = scrub(event);

        assert_eq!(
            scrubbed.exception.values[0].value.as_deref(),
            Some("[panic message removed]")
        );
    }
}

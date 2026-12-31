//! The engine logs through `tracing`. Each engine has its own subscriber,
//! which passes events at or above its level to the app's `Logger`. Other
//! crates' events pass only as warnings and errors, unless the crate is
//! listed in [`LISTED_CRATES`]; tungstenite's never pass.

use std::fmt::Write as _;
use std::sync::Arc;

use tracing::field::{Field, Visit};
use tracing::{Dispatch, Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

/// How much an event matters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    fn tracing(self) -> tracing::Level {
        match self {
            LogLevel::Error => tracing::Level::ERROR,
            LogLevel::Warn => tracing::Level::WARN,
            LogLevel::Info => tracing::Level::INFO,
            LogLevel::Debug => tracing::Level::DEBUG,
            LogLevel::Trace => tracing::Level::TRACE,
        }
    }

    fn from_tracing(level: tracing::Level) -> LogLevel {
        match level {
            tracing::Level::ERROR => LogLevel::Error,
            tracing::Level::WARN => LogLevel::Warn,
            tracing::Level::INFO => LogLevel::Info,
            tracing::Level::DEBUG => LogLevel::Debug,
            _ => LogLevel::Trace,
        }
    }
}

/// Where the engine's warnings and errors go, such as Sentry. Messages
/// carry IDs, versions and problem types, never mail content, addresses,
/// subjects or tokens.
pub trait Logger: Send + Sync {
    fn log(&self, level: LogLevel, message: String);
}

/// A subscriber that passes events at `level` or above to `logger`.
pub(crate) fn dispatch(logger: Arc<dyn Logger>, level: LogLevel) -> Dispatch {
    let layer = ToLogger {
        logger,
        level: level.tracing(),
    };
    Dispatch::new(tracing_subscriber::registry().with(layer))
}

/// The crates whose debug and trace events reach the `Logger` too: the
/// engine and the network, TLS and database crates, whose detail explains a
/// failing sync. Another crate's may carry mail content or tokens, such as
/// html5ever's trace of the HTML it parses, so it passes only as warnings
/// and errors. Check what a crate logs before listing it.
const LISTED_CRATES: [&str; 7] = [
    "posthouse_engine",
    "reqwest",
    "hyper",
    "hyper_util",
    "h2",
    "rustls",
    "rusqlite",
];

/// The crates whose events never reach the `Logger`: tungstenite's
/// handshake trace holds the `Authorization` header, so the access token.
const HIDDEN_CRATES: [&str; 2] = ["tungstenite", "tokio_tungstenite"];

/// Whether an event from `target`, a module path, at `level` reaches the
/// `Logger`, given that `level` is at or above the `Logger`'s.
fn passes(target: &str, level: tracing::Level) -> bool {
    let krate = target.split("::").next().unwrap_or(target);
    // More verbose levels are greater.
    !HIDDEN_CRATES.contains(&krate)
        && (level <= tracing::Level::WARN || LISTED_CRATES.contains(&krate))
}

struct ToLogger {
    logger: Arc<dyn Logger>,
    level: tracing::Level,
}

impl<S: Subscriber> Layer<S> for ToLogger {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let level = *event.metadata().level();
        // More verbose levels are greater.
        if level > self.level {
            return;
        }
        let mut line = Line::default();
        event.record(&mut line);
        // A `log` record bridged to `tracing` has the target `log`, and its
        // own in the `log.target` field.
        let target = line.target.as_deref().unwrap_or(event.metadata().target());
        if !passes(target, level) {
            return;
        }
        self.logger.log(LogLevel::from_tracing(level), line.text);
    }
}

/// The message first, then each other field as `name=value`. Of a
/// bridged `log` record's own fields, only `log.target` is kept, which
/// names the crate.
#[derive(Default)]
struct Line {
    text: String,
    /// A bridged `log` record's target.
    target: Option<String>,
}

/// The `log` record fields left out of the line.
const LOG_PLACE: [&str; 3] = ["log.module_path", "log.file", "log.line"];

impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let rest = std::mem::take(&mut self.text);
            let _ = write!(self.text, "{value:?}{rest}");
        } else if !LOG_PLACE.contains(&field.name()) {
            let _ = write!(self.text, " {}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "log.target" {
            self.target = Some(value.to_owned());
        }
        if field.name() == "message" {
            self.text.insert_str(0, value);
        } else if !LOG_PLACE.contains(&field.name()) {
            let _ = write!(self.text, " {}={value}", field.name());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, Once};

    use super::{LogLevel, Logger, dispatch};

    /// Waited for by every test, since a `log` record made while another installs it is lost.
    static PASSES_ON_LOG_RECORDS: Once = Once::new();

    /// Keeps what reaches the `Logger`.
    #[derive(Default)]
    struct Logs(Mutex<Vec<String>>);

    impl Logger for Logs {
        fn log(&self, level: LogLevel, message: String) {
            self.0.lock().unwrap().push(format!("{level:?} {message}"));
        }
    }

    /// What reaches a `Logger` at trace level while `f` runs, with `log`
    /// records passed on to `tracing` as an app might.
    fn logged(f: impl FnOnce()) -> Vec<String> {
        use tracing_subscriber::util::SubscriberInitExt;
        PASSES_ON_LOG_RECORDS.call_once(|| tracing_subscriber::registry().init());
        let logs = Arc::new(Logs::default());
        tracing::dispatcher::with_default(&dispatch(logs.clone(), LogLevel::Trace), f);
        logs.0.lock().unwrap().clone()
    }

    #[test]
    fn the_listed_crates_debug_and_trace_events_reach_the_logger() {
        let logs = logged(|| {
            tracing::debug!(target: "hyper_util::client", "connecting");
            log::trace!(target: "rustls::client::hs", "sending ClientHello");
        });

        assert_eq!(
            logs,
            [
                "Debug connecting",
                "Trace sending ClientHello log.target=rustls::client::hs",
            ]
        );
    }

    #[test]
    fn tungstenite_events_never_reach_the_logger() {
        let logs = logged(|| {
            log::trace!(target: "tungstenite::handshake::client", "Authorization: Bearer pha_1");
            log::error!(target: "tungstenite::protocol", "pha_1");
            tracing::trace!(target: "tokio_tungstenite", "pha_1");
            tracing::warn!(target: "tokio_tungstenite::compat", "pha_1");
        });

        assert_eq!(logs, Vec::<String>::new());
    }

    #[test]
    fn other_crates_pass_only_warnings_and_errors() {
        let logs = logged(|| {
            log::trace!(target: "html5ever::tokenizer", "got characters \"Lunch\"");
            tracing::debug!(target: "ammonia", "cleaning");
            log::warn!(target: "html5ever::tree_builder", "unexpected token");
            tracing::error!(target: "ammonia", "failed");
        });

        assert_eq!(
            logs,
            [
                "Warn unexpected token log.target=html5ever::tree_builder",
                "Error failed",
            ]
        );
    }

    #[test]
    fn crates_are_matched_by_their_whole_name() {
        let logs = logged(|| {
            log::debug!(target: "rustls_pemfile", "a crate not listed");
            log::warn!(target: "tungstenite_extra", "a crate not hidden");
        });

        assert_eq!(
            logs,
            ["Warn a crate not hidden log.target=tungstenite_extra"]
        );
    }
}

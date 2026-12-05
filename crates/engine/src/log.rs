//! The engine logs through `tracing`. Each engine has its own subscriber,
//! which passes events at or above its level to the app's `Logger`, except
//! tungstenite's, which never pass.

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

/// The crates whose events never reach the `Logger`: tungstenite's
/// handshake trace holds the `Authorization` header, so the access token.
const HIDDEN_CRATES: [&str; 2] = ["tungstenite", "tokio_tungstenite"];

/// Whether an event from `target`, a module path, is from a hidden crate.
fn hidden(target: &str) -> bool {
    let krate = target.split("::").next().unwrap_or(target);
    HIDDEN_CRATES.contains(&krate)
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
        if hidden(target) {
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
    use std::sync::{Arc, Mutex};

    use super::{LogLevel, Logger, dispatch};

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
        let _ = tracing_subscriber::registry().try_init();
        let logs = Arc::new(Logs::default());
        tracing::dispatcher::with_default(&dispatch(logs.clone(), LogLevel::Trace), f);
        logs.0.lock().unwrap().clone()
    }

    #[test]
    fn other_crates_debug_and_trace_events_reach_the_logger() {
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
    fn a_crate_whose_name_starts_like_tungstenites_still_logs() {
        let logs = logged(|| log::debug!(target: "tungstenite_extra", "kept"));

        assert_eq!(logs.len(), 1, "{logs:?}");
    }
}

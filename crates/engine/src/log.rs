//! The engine logs through `tracing`. Each engine has its own subscriber,
//! which passes events at or above its level to the app's `Logger`. Other
//! crates' events pass only as warnings and errors.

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

/// The target of the engine's own events, and its modules'.
const OWN_TARGET: &str = "posthouse_engine";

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
        // Other crates' debug and trace events can carry what the engine's
        // never do: tungstenite's handshake trace has the access token. A
        // `log` record bridged to `tracing` has the target `log`, so this
        // catches those too.
        if level > tracing::Level::WARN && !event.metadata().target().starts_with(OWN_TARGET) {
            return;
        }
        let mut line = Line::default();
        event.record(&mut line);
        self.logger.log(LogLevel::from_tracing(level), line.0);
    }
}

/// The message first, then each other field as `name=value`.
#[derive(Default)]
struct Line(String);

impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let rest = std::mem::take(&mut self.0);
            let _ = write!(self.0, "{value:?}{rest}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.0.insert_str(0, value);
        } else {
            let _ = write!(self.0, " {}={value}", field.name());
        }
    }
}

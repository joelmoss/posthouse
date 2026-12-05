//! The app's callbacks, as foreign traits Swift implements, each wrapped
//! into the engine's own trait.

use std::sync::Arc;

use posthouse_engine::engine as eng;
use posthouse_engine::log as engine_log;
use posthouse_engine::store as engine_store;
use posthouse_protocol as protocol;

use crate::records::{LogLevel, MailView, SignedOutReason, SyncStatus, TokenPair};

/// Keeps the token pair, in the Keychain. Every new pair reaches `save`
/// before the engine uses it, so the app must keep it before returning.
#[uniffi::export(with_foreign)]
pub trait TokenStore: Send + Sync {
    fn save(&self, tokens: TokenPair);
}

/// Hears what the engine does in the background.
#[uniffi::export(with_foreign)]
pub trait Observer: Send + Sync {
    /// These Views have new rows, or rows that changed or went.
    fn views_changed(&self, views: Vec<MailView>);
    fn status(&self, status: SyncStatus);
    /// The engine has deleted its data. The app deletes the tokens and
    /// shows the sign-in screen.
    fn signed_out(&self, reason: SignedOutReason);
}

/// Where the engine's warnings and errors go, such as Sentry. Named
/// `EngineLogger` so it doesn't clash with `os.Logger`.
#[uniffi::export(with_foreign)]
pub trait EngineLogger: Send + Sync {
    fn log(&self, level: LogLevel, message: String);
}

struct ToTokenStore(Arc<dyn TokenStore>);

impl eng::TokenStore for ToTokenStore {
    fn save(&self, tokens: protocol::TokenPair) {
        self.0.save(tokens.into());
    }
}

struct ToObserver(Arc<dyn Observer>);

impl eng::Observer for ToObserver {
    fn views_changed(&self, views: Vec<engine_store::View>) {
        self.0
            .views_changed(views.into_iter().map(Into::into).collect());
    }

    fn status(&self, status: eng::SyncStatus) {
        self.0.status(status.into());
    }

    fn signed_out(&self, reason: eng::SignedOutReason) {
        self.0.signed_out(reason.into());
    }
}

struct ToLogger(Arc<dyn EngineLogger>);

impl engine_log::Logger for ToLogger {
    fn log(&self, level: engine_log::LogLevel, message: String) {
        self.0.log(level.into(), message);
    }
}

pub(crate) fn token_store(store: Arc<dyn TokenStore>) -> Arc<dyn eng::TokenStore> {
    Arc::new(ToTokenStore(store))
}

pub(crate) fn observer(observer: Arc<dyn Observer>) -> Arc<dyn eng::Observer> {
    Arc::new(ToObserver(observer))
}

pub(crate) fn logger(logger: Arc<dyn EngineLogger>) -> Arc<dyn engine_log::Logger> {
    Arc::new(ToLogger(logger))
}

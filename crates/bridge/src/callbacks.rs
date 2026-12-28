//! The app's callbacks, as foreign traits Swift implements, each wrapped
//! into the engine's own trait.

use std::sync::Arc;

use posthouse_engine::engine as eng;
use posthouse_engine::log as engine_log;
use posthouse_engine::store as engine_store;
use posthouse_protocol as protocol;

use crate::records::{LogLevel, MailView, SignedOutReason, SyncStatus, TokenPair};

/// Keeps the token pair, in the Keychain. Every new pair reaches `save`
/// before the engine uses it, so the app must keep it before returning, or
/// throw. After a throw the engine still uses the new pair, which is the
/// only one the server now accepts, and offers it again until it is kept.
#[uniffi::export(with_foreign)]
pub trait TokenStore: Send + Sync {
    fn save(&self, tokens: TokenPair) -> Result<(), TokenSaveError>;
}

/// Why the app couldn't keep a token pair, such as a locked Keychain. The
/// engine logs the reason, so it must not hold the tokens.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum TokenSaveError {
    #[error("{reason}")]
    Failed { reason: String },
}

/// Swift threw some other error.
impl From<uniffi::UnexpectedUniFFICallbackError> for TokenSaveError {
    fn from(error: uniffi::UnexpectedUniFFICallbackError) -> TokenSaveError {
        TokenSaveError::Failed {
            reason: error.reason,
        }
    }
}

/// Hears what the engine does in the background.
#[uniffi::export(with_foreign)]
pub trait Observer: Send + Sync {
    /// These Views have new rows, or rows that changed or went.
    fn views_changed(&self, views: Vec<MailView>);
    fn status(&self, status: SyncStatus);
    /// A large upload has begun, got further or ended. `Engine.uploads` says how far each is.
    fn uploads_changed(&self);
    /// The download of an attachment has begun, got further or ended.
    /// `Engine.attachment_downloads` says how far each is.
    fn downloads_changed(&self);
    /// The outbox gave up an Action, so its effect has gone.
    /// `Engine.dropped_actions` says which, and why.
    fn actions_dropped(&self);
    /// The sign-in has ended, and the engine has deleted its data, unless
    /// the reason is `SignInAgain`. The app deletes the tokens and shows the
    /// sign-in screen.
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
    fn save(&self, tokens: protocol::TokenPair) -> Result<(), eng::TokenSaveError> {
        self.0
            .save(tokens.into())
            .map_err(|TokenSaveError::Failed { reason }| eng::TokenSaveError(reason))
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

    fn uploads_changed(&self) {
        self.0.uploads_changed();
    }

    fn downloads_changed(&self) {
        self.0.downloads_changed();
    }

    fn actions_dropped(&self) {
        self.0.actions_dropped();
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

#[cfg(test)]
mod tests {
    use super::*;

    struct LockedKeychain;

    impl TokenStore for LockedKeychain {
        fn save(&self, _: TokenPair) -> Result<(), TokenSaveError> {
            Err(TokenSaveError::Failed {
                reason: "the Keychain is locked".into(),
            })
        }
    }

    #[test]
    fn a_save_the_app_refuses_reaches_the_engine_with_its_reason() {
        let store = token_store(Arc::new(LockedKeychain));
        let pair = protocol::TokenPair {
            device_id: uuid::Uuid::nil(),
            access_token: "pha_1".into(),
            access_expires_at: "2026-12-05T12:00:00Z".into(),
            refresh_token: "phr_1".into(),
            refresh_expires_at: "2027-03-05T12:00:00Z".into(),
        };

        assert_eq!(
            store.save(pair),
            Err(eng::TokenSaveError("the Keychain is locked".into()))
        );
    }
}

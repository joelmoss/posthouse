//! The on-device core: local store, search, sync client and outbox,
//! exported to the apps through UniFFI by `crates/bridge`.

pub(crate) mod answer;
pub(crate) mod attachments;
pub mod auth;
pub mod bodies;
pub(crate) mod downloads;
pub mod engine;
pub mod log;
pub mod lost_changes;
pub(crate) mod markup;
pub(crate) mod quote;
pub mod sanitise;
pub(crate) mod status;
pub mod store;
pub(crate) mod stylesheets;
pub mod sync;
pub(crate) mod whole;

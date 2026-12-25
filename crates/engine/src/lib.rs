//! The on-device core: local store, search, sync client and outbox,
//! exported to the apps through UniFFI by `crates/bridge`.

pub mod auth;
pub mod bodies;
pub mod engine;
pub mod log;
pub mod lost_changes;
pub mod sanitise;
pub mod store;
pub mod sync;

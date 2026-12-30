//! The Posthouse server: the API, the website, and the ingest, delivery and
//! scheduler workers.
//!
//! Only this crate reads or writes Postgres (see docs/adr/0002).

pub mod actions;
pub mod address;
pub mod admin;
pub mod audit;
pub mod auth;
pub mod checks;
pub mod cleanup;
pub mod daily_limit;
pub mod db;
pub mod deleting;
pub mod deliver;
pub mod delivery_report;
pub mod dkim;
pub mod drafts;
pub mod heartbeat;
pub mod history;
pub mod http;
pub mod ingest;
pub mod jobs;
pub mod live;
pub mod lmtp;
pub mod mailbox;
pub mod mailbox_name;
pub mod master_key;
pub mod me;
pub mod operator;
pub mod outbound;
pub mod own_domain;
pub mod problem;
pub mod raw;
pub mod report;
pub mod rspamd;
pub mod sending;
pub mod sign_up;
pub mod socketmap;
pub mod state;
pub mod storage;
pub mod suppressed;
pub mod sync;
pub mod uploads;
pub mod web;

//! What a draft with an 18 MB file, about the most that fits, costs to save again and again.
//!
//!     cargo run --release --package posthouse-engine --example attachments
//!
//! `attach` copies the file in. `save` builds the raw message, works out its hash and queues it,
//! all on the thread that writes, so it is also the longest that any other write waits. `keep` is
//! what typing waits for. The last is what it would cost to keep each raw message in the store
//! instead.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use posthouse_engine::engine::{
    Engine, EngineConfig, Observer, SignedOutReason, SyncStatus, TokenSaveError, TokenStore,
};
use posthouse_engine::log::{LogLevel, Logger};
use posthouse_engine::store::{DraftContent, FileSource, View};
use posthouse_engine::sync::AppVersion;
use posthouse_protocol::{MailboxSummary, Platform, TokenPair};
use uuid::Uuid;

const RUNS: usize = 30;
const FILE: usize = 18 * 1024 * 1024;

struct Nobody;

impl Observer for Nobody {
    fn views_changed(&self, _: Vec<View>) {}
    fn status(&self, _: SyncStatus) {}
    fn actions_dropped(&self) {}
    fn signed_out(&self, _: SignedOutReason) {}
}

impl TokenStore for Nobody {
    fn save(&self, _: TokenPair) -> Result<(), TokenSaveError> {
        Ok(())
    }
}

impl Logger for Nobody {
    fn log(&self, _: LogLevel, _: String) {}
}

/// The median and the longest.
fn tell(what: &str, mut times: Vec<Duration>) {
    times.sort_unstable();
    let last = times[times.len() - 1];
    println!("  {what:<8} {:>8.1?}  {last:>8.1?}", times[times.len() / 2]);
}

fn store_size(dir: &Path) -> u64 {
    let size = |name| std::fs::metadata(dir.join(name)).map_or(0, |about| about.len());
    size("store.sqlite") + size("store.sqlite-wal")
}

#[tokio::main]
async fn main() {
    let dir = tempfile::tempdir().unwrap();
    let config = EngineConfig {
        data_dir: dir.path().to_owned(),
        // Nothing listens there, and it is never started.
        server_url: "http://127.0.0.1:1".into(),
        app: AppVersion {
            platform: Platform::Mac,
            version: "1".into(),
            build: "1".into(),
        },
        signed_in: None,
    };
    let tokens = TokenPair {
        device_id: Uuid::nil(),
        access_token: "a".into(),
        access_expires_at: "2100-01-01T00:00:00Z".into(),
        refresh_token: "r".into(),
        refresh_expires_at: "2100-01-01T00:00:00Z".into(),
    };
    let nobody = Arc::new(Nobody);
    let engine = Engine::open(config, tokens, nobody.clone(), nobody.clone(), nobody).unwrap();
    let (mailbox, id) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let summary = MailboxSummary {
        id: mailbox,
        workspace_id: mailbox,
        primary_address: Some("ann@example.org".into()),
        name: None,
        addresses: Vec::new(),
        version: 1,
    };
    let store = engine.store().unwrap();
    store.write(move |w| w.put_mailbox(&summary)).unwrap();

    let mut holds = vec![0; FILE];
    fastrand::fill(&mut holds);
    let source = dir.path().join("source");
    std::fs::write(&source, &holds).unwrap();
    let began = Instant::now();
    let source = FileSource::Path(source);
    let kind = "application/pdf".to_owned();
    let attaching = engine.attach_file(mailbox, id, "large.pdf".into(), kind, source);
    attaching.await.unwrap();
    println!("a draft with a file of {} MB", FILE / 1024 / 1024);
    tell("attach", vec![began.elapsed()]);

    let before = store_size(dir.path());
    let (mut keeps, mut saves) = (Vec::new(), Vec::new());
    for n in 0..RUNS {
        let content = DraftContent {
            text: format!("text {n}"),
            ..DraftContent::default()
        };
        let began = Instant::now();
        engine.write_draft(mailbox, id, content).await.unwrap();
        keeps.push(began.elapsed());
        let began = Instant::now();
        engine.save_draft(mailbox, id).await.unwrap();
        saves.push(began.elapsed());
    }
    tell("keep", keeps);
    tell("save", saves);
    let grown = store_size(dir.path()).saturating_sub(before);
    println!("  the store grew by {} KB in {RUNS} saves", grown / 1024);

    let other = dir.path().join("blobs");
    std::fs::create_dir(&other).unwrap();
    let db = rusqlite::Connection::open(other.join("store.sqlite")).unwrap();
    db.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))
        .unwrap();
    db.execute("CREATE TABLE raws (n INTEGER PRIMARY KEY, raw BLOB)", [])
        .unwrap();
    holds.resize(FILE / 3 * 4, 0);
    let mut writes = Vec::new();
    let mut largest = 0;
    for n in 0..RUNS {
        let began = Instant::now();
        db.execute(
            "INSERT INTO raws VALUES (?1, ?2)",
            rusqlite::params![n, holds],
        )
        .unwrap();
        db.execute("DELETE FROM raws WHERE n < ?1", [n]).unwrap();
        writes.push(began.elapsed());
        largest = largest.max(store_size(&other));
    }
    tell("in store", writes);
    println!(
        "  with each in the store, it takes up to {} MB",
        largest / 1024 / 1024
    );
}

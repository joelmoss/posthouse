//! The local store: a copy of each Mailbox's server state in SQLite, the outbox
//! of Actions laid over it, and the queries the message list reads (docs/engine.md, "The store").
//!
//! One writer thread takes every write, each inside one transaction. Reads go
//! through a pool of read-only connections, and with SQLite in WAL mode they
//! never wait on a write.

mod bodies;
mod deleting;
mod drafts;
mod files;
mod labels;
mod meant;
mod outbox;
mod reads;
mod replies;
mod sending;
mod writes;

use std::ffi::OsString;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Condvar, Mutex};
use std::thread::{JoinHandle, ThreadId};
use std::time::Duration;

use posthouse_protocol::{LabelRole, Person};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction, TransactionBehavior};
use uuid::Uuid;

pub use bodies::BodySource;
pub use deleting::Unwanted;
pub use drafts::{DraftContent, DraftPlace, DraftState, GivenUp, OpenDraft};
pub(crate) use files::Raw;
pub(crate) use files::Staged;
pub use files::{AttachedFile, FILES_DIR, FileRefusal, FileSource};
pub use labels::LabelRefusal;
pub(crate) use outbox::NextSave;
pub use outbox::{DropReason, DroppedAction, FlagDone, LabelChange, LabelsDone, Position};
pub(crate) use replies::{Answered, Answering, Begun, People};
pub use replies::{LeftOut, Quote, ReplyTo, WhyLeftOut};
pub use sending::{RecipientField, SendRefusal, send_refusal};
pub use writes::Writes;

/// The migrations, in order. A store's `user_version` is how many of them it
/// has run.
const MIGRATIONS: &[&str] = &[
    include_str!("store/migrations/0001_store.sql"),
    include_str!("store/migrations/0002_bodies.sql"),
    include_str!("store/migrations/0003_history.sql"),
    include_str!("store/migrations/0004_last_me.sql"),
    include_str!("store/migrations/0005_outbox.sql"),
    include_str!("store/migrations/0006_dropped_labels.sql"),
    include_str!("store/migrations/0007_replaced_labels.sql"),
    include_str!("store/migrations/0008_trash.sql"),
    include_str!("store/migrations/0009_outbox_labels.sql"),
    include_str!("store/migrations/0010_drafts.sql"),
    include_str!("store/migrations/0011_undos.sql"),
    include_str!("store/migrations/0012_meant.sql"),
    include_str!("store/migrations/0013_deleting.sql"),
    include_str!("store/migrations/0014_sending.sql"),
    include_str!("store/migrations/0015_files.sql"),
    include_str!("store/migrations/0016_attachments.sql"),
    include_str!("store/migrations/0017_replies.sql"),
    include_str!("store/migrations/0018_forwards.sql"),
    include_str!("store/migrations/0019_sent_already.sql"),
    include_str!("store/migrations/0020_every_mac_asks.sql"),
    include_str!("store/migrations/0021_mailbox_names.sql"),
];

/// The version at which a Thread's row stopped describing its Messages in Trash. SQL can't work out
/// the rows of an older store again, so [`migrate`] does.
const TRASH_APART: i64 = 8;

/// The version at which a Thread's row began to say whether it has an attachment.
const ATTACHMENTS_SHOWN: i64 = 16;

/// How many read-only connections the pool keeps.
const READERS: usize = 4;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a store call failed. What it says is logged and reported, so it never quotes SQLite, whose
/// messages can hold the store's path, nor a value from the store, which could be mail.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}", describe_sqlite(.0))]
    Sqlite(#[from] rusqlite::Error),
    #[error("the store's changes are there without its database")]
    LoneWal,
    #[error("an I/O call failed: {:?}", .0.kind())]
    Io(#[from] std::io::Error),
    #[error("the store holds JSON it can't read ({:?})", .0.classify())]
    Json(#[from] serde_json::Error),
    #[error("the Mailbox {0} isn't in the store")]
    UnknownMailbox(Uuid),
    #[error("the store holds a dropped Action with no reason it knows")]
    UnknownDropReason,
    /// The person is told why, so it holds the name another Label has. That is never logged.
    #[error("a Label can't have that name, or can't change")]
    LabelRefused(LabelRefusal),
    /// The draft would be larger than the server takes. It is kept here.
    #[error("the draft is too large to save")]
    DraftTooLarge,
    #[error("the draft has gone")]
    DraftGone,
    /// It waits to be sent, so it can't be written on.
    #[error("the draft is being sent")]
    DraftSending,
    /// The person is told why, so it holds what they typed. That is never logged.
    #[error("the draft can't be sent as it is")]
    SendRefused(SendRefusal),
    /// The draft is as it was.
    #[error("the file can't be attached: {0:?}")]
    FileRefused(FileRefusal),
    /// The draft says something else than the raw message it was to be opened from.
    #[error("the draft has changed")]
    DraftChanged,
    #[error("the store's writer has stopped")]
    WriterStopped,
    /// `Store::write` was called from inside a write, where it would wait
    /// on itself forever.
    #[error("a write can't start inside another write")]
    NestedWrite,
    /// SQLite refused WAL mode, as it does for an in-memory database or a
    /// file system without shared memory.
    #[error("the store needs WAL mode, but SQLite chose {0}")]
    NotWal(String),
    /// A newer engine made or migrated the store. It may hold what the
    /// server doesn't, so it is left as it is until the app is updated.
    #[error("the store is at version {found}, but this engine knows only {known}")]
    TooNew { found: i64, known: i64 },
}

impl Error {
    /// Whether a save failed for what only its own draft holds: it is too large, or a file of it
    /// can't be read. Then the draft stays here for when it can be saved, and holds up nothing
    /// else.
    fn is_of_one_draft(&self) -> bool {
        matches!(self, Error::DraftTooLarge | Error::Io(_))
    }
}

fn describe_sqlite(error: &rusqlite::Error) -> String {
    use rusqlite::Error as Sqlite;
    match error {
        Sqlite::SqliteFailure(code, _) | Sqlite::SqlInputError { error: code, .. } => {
            format!("SQLite failed: {code}")
        }
        Sqlite::FromSqlConversionFailure(column, found, _) => {
            format!("SQLite failed: column {column} holds {found} that can't be read")
        }
        Sqlite::InvalidColumnType(_, name, found) => {
            format!("SQLite failed: column {name} holds {found}")
        }
        _ => "SQLite failed".into(),
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// One Label of one Mailbox, as an app lists it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct View {
    pub mailbox_id: Uuid,
    pub label_id: Uuid,
}

/// What the last `/v1/me` said of the Device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LastMe {
    /// The User the store belongs to.
    pub user_id: Uuid,
    /// The history the server was in.
    pub history: Uuid,
}

/// A Thread as a View lists it. In the Trash View it describes the Thread's Messages in Trash, and
/// in any other the rest: "its Messages" below.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub thread_id: Uuid,
    /// The newest `received_at` among the Messages carrying the View's
    /// Label: what the View sorts by.
    pub sorted_at: String,
    /// The newest Message's `received_at`.
    pub received_at: String,
    /// The newest Message's subject.
    pub subject: String,
    /// The newest Message's snippet.
    pub snippet: String,
    /// Everyone in `from`, `to` and `cc` of its Messages, oldest Message
    /// first, each address once.
    pub people: Vec<Person>,
    pub message_count: i64,
    /// Whether any of its Messages lacks the Read Flag.
    pub unread: bool,
    /// Whether any of its Messages is Starred.
    pub starred: bool,
    /// Whether any of its Messages waits to be sent.
    pub is_sending: bool,
    /// Whether any of its Messages has an attachment.
    pub has_attachments: bool,
}

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

pub struct Store {
    writer: Option<mpsc::Sender<Job>>,
    writer_thread: Option<JoinHandle<()>>,
    /// The writer thread's ID, so a write started on it fails rather than
    /// waiting on itself.
    writer_id: ThreadId,
    readers: Readers,
}

impl Store {
    /// Opens the store at `path`, making it if it isn't there, and runs the
    /// migrations an older engine's store lacks. A newer engine's store
    /// fails with [`Error::TooNew`], and every file stays as it was.
    pub fn open(path: impl AsRef<Path>) -> Result<Store> {
        Store::open_checked(path.as_ref(), |_| Ok(())).map(|(store, ())| store)
    }

    /// `open`, for an engine that knows these migrations.
    #[cfg(test)]
    fn open_at(path: &Path, migrations: &[&str]) -> Result<Store> {
        Store::open_checked_at(path, migrations, |_| Ok(())).map(|(store, ())| store)
    }

    /// `open`, for a caller with more that can fail. `check` runs once the store is migrated, in the
    /// migrations' transaction, and may write. If it fails, or anything else does, none of it is
    /// committed, so an older engine can still open the store.
    pub(crate) fn open_checked<T, E: From<Error>>(
        path: &Path,
        check: impl FnOnce(&Writes<'_>) -> Result<T, E>,
    ) -> Result<(Store, T), E> {
        Store::open_checked_at(path, MIGRATIONS, check)
    }

    /// `open_checked`, for an engine that knows these migrations.
    fn open_checked_at<T, E: From<Error>>(
        path: &Path,
        migrations: &[&str],
        check: impl FnOnce(&Writes<'_>) -> Result<T, E>,
    ) -> Result<(Store, T), E> {
        let mut conn = open_writer(path, migrations)?;
        // Everything that can fail comes before the commit.
        let readers = Readers::open(path)?;
        let (hand_over, handed) = mpsc::channel::<Connection>();
        let (writer, jobs) = mpsc::channel::<Job>();
        let writer_thread = std::thread::Builder::new()
            .name("posthouse-store-writer".into())
            .spawn(move || {
                // None comes if the open fails.
                let Ok(mut conn) = handed.recv() else { return };
                for job in jobs {
                    job(&mut conn);
                }
            })
            .map_err(Error::from)?;

        let tx = migrate(&mut conn, migrations)?;
        let checked = check(&Writes::new(&tx))?;
        tx.commit().map_err(Error::from)?;

        // The store is this engine's now, so nothing below may fail the open. All that is lost if
        // these don't work is some speed, and a smaller WAL.
        let _ = conn.pragma_update(None, "cache_spill", true);
        let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false);
        // Nobody can go on with a reply or a forward that was only begun.
        let _ = conn.execute(replies::FORGET_REPLIES, []);
        files::sweep(&conn, true);
        // The thread waits for it, so this can't fail either.
        let _ = hand_over.send(conn);

        let store = Store {
            writer: Some(writer),
            writer_id: writer_thread.thread().id(),
            writer_thread: Some(writer_thread),
            readers,
        };
        Ok((store, checked))
    }

    /// Reads the store as this engine would find it, and leaves it as it was: an older engine's is
    /// migrated only for `read`.
    pub(crate) fn inspect<T>(
        path: &Path,
        read: impl FnOnce(&Writes<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut conn = open_writer(path, MIGRATIONS)?;
        let tx = migrate(&mut conn, MIGRATIONS)?;
        // Dropping the transaction rolls it back.
        read(&Writes::new(&tx))
    }

    /// Runs `f` on the writer thread, inside one transaction, and waits for
    /// it. The transaction commits if `f` returns `Ok`, and rolls back if it
    /// returns an error or panics. The Threads it touched are worked out
    /// again just before it commits.
    ///
    /// Calling `write` from inside `f` fails with [`Error::NestedWrite`].
    pub fn write<R, F>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&Writes<'_>) -> Result<R> + Send + 'static,
        R: Send + 'static,
    {
        self.write_views(f).map(|(value, _)| value)
    }

    /// Like [`Store::write`], and also returns the Views the write changed,
    /// in order: each View a touched Thread was in before or after, and each
    /// Label added, changed or removed.
    pub fn write_views<R, F>(&self, f: F) -> Result<(R, Vec<View>)>
    where
        F: FnOnce(&Writes<'_>) -> Result<R> + Send + 'static,
        R: Send + 'static,
    {
        if std::thread::current().id() == self.writer_id {
            return Err(Error::NestedWrite);
        }
        let (reply, answer) = mpsc::sync_channel(1);
        let job: Job = Box::new(move |conn| {
            let mut frees_files = false;
            let outcome = panic::catch_unwind(AssertUnwindSafe(|| -> Result<(R, Vec<View>)> {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let writes = Writes::new(&tx);
                let value = f(&writes);
                frees_files = writes.frees_files.get();
                let value = value?;
                writes.refresh_touched_threads()?;
                let views = writes.take_views();
                drop(writes);
                tx.commit()?;
                Ok((value, views))
            }));
            // Only now, since a write that failed forgot nothing after all.
            if frees_files {
                files::sweep(conn, false);
            }
            let _ = reply.send(outcome);
        });
        let writer = self.writer.as_ref().ok_or(Error::WriterStopped)?;
        writer.send(job).map_err(|_| Error::WriterStopped)?;
        match answer.recv().map_err(|_| Error::WriterStopped)? {
            Ok(result) => result,
            Err(payload) => panic::resume_unwind(payload),
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // The readers close first, so the writer's connection is the last
        // one open. Only a connection that can write checkpoints the WAL
        // and removes the `-wal` file as it closes.
        self.readers.close();
        // Closing the channel ends the writer thread once its queue is done.
        self.writer.take();
        if let Some(thread) = self.writer_thread.take() {
            let _ = thread.join();
        }
    }
}

/// A connection that writes, to a store no newer than `migrations`. Until it commits, it changes
/// neither the database file nor the WAL, and closing it leaves a WAL that was there alone.
fn open_writer(path: &Path, migrations: &[&str]) -> Result<Connection> {
    if is_lone_wal(path)? {
        return Err(Error::LoneWal);
    }
    // Before the store is opened for writing, which alone changes its files: closing it again would
    // check its WAL in and delete it.
    check_version(version_on_disk(path)?, migrations)?;
    let keep_wal = has_wal(path)?;
    let conn = Connection::open(path)?;
    // Before any pragma, so that one waits for another opener too.
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, keep_wal)?;
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(Error::NotWal(mode));
    }
    // Or a transaction too big for the cache goes into the WAL before it commits.
    conn.pragma_update(None, "cache_spill", false)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(conn)
}

/// Runs the migrations the store hasn't run, and sets its `user_version`, in the transaction it
/// returns, for the caller to commit. It is `IMMEDIATE` and reads the version too, so a second
/// opener of a new file waits, then sees the version reached.
fn migrate<'c>(conn: &'c mut Connection, migrations: &[&str]) -> Result<Transaction<'c>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let done: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    // Again, since a newer engine may have opened the store meanwhile.
    check_version(done, migrations)?;
    let known = migrations.len() as i64;
    for (version, sql) in (1_i64..).zip(migrations) {
        if version > done {
            tx.execute_batch(sql)?;
        }
    }
    if (done..known).contains(&(TRASH_APART - 1)) {
        Writes::new(&tx).work_out_trash()?;
    }
    if (done..known).contains(&(ATTACHMENTS_SHOWN - 1)) {
        Writes::new(&tx).work_out_attachments()?;
    }
    if done < known {
        tx.pragma_update(None, "user_version", known)?;
    }
    Ok(tx)
}

/// Fails if a store at version `found` is a newer engine's.
fn check_version(found: i64, migrations: &[&str]) -> Result<()> {
    let known = migrations.len() as i64;
    if found > known {
        return Err(Error::TooNew { found, known });
    }
    Ok(())
}

/// The store's `user_version`, read without changing any of its files, or 0
/// if there is no store.
///
/// An engine that didn't close the store left a WAL, which may hold a newer
/// version than the database file. In exclusive mode SQLite reads it without
/// touching the `-shm` file, and with no checkpoint on close it leaves the WAL
/// there. With no WAL, SQLite makes an empty one, and the close removes it.
fn version_on_disk(path: &Path) -> Result<i64> {
    if !path.try_exists()? {
        return Ok(0);
    }
    let keep_wal = has_wal(path)?;
    // The exclusive lock needs a file open for writing.
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let read = || -> rusqlite::Result<i64> {
        let conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(Duration::ZERO)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, keep_wal)?;
        conn.pragma_update_and_check(None, "locking_mode", "EXCLUSIVE", |_| Ok(()))?;
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
    };
    match read() {
        // Another engine has the store open now, such as one just dropped
        // whose last write is still running. `migrate` checks the version,
        // and while the other has the store open, closing ours changes
        // nothing.
        Err(error) if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => Ok(0),
        version => Ok(version?),
    }
}

/// Whether the store has a WAL, as one an engine didn't close does.
fn has_wal(path: &Path) -> Result<bool> {
    Ok(wal_of(path).try_exists()?)
}

/// Whether there is a store, or what is left of one, at `path`.
pub(crate) fn is_there(path: &Path) -> Result<bool> {
    Ok(path.try_exists()? || is_lone_wal(path)?)
}

/// Whether there is a WAL with changes in it, and no database for them to go into. SQLite would
/// take the database for a new one, and delete them.
fn is_lone_wal(path: &Path) -> Result<bool> {
    // The WAL first: an engine making a new store writes to its database before its WAL.
    Ok(size(&wal_of(path))? > 0 && size(path)? == 0)
}

/// The file's size, or 0 if there is none.
fn size(path: &Path) -> Result<u64> {
    match std::fs::metadata(path) {
        Ok(file) => Ok(file.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
    }
}

fn wal_of(path: &Path) -> PathBuf {
    let mut wal = OsString::from(path.as_os_str());
    wal.push("-wal");
    wal.into()
}

/// The name the store keeps a Label's role under. The match is exhaustive,
/// so a new role can't be stored without a name.
fn role_name(role: LabelRole) -> &'static str {
    match role {
        LabelRole::Inbox => "inbox",
        LabelRole::Archive => "archive",
        LabelRole::Sent => "sent",
        LabelRole::Drafts => "drafts",
        LabelRole::Junk => "junk",
        LabelRole::Trash => "trash",
    }
}

fn role_from_name(name: &str) -> Option<LabelRole> {
    match name {
        "inbox" => Some(LabelRole::Inbox),
        "archive" => Some(LabelRole::Archive),
        "sent" => Some(LabelRole::Sent),
        "drafts" => Some(LabelRole::Drafts),
        "junk" => Some(LabelRole::Junk),
        "trash" => Some(LabelRole::Trash),
        _ => None,
    }
}

/// A fixed pool of read-only connections.
struct Readers {
    idle: Mutex<Vec<Connection>>,
    returned: Condvar,
}

impl Readers {
    fn open(path: &Path) -> Result<Readers> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI;
        let idle = (0..READERS)
            .map(|_| {
                let conn = Connection::open_with_flags(path, flags)?;
                conn.busy_timeout(BUSY_TIMEOUT)?;
                Ok(conn)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Readers {
            idle: Mutex::new(idle),
            returned: Condvar::new(),
        })
    }

    /// Closes every connection.
    fn close(&self) {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        idle.clear();
    }

    /// Runs `f` on an idle connection, waiting for one if all are in use.
    fn read<R>(&self, f: impl FnOnce(&Connection) -> Result<R>) -> Result<R> {
        let conn = {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                match idle.pop() {
                    Some(conn) => break conn,
                    None => idle = self.returned.wait(idle).unwrap_or_else(|e| e.into_inner()),
                }
            }
        };
        let checkout = Checkout {
            readers: self,
            conn: Some(conn),
        };
        f(checkout.conn.as_ref().expect("checked out"))
    }
}

/// Gives a connection back to the pool when dropped, even on a panic.
struct Checkout<'a> {
    readers: &'a Readers,
    conn: Option<Connection>,
}

impl Drop for Checkout<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let mut idle = self.readers.idle.lock().unwrap_or_else(|e| e.into_inner());
            idle.push(conn);
            self.readers.returned.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    //! Stores left by engines that know more or fewer migrations, which only
    //! `open_at` can make.

    use std::collections::BTreeMap;

    use posthouse_protocol::{Flag, Label, MailboxSummary, Message, SavedAs, SavedBecause};
    use tempfile::TempDir;

    use super::*;

    const MAILBOX: Uuid = Uuid::from_u128(0xa1);
    const THREAD: Uuid = Uuid::from_u128(0xa2);

    /// One migration more than this engine has, for something the server
    /// doesn't hold.
    fn newer() -> Vec<&'static str> {
        let mut migrations = MIGRATIONS.to_vec();
        migrations.push("CREATE TABLE unsent (what TEXT NOT NULL) STRICT;");
        migrations
    }

    fn message() -> Message {
        Message {
            id: Uuid::from_u128(0xa3),
            thread_id: THREAD,
            version: 1,
            raw: "0".repeat(64),
            size: 100,
            received_at: "2026-12-01T09:00:00Z".into(),
            date: None,
            from: vec![],
            to: vec![],
            cc: vec![],
            reply_to: vec![],
            subject: "Hello".into(),
            message_id: None,
            snippet: "Hi there".into(),
            attachments: vec![],
            labels: vec![],
            flags: vec![],
            was_sent: None,
        }
    }

    /// A newer engine's store, still open, with a Message and one row in the
    /// table only it knows.
    fn newer_store(dir: &TempDir) -> (PathBuf, Store) {
        let path = dir.path().join("store.sqlite");
        let store = Store::open_at(&path, &newer()).unwrap();
        store
            .write(|w| {
                w.put_mailbox(&MailboxSummary {
                    id: MAILBOX,
                    workspace_id: Uuid::from_u128(0xa4),
                    primary_address: None,
                    name: None,
                    addresses: Vec::new(),
                    version: 1,
                })?;
                w.apply_message(MAILBOX, &message())
            })
            .unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute("INSERT INTO unsent VALUES ('a draft')", [])
            .unwrap();
        drop(conn);
        (path, store)
    }

    /// Every file in the folder: its bytes, and when it was last written.
    fn files(dir: &TempDir) -> BTreeMap<OsString, (Vec<u8>, std::time::SystemTime)> {
        std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let written = entry.metadata().unwrap().modified().unwrap();
                let bytes = std::fs::read(entry.path()).unwrap();
                (entry.file_name(), (bytes, written))
            })
            .collect()
    }

    fn names(dir: &TempDir) -> Vec<OsString> {
        files(dir).into_keys().collect()
    }

    /// Opening the store fails and changes no file, and the newer engine
    /// then finds everything there.
    fn is_refused_and_kept(dir: &TempDir) {
        let path = dir.path().join("store.sqlite");
        let before = files(dir);

        let refused = Store::open(&path).map(|_| ());

        let known = MIGRATIONS.len() as i64;
        assert!(
            matches!(refused, Err(Error::TooNew { found, known: k }) if found == known + 1 && k == known),
            "{refused:?}"
        );
        assert!(files(dir) == before, "a file changed: {:?}", names(dir));

        let store = Store::open_at(&path, &newer()).unwrap();
        assert_eq!(store.thread(MAILBOX, THREAD).unwrap(), [message()]);
        let unsent: String = store
            .readers
            .read(|conn| Ok(conn.query_row("SELECT what FROM unsent", [], |row| row.get(0))?))
            .unwrap();
        assert_eq!(unsent, "a draft");
    }

    #[test]
    fn a_newer_engines_store_is_refused_and_left_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let (_, store) = newer_store(&dir);
        drop(store);
        assert_eq!(names(&dir), ["store.sqlite"]);

        is_refused_and_kept(&dir);
    }

    /// As when the app quit with the store open: the version and every row
    /// are only in the WAL.
    #[test]
    fn a_newer_engines_store_with_a_wal_left_over_keeps_that_too() {
        for left in [&["", "-wal", "-shm"][..], &["", "-wal"][..]] {
            let running = tempfile::tempdir().unwrap();
            let (path, store) = newer_store(&running);
            let quit = tempfile::tempdir().unwrap();
            for suffix in left {
                let name = format!("store.sqlite{suffix}");
                std::fs::copy(path.with_file_name(&name), quit.path().join(&name)).unwrap();
            }
            drop(store);
            let copy = quit.path().join("store.sqlite");
            // SQLite keeps the version at byte 60 of the database file.
            let header = std::fs::read(&copy).unwrap();
            assert_eq!(header[60..64], [0; 4], "only the WAL holds the version");

            is_refused_and_kept(&quit);
        }
    }

    #[test]
    fn a_newer_engines_store_that_is_still_open_is_refused_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (path, store) = newer_store(&dir);
        let began = std::time::Instant::now();

        let refused = Store::open(&path).map(|_| ());

        assert!(matches!(refused, Err(Error::TooNew { .. })), "{refused:?}");
        assert!(began.elapsed() < BUSY_TIMEOUT);
        assert_eq!(store.thread(MAILBOX, THREAD).unwrap(), [message()]);
    }

    /// Each version there has been, with rows its schema allowed.
    #[test]
    fn an_older_engines_store_is_migrated_with_what_it_holds() {
        for version in 1..MIGRATIONS.len() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("store.sqlite");
            drop(Store::open_at(&path, &MIGRATIONS[..version]).unwrap());
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "INSERT INTO mailboxes (id, workspace_id, version, synced_version)
                 VALUES (?1, ?1, 9, 7)",
                [MAILBOX],
            )
            .unwrap();
            conn.execute(
                r#"INSERT INTO messages (mailbox_id, id, thread_id, version, raw, size, received_at,
                     "from", "to", cc, reply_to, subject, snippet, attachments, read, starred, answered)
                   VALUES (?1, ?2, ?3, 1, ?4, 100, '2026-12-01T09:00:00Z',
                     '[]', '[]', '[]', '[]', 'Hello', 'Hi there', '[]', 0, 0, 0)"#,
                rusqlite::params![MAILBOX, message().id, THREAD, message().raw],
            )
            .unwrap();
            let has_outbox = version >= 5;
            if has_outbox {
                conn.execute(
                    r#"INSERT INTO outbox (id, mailbox_id, action, queued_at) VALUES (?1, ?1,
                         '{"id":"00000000-0000-0000-0000-0000000000a5","type":"change_flags",
                           "message_ids":[],"add":[],"remove":[]}', 0)"#,
                    [MAILBOX],
                )
                .unwrap();
            }
            drop(conn);

            let store = Store::open(&path).unwrap();

            assert_eq!(store.unsent_actions().unwrap(), u32::from(has_outbox));
            assert_eq!(store.thread(MAILBOX, THREAD).unwrap(), [message()]);
            assert_eq!(store.synced_version(MAILBOX).unwrap(), Some(7));
            assert_eq!(store.synced_history(MAILBOX).unwrap(), None);
            assert_eq!(store.last_me().unwrap(), None);
            assert_eq!(store.mailboxes().unwrap()[0].name, None);
        }
    }

    /// A draft from before there were files opens as it was, and can have some.
    #[test]
    fn a_draft_from_before_files_is_as_it_was_and_takes_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.sqlite");
        drop(Store::open_at(&path, &MIGRATIONS[..14]).unwrap());
        let conn = Connection::open(&path).unwrap();
        let id = Uuid::from_u128(0xd1);
        conn.execute(
            r#"INSERT INTO drafts (id, mailbox_id, message_id, "from", "to", cc, bcc, subject, text,
                 date, message_id_header)
               VALUES (?1, ?2, ?1, 'ann@example.org', '', '', '', 'Hello', 'Hi', 0, 'a@b')"#,
            [id, MAILBOX],
        )
        .unwrap();
        drop(conn);

        let store = Store::open(&path).unwrap();
        let (_, draft) = store.stranded_drafts().unwrap().remove(0);
        assert_eq!((draft.content.text.as_str(), draft.files), ("Hi", vec![]));
        let length = || store.draft_state(MAILBOX, id).unwrap().unwrap().length;
        let before = length();
        assert!(before > 100);

        let holds = FileSource::Bytes(b"holds".to_vec());
        let staged = store.stage_file(MAILBOX, id, "a.txt", "text/plain", holds);
        let staged = staged.unwrap();
        store
            .write(move |w| w.add_file(MAILBOX, id, "a.txt", "text/plain", staged, 1))
            .unwrap();
        assert!(length() > before);
        let files = store.draft_files(MAILBOX, id).unwrap();
        let path = store.file_path(MAILBOX, id, files[0].id).unwrap();
        assert_eq!(std::fs::read(path.unwrap()).unwrap(), b"holds");
    }

    /// Its Threads' rows were worked out before they said whether one is Starred.
    #[test]
    fn a_thread_starred_before_rows_said_so_shows_it_once_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.sqlite");
        let other = Uuid::from_u128(0xa5);
        let label = Uuid::from_u128(0xa6);
        drop(Store::open_at(&path, &MIGRATIONS[..4]).unwrap());
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO mailboxes (id, workspace_id, version) VALUES (?1, ?1, 1)",
            [MAILBOX],
        )
        .unwrap();
        for (thread, starred) in [(THREAD, true), (other, false)] {
            conn.execute(
                r#"INSERT INTO messages (mailbox_id, id, thread_id, version, raw, size, received_at,
                     "from", "to", cc, reply_to, subject, snippet, attachments, read, starred, answered)
                   VALUES (?1, ?2, ?2, 1, '', 1, '', '[]', '[]', '[]', '[]', '', '', '[]', 0, ?3, 0)"#,
                rusqlite::params![MAILBOX, thread, starred],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO threads VALUES (?1, ?2, '', '', '', '[]', 1, 1)",
                [MAILBOX, thread],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO view_threads VALUES (?1, ?2, ?3, '')",
                [MAILBOX, label, thread],
            )
            .unwrap();
        }
        drop(conn);

        let store = Store::open(&path).unwrap();

        let view = View {
            mailbox_id: MAILBOX,
            label_id: label,
        };
        let rows = store.rows(view, 0, 10).unwrap();
        let starred: Vec<_> = rows
            .iter()
            .map(|row| (row.thread_id, row.starred))
            .collect();
        assert_eq!(starred, [(other, false), (THREAD, true)]);
    }

    /// Another Device deleted two Messages, while this one had an engine that counted them towards
    /// every View.
    #[test]
    fn a_store_from_before_trash_was_apart_is_worked_out_again_from_what_it_holds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.sqlite");
        let (inbox, trash) = (Uuid::from_u128(0xb1), Uuid::from_u128(0xb2));
        let whole = Uuid::from_u128(0xb3);
        drop(Store::open_at(&path, &MIGRATIONS[..7]).unwrap());
        let conn = Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO mailboxes (id, workspace_id, version, synced_version) VALUES (?1, ?1, 9, 9)",
            [MAILBOX],
        )
        .unwrap();
        for (label, role) in [(inbox, "inbox"), (trash, "trash")] {
            conn.execute(
                "INSERT INTO labels (mailbox_id, id, version, name, role) VALUES (?1, ?2, 1, ?3, ?3)",
                rusqlite::params![MAILBOX, label, role],
            )
            .unwrap();
        }
        // The first Thread keeps its older Message, and the other is all in Trash.
        let messages = [(1, THREAD, false), (2, THREAD, true), (3, whole, true)];
        for (n, thread, deleted) in messages {
            let id = Uuid::from_u128(0xc0 + n);
            let at = format!("2026-12-0{n}T09:00:00Z");
            conn.execute(
                r#"INSERT INTO messages (mailbox_id, id, thread_id, version, raw, size, received_at,
                     "from", "to", cc, reply_to, subject, snippet, attachments, read, starred, answered)
                   VALUES (?1, ?2, ?3, 1, '', 1, ?4, '[]', '[]', '[]', '[]', ?4, '', '[]', ?5, 0, 0)"#,
                rusqlite::params![MAILBOX, id, thread, at, !deleted],
            )
            .unwrap();
            let labels = if deleted {
                vec![inbox, trash]
            } else {
                vec![inbox]
            };
            for label in labels {
                conn.execute(
                    "INSERT INTO message_labels VALUES (?1, ?2, ?3, 0)",
                    [MAILBOX, id, label],
                )
                .unwrap();
                conn.execute(
                    "INSERT OR REPLACE INTO view_threads VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![MAILBOX, label, thread, at],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT OR REPLACE INTO threads VALUES (?1, ?2, ?3, ?3, '', '[]', 2, 1, 0)",
                rusqlite::params![MAILBOX, thread, at],
            )
            .unwrap();
        }
        drop(conn);

        let store = Store::open(&path).unwrap();

        let rows = |label_id| -> Vec<_> {
            let mailbox_id = MAILBOX;
            let view = View {
                mailbox_id,
                label_id,
            };
            let rows = store.rows(view, 0, 10).unwrap().into_iter();
            rows.map(|row| (row.thread_id, row.subject, row.message_count, row.unread))
                .collect()
        };
        let at = |n| format!("2026-12-0{n}T09:00:00Z");
        assert_eq!(rows(inbox), [(THREAD, at(1), 1, false)]);
        assert_eq!(
            rows(trash),
            [(whole, at(3), 1, true), (THREAD, at(2), 1, true)]
        );
        assert_eq!(store.synced_version(MAILBOX).unwrap(), Some(9));
    }

    /// One Thread has an attachment in Trash alone, one in both, and one has none.
    #[test]
    fn a_store_from_before_rows_said_so_shows_which_threads_have_attachments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.sqlite");
        let store = Store::open(&path).unwrap();
        let (inbox, trash) = (Uuid::from_u128(0xb1), Uuid::from_u128(0xb2));
        let threads = [1, 2, 3].map(Uuid::from_u128);
        store
            .write(move |w| {
                w.put_mailbox(&MailboxSummary {
                    id: MAILBOX,
                    workspace_id: MAILBOX,
                    primary_address: None,
                    name: None,
                    addresses: Vec::new(),
                    version: 1,
                })?;
                for (id, role) in [(inbox, LabelRole::Inbox), (trash, LabelRole::Trash)] {
                    let label = Label {
                        id,
                        version: 1,
                        name: role_name(role).into(),
                        role: Some(role),
                    };
                    w.apply_label(MAILBOX, &label)?;
                }
                let attachment = posthouse_protocol::Attachment {
                    part: "2".into(),
                    filename: None,
                    content_type: "image/png".into(),
                    size: 1,
                };
                for (n, thread, label, has_one) in [
                    (1, threads[0], inbox, false),
                    (2, threads[0], trash, true),
                    (3, threads[1], inbox, true),
                    (4, threads[1], trash, true),
                    (5, threads[2], inbox, false),
                ] {
                    let attachments = if has_one {
                        vec![attachment.clone()]
                    } else {
                        vec![]
                    };
                    let message = Message {
                        id: Uuid::from_u128(0xc0 + n),
                        thread_id: thread,
                        labels: vec![label],
                        attachments,
                        ..message()
                    };
                    w.apply_message(MAILBOX, &message)?;
                }
                Ok(())
            })
            .unwrap();
        drop(store);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "ALTER TABLE threads DROP COLUMN has_attachments;
             ALTER TABLE bodies DROP COLUMN is_whole;
             ALTER TABLE drafts DROP COLUMN was_sent;
             ALTER TABLE drafts DROP COLUMN may_repeat;
             ALTER TABLE messages DROP COLUMN was_sent;
             DROP TABLE reply_files;
             DROP TABLE reply_pictures;
             DROP TABLE replies;
             DROP INDEX messages_by_message_id;
             ALTER TABLE outbox_drafts DROP COLUMN joins;
             ALTER TABLE mailboxes DROP COLUMN addresses;
             ALTER TABLE mailboxes DROP COLUMN name;
             PRAGMA user_version = 15;",
        )
        .unwrap();
        drop(conn);

        let store = Store::open(&path).unwrap();

        let with_one = |label_id| -> Vec<Uuid> {
            let mailbox_id = MAILBOX;
            let view = View {
                mailbox_id,
                label_id,
            };
            let rows = store.rows(view, 0, 10).unwrap().into_iter();
            let mut rows: Vec<_> = rows
                .filter(|row| row.has_attachments)
                .map(|row| row.thread_id)
                .collect();
            rows.sort();
            rows
        };
        assert_eq!(with_one(inbox), [threads[1]]);
        assert_eq!(with_one(trash), [threads[0], threads[1]]);
    }

    /// Opens the store as an engine that knows these migrations does, reading who it belongs to.
    fn open_for_its_owner(path: &Path, migrations: &[&str]) -> Result<Option<LastMe>> {
        Store::open_checked_at(path, migrations, |w| w.last_me()).map(|(_, last)| last)
    }

    /// The store opens and migrates, then who it belongs to can't be read, or the commit fails. The
    /// first migration is bigger than SQLite's cache, which would otherwise write some of it to the
    /// WAL before the commit.
    #[test]
    fn a_store_whose_owner_cant_be_read_is_left_unmigrated() {
        let later = "CREATE TABLE later (what BLOB);
            INSERT INTO later SELECT zeroblob(100000) FROM (VALUES (1), (2), (3), (4), (5), (6)),
              (VALUES (1), (2), (3), (4), (5), (6), (7), (8), (9), (10));";
        let known: Vec<&str> = MIGRATIONS.iter().copied().chain([later]).collect();
        // SQLite checks a deferred reference as it commits.
        let wont_commit = "CREATE TABLE later (id BLOB REFERENCES messages (id)
              DEFERRABLE INITIALLY DEFERRED);
            CREATE UNIQUE INDEX later_messages ON messages (id);
            INSERT INTO later VALUES (x'00');";
        let wont_commit: Vec<&str> = MIGRATIONS.iter().copied().chain([wont_commit]).collect();
        for wal_left in [true, false] {
            let running = tempfile::tempdir().unwrap();
            let path = running.path().join("store.sqlite");
            let store = Store::open(&path).unwrap();
            store
                .write(|w| {
                    w.put_mailbox(&MailboxSummary {
                        id: MAILBOX,
                        workspace_id: Uuid::from_u128(0xa4),
                        primary_address: None,
                        name: None,
                        addresses: Vec::new(),
                        version: 1,
                    })?;
                    w.apply_message(MAILBOX, &message())?;
                    w.tx.execute("INSERT INTO last_me VALUES (1, x'00', x'00')", [])?;
                    Ok(())
                })
                .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let copy = dir.path().join("store.sqlite");
            if wal_left {
                let wal = "store.sqlite-wal";
                std::fs::copy(path.with_file_name(wal), copy.with_file_name(wal)).unwrap();
            } else {
                drop(store);
            }
            std::fs::copy(&path, &copy).unwrap();
            // SQLite works the `-shm` out again from the WAL.
            let contents = || {
                let mut files = files(&dir);
                files.remove(&OsString::from("store.sqlite-shm"));
                files
            };
            let before = contents();

            let failed = open_for_its_owner(&copy, &known);

            assert!(matches!(failed, Err(Error::Sqlite(_))), "{failed:?}");
            assert!(contents() == before, "a file changed: {:?}", names(&dir));
            let failed = Store::open_at(&copy, &wont_commit).map(drop);
            assert!(matches!(failed, Err(Error::Sqlite(_))), "{failed:?}");
            assert!(contents() == before, "a file changed: {:?}", names(&dir));
            let store = Store::open(&copy).unwrap();
            assert_eq!(store.thread(MAILBOX, THREAD).unwrap(), [message()]);
            store
                .write(|w| Ok(w.tx.execute("DELETE FROM last_me", [])?))
                .unwrap();
            drop(store);

            assert_eq!(open_for_its_owner(&copy, &known).unwrap(), None);
            assert_eq!(version_on_disk(&copy).unwrap(), known.len() as i64);
            let store = Store::open_at(&copy, &known).unwrap();
            assert_eq!(store.thread(MAILBOX, THREAD).unwrap(), [message()]);
        }
    }

    /// A store for a User, with one Mailbox.
    fn store_of(user_id: Uuid) -> (TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("store.sqlite")).unwrap();
        store
            .write(move |w| {
                w.set_last_me(LastMe {
                    user_id,
                    history: Uuid::from_u128(0xc1),
                })?;
                w.put_mailbox(&MailboxSummary {
                    id: MAILBOX,
                    workspace_id: Uuid::from_u128(0xa4),
                    primary_address: None,
                    name: None,
                    addresses: Vec::new(),
                    version: 1,
                })
            })
            .unwrap();
        (dir, store)
    }

    /// Saves a new draft. Returns the Action's ID, and the Message it is.
    fn saved_draft(w: &Writes<'_>) -> Result<(Uuid, Uuid)> {
        let draft = Uuid::from_u128(0xd1);
        let content = DraftContent {
            text: "Hello".into(),
            ..DraftContent::default()
        };
        w.write_draft(MAILBOX, draft, &content, 0)?;
        w.save_draft(MAILBOX, draft, 0)?;
        Ok(w.tx.query_row(
            "SELECT o.id, d.message_id FROM outbox_drafts d
             JOIN outbox o ON o.position = d.position",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    fn saved_as(saved_as: Uuid) -> SavedAs {
        let saved_because = SavedBecause::Changed;
        SavedAs {
            saved_as,
            saved_because,
        }
    }

    /// Which Message the star came to be for is forgotten by the time that it is undone. The one it
    /// was put on is another Device's now, and shows a star of that one's own.
    #[test]
    fn an_undo_does_nothing_once_what_it_is_for_is_forgotten() {
        let (_dir, store) = store_of(Uuid::from_u128(0xe1));
        let ids = |n: u128| Uuid::from_u128(0x1000 + n);
        let star = |ids: &[Uuid], set, as_of| {
            let ids = ids.to_vec();
            let starred =
                store.write(move |w| w.set_flag(MAILBOX, &ids, Flag::Starred, set, as_of, 0));
            starred.unwrap()
        };
        let (action, message) = store.write(saved_draft).unwrap();
        let starred = star(&[message], true, None);
        let answer = |ids: std::ops::Range<u128>| {
            store
                .write(move |w| {
                    for n in ids {
                        w.draft_saved_as(action, 1, saved_as(Uuid::from_u128(0x1000 + n)))?;
                    }
                    Ok(())
                })
                .unwrap();
        };
        answer(0..1000);
        let theirs = Message {
            id: message,
            thread_id: message,
            flags: vec![Flag::Starred],
            ..self::message()
        };
        store
            .write(move |w| w.apply_message(MAILBOX, &theirs))
            .unwrap();
        let now = |at: Option<Position>| {
            let now = store.messages_now(MAILBOX, &[message], at.unwrap());
            now.unwrap()
        };
        assert_eq!(now(starred.at), [ids(999)]);
        let later = star(&[ids(999)], false, None);

        answer(1000..1001);

        let waiting = store.unsent_actions().unwrap();
        assert_eq!(now(starred.at), [] as [Uuid; 0]);
        assert_eq!(star(&[message], false, starred.at), FlagDone::default());
        assert_eq!(store.unsent_actions().unwrap(), waiting);
        // What was done since is remembered still.
        let undone = star(&later.message_ids, true, later.at);
        assert_eq!(undone.message_ids, [ids(1000)]);
    }

    /// Which text the oldest change of a draft's Labels was for is forgotten after 1,000 more.
    #[test]
    fn an_undo_does_nothing_once_which_text_it_is_for_is_forgotten() {
        let (_dir, store) = store_of(Uuid::from_u128(0xe1));
        let work = Uuid::from_u128(0x2);
        let (_, message) = store
            .write(move |w| {
                for (id, name, role) in [
                    (Uuid::from_u128(0x1), "Drafts", Some(LabelRole::Drafts)),
                    (work, "Work", None),
                ] {
                    let name = name.into();
                    let label = Label {
                        id,
                        version: 1,
                        name,
                        role,
                    };
                    w.apply_label(MAILBOX, &label)?;
                }
                saved_draft(w)
            })
            .unwrap();
        let change = move |w: &Writes<'_>, add: Vec<Uuid>, remove: Vec<Uuid>, as_of| {
            let change = LabelChange {
                message_ids: vec![message],
                add,
                remove,
            };
            w.change_labels(MAILBOX, &[change], as_of, 0)
        };
        let done = store.write(move |w| {
            let label = |_| {
                // As if the one before had synced, and the Label had come off again since.
                let changes = "DELETE FROM outbox WHERE action ->> 'type' = 'change_labels'";
                w.tx.execute(changes, [])?;
                change(w, vec![work], vec![], None)
            };
            (0..1001).map(label).collect()
        });
        let done: Vec<LabelsDone> = done.unwrap();
        let undo = |at| {
            let undone = store.write(move |w| change(w, vec![], vec![work], at));
            undone.unwrap()
        };

        assert_eq!(undo(done[0].at), LabelsDone::default());
        assert_eq!(undo(done[1].at).changes[0].message_ids, [message]);
    }

    #[test]
    fn another_users_store_remembers_no_draft_kept_as_another() {
        let (user, other) = (Uuid::from_u128(0xe1), Uuid::from_u128(0xe2));
        let (_dir, store) = store_of(user);
        let copy = Uuid::from_u128(0x1000);
        let (action, message) = store.write(saved_draft).unwrap();
        let at = store.outbox_position().unwrap();
        store
            .write(move |w| w.draft_saved_as(action, 1, saved_as(copy)))
            .unwrap();
        // An undo from before does nothing there.
        for (user_id, expected) in [(user, vec![copy]), (other, vec![])] {
            let history = Uuid::from_u128(0xc1);
            store
                .write(move |w| w.set_last_me(LastMe { user_id, history }))
                .unwrap();
            let now = store.messages_now(MAILBOX, &[message], at).unwrap();
            assert_eq!(now, expected);
        }
    }

    /// The server's copy of a draft arrives and its save leaves the outbox in one write. Whoever
    /// asks as that commits finds the one or the other.
    #[test]
    fn a_draft_always_has_a_thread_as_the_server_gets_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("store.sqlite")).unwrap();
        let history = Uuid::from_u128(0xc1);
        store
            .write(move |w| {
                w.put_mailbox(&MailboxSummary {
                    id: MAILBOX,
                    workspace_id: Uuid::from_u128(0xa4),
                    primary_address: None,
                    name: None,
                    addresses: Vec::new(),
                    version: 1,
                })?;
                w.set_synced_version(MAILBOX, 1)?;
                w.set_synced_history(MAILBOX, history)
            })
            .unwrap();
        let content = DraftContent {
            text: "Hello".into(),
            ..DraftContent::default()
        };
        for version in 2..400 {
            let id = Uuid::now_v7();
            let content = content.clone();
            store
                .write(move |w| {
                    w.write_draft(MAILBOX, id, &content, version)?;
                    w.save_draft(MAILBOX, id, version)
                })
                .unwrap();
            let draft = store.draft_state(MAILBOX, id).unwrap().unwrap().message_id;
            let done = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let asking = scope.spawn(|| {
                    while !done.load(Ordering::SeqCst) {
                        assert_eq!(store.thread_of(MAILBOX, draft).unwrap(), Some(draft));
                    }
                });
                let arrived = Message {
                    id: draft,
                    thread_id: draft,
                    version,
                    ..message()
                };
                store
                    .write(move |w| {
                        w.apply_message(MAILBOX, &arrived)?;
                        w.tx.execute("DELETE FROM outbox", [])?;
                        Ok(())
                    })
                    .unwrap();
                done.store(true, Ordering::SeqCst);
                asking.join().unwrap();
            });
        }
    }
}

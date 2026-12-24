//! The local store: a copy of each Mailbox's server state in SQLite, and the
//! queries the message list reads (docs/engine.md, "The store").
//!
//! One writer thread takes every write, each inside one transaction. Reads go
//! through a pool of read-only connections, and with SQLite in WAL mode they
//! never wait on a write.

mod bodies;
mod reads;
mod writes;

use std::ffi::OsString;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Condvar, Mutex};
use std::thread::{JoinHandle, ThreadId};
use std::time::Duration;

use posthouse_protocol::{LabelRole, Person};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior};
use uuid::Uuid;

pub use bodies::BodySource;
pub use writes::Writes;

/// The migrations, in order. A store's `user_version` is how many of them it
/// has run.
const MIGRATIONS: &[&str] = &[
    include_str!("store/migrations/0001_store.sql"),
    include_str!("store/migrations/0002_bodies.sql"),
    include_str!("store/migrations/0003_history.sql"),
    include_str!("store/migrations/0004_last_me.sql"),
];

/// How many read-only connections the pool keeps.
const READERS: usize = 4;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// How many pages the WAL grows to before SQLite checkpoints it: its own default.
const AUTO_CHECKPOINT: i64 = 1000;

/// Why a store call failed. What it says is logged and reported, so it never quotes SQLite, whose
/// messages can hold the store's path, nor a value from the store, which could be mail.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}", describe_sqlite(.0))]
    Sqlite(#[from] rusqlite::Error),
    #[error("an I/O call failed: {:?}", .0.kind())]
    Io(#[from] std::io::Error),
    #[error("the store holds JSON it can't read ({:?})", .0.classify())]
    Json(#[from] serde_json::Error),
    #[error("the Mailbox {0} isn't in the store")]
    UnknownMailbox(Uuid),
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

/// A Thread as a View lists it. Everything but `sorted_at` describes the
/// whole Thread.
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
    /// Everyone in `from`, `to` and `cc` of any Message, oldest Message
    /// first, each address once.
    pub people: Vec<Person>,
    pub message_count: i64,
    /// Whether any Message lacks the Read Flag.
    pub unread: bool,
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
        Store::open_at(path.as_ref(), MIGRATIONS)
    }

    /// `open`, for a caller that can still fail. Until it calls [`Store::accept`], a WAL that was
    /// there, or that a migration made, never goes into the database file, which may be damaged.
    /// The next open that works checks it in.
    pub(crate) fn open_on_trial(path: &Path) -> Result<Store> {
        Store::open_trial_at(path, MIGRATIONS)
    }

    /// `open`, for an engine that knows these migrations.
    fn open_at(path: &Path, migrations: &[&str]) -> Result<Store> {
        let store = Store::open_trial_at(path, migrations)?;
        store.accept()?;
        Ok(store)
    }

    /// `open_on_trial`, for an engine that knows these migrations.
    fn open_trial_at(path: &Path, migrations: &[&str]) -> Result<Store> {
        // Before the store is opened for writing, which alone changes its
        // files: closing it again would check its WAL in and delete it.
        check_version(version_on_disk(path)?, migrations)?;
        let mut conn = open_writer(path, has_wal(path)?)?;
        if migrate(&mut conn, migrations)? {
            // Now there is a WAL, if there wasn't.
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        }

        let readers = Readers::open(path)?;
        let (writer, jobs) = mpsc::channel::<Job>();
        let writer_thread = std::thread::Builder::new()
            .name("posthouse-store-writer".into())
            .spawn(move || {
                for job in jobs {
                    job(&mut conn);
                }
            })?;

        Ok(Store {
            writer: Some(writer),
            writer_id: writer_thread.thread().id(),
            writer_thread: Some(writer_thread),
            readers,
        })
    }

    /// Ends the trial [`Store::open_on_trial`] began: SQLite checkpoints the WAL as it grows, and as
    /// the store closes.
    pub(crate) fn accept(&self) -> Result<()> {
        let (reply, answer) = mpsc::sync_channel(1);
        let job: Job = Box::new(move |conn| {
            let accepted = conn
                .pragma_update(None, "wal_autocheckpoint", AUTO_CHECKPOINT)
                .and_then(|()| {
                    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)
                });
            let _ = reply.send(accepted);
        });
        let writer = self.writer.as_ref().ok_or(Error::WriterStopped)?;
        writer.send(job).map_err(|_| Error::WriterStopped)?;
        answer.recv().map_err(|_| Error::WriterStopped)??;
        Ok(())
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
            let outcome = panic::catch_unwind(AssertUnwindSafe(|| -> Result<(R, Vec<View>)> {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let writes = Writes::new(&tx);
                let value = f(&writes)?;
                writes.refresh_touched_threads()?;
                let views = writes.take_views();
                drop(writes);
                tx.commit()?;
                Ok((value, views))
            }));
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

/// A connection that writes, and never checkpoints the WAL by itself. With `keep_wal`, closing it
/// leaves the WAL alone too.
fn open_writer(path: &Path, keep_wal: bool) -> Result<Connection> {
    let conn = Connection::open(path)?;
    // Before any pragma, so that one waits for another opener too.
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, keep_wal)?;
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(Error::NotWal(mode));
    }
    conn.pragma_update(None, "wal_autocheckpoint", 0)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(conn)
}

/// Runs the migrations the store hasn't run, sets its `user_version`, and says whether there were
/// any. It reads the version and migrates inside one `IMMEDIATE` transaction, so a second opener of
/// a new file waits, then sees the version reached.
fn migrate(conn: &mut Connection, migrations: &[&str]) -> Result<bool> {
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
    if done < known {
        tx.pragma_update(None, "user_version", known)?;
    }
    tx.commit()?;
    Ok(done < known)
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
    let mut wal = OsString::from(path.as_os_str());
    wal.push("-wal");
    Ok(Path::new(&wal).try_exists()?)
}

/// The name the store keeps a Label's role under. The match is exhaustive,
/// so a new role can't be stored without a name.
fn role_name(role: LabelRole) -> &'static str {
    match role {
        LabelRole::Inbox => "inbox",
        LabelRole::Sent => "sent",
        LabelRole::Drafts => "drafts",
        LabelRole::Junk => "junk",
        LabelRole::Trash => "trash",
    }
}

fn role_from_name(name: &str) -> Option<LabelRole> {
    match name {
        "inbox" => Some(LabelRole::Inbox),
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
    use std::path::PathBuf;

    use posthouse_protocol::{MailboxSummary, Message};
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
            drop(conn);

            let store = Store::open(&path).unwrap();

            assert_eq!(store.thread(MAILBOX, THREAD).unwrap(), [message()]);
            assert_eq!(store.synced_version(MAILBOX).unwrap(), Some(7));
            assert_eq!(store.synced_history(MAILBOX).unwrap(), None);
            assert_eq!(store.last_me().unwrap(), None);
        }
    }
}

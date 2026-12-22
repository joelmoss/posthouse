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
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Condvar, Mutex};
use std::thread::{JoinHandle, ThreadId};
use std::time::Duration;

use posthouse_protocol::{LabelRole, Person};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use uuid::Uuid;

pub use bodies::BodySource;
pub use writes::Writes;

/// The migrations, in order. A store's `user_version` is how many of them it
/// has run.
const MIGRATIONS: &[&str] = &[
    include_str!("store/migrations/0001_store.sql"),
    include_str!("store/migrations/0002_bodies.sql"),
    include_str!("store/migrations/0003_history.sql"),
];

/// How many read-only connections the pool keeps.
const READERS: usize = 4;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("SQLite failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("an I/O call failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("the store holds JSON it can't read: {0}")]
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
    /// A store at a version this engine doesn't know appeared again after
    /// the old one was removed.
    #[error("the store is at version {0}, which this engine doesn't know")]
    UnknownVersion(i64),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// One Label of one Mailbox, as an app lists it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct View {
    pub mailbox_id: Uuid,
    pub label_id: Uuid,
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
    /// Opens the store at `path`, making it if it isn't there. A store at a
    /// `user_version` this engine doesn't know is wiped and opens empty, so
    /// the engine runs a first sync. (Until M2, the store holds nothing the
    /// server lacks.)
    pub fn open(path: impl AsRef<Path>) -> Result<Store> {
        let path = path.as_ref();
        let mut conn = open_writer(path)?;
        if migrate(&mut conn)?.is_some() {
            drop(conn);
            wipe(path)?;
            conn = open_writer(path)?;
            if let Some(version) = migrate(&mut conn)? {
                return Err(Error::UnknownVersion(version));
            }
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

fn open_writer(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    // Before any pragma, so that one waits for another opener too.
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(Error::NotWal(mode));
    }
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(conn)
}

/// Runs the migrations the store hasn't run, and sets its `user_version`.
/// It reads the version and migrates inside one `IMMEDIATE` transaction, so
/// a second opener of a new file waits, then sees the version reached.
///
/// Returns the store's version, changing nothing, if it is one this engine
/// doesn't know.
fn migrate(conn: &mut Connection) -> Result<Option<i64>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let done: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let known = MIGRATIONS.len() as i64;
    if done > known {
        return Ok(Some(done));
    }
    for (version, sql) in (1_i64..).zip(MIGRATIONS) {
        if version > done {
            tx.execute_batch(sql)?;
        }
    }
    if done < known {
        tx.pragma_update(None, "user_version", known)?;
    }
    tx.commit()?;
    Ok(None)
}

/// Removes the database and its `-wal` and `-shm` files.
fn wipe(path: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        let mut name = OsString::from(path.as_os_str());
        name.push(suffix);
        match std::fs::remove_file(PathBuf::from(name)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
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

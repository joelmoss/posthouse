//! What the server holds of uploads that aren't finished (docs/adr/0039), in files in a folder of
//! its own on the server's disk, so that an upload cut off part-way goes on from there.
//!
//! A file is a header, then the message's first chunks of 64 KiB, each sealed with a nonce of its
//! own under a key from the Workspace's. So how much is held is worked out from the file's length,
//! and a chunk that was only partly written, by a server killed as it wrote, counts for nothing and
//! is written over. The chunk with the message's last byte is never kept: it is checked and stored
//! as it arrives (`uploads`). So what is held is always less than the whole, and there is always a
//! byte left to send.
//!
//! **Each chunk is added with the file locked, and only where it belongs.** Whoever adds one says
//! how much it takes to be held, and if that has changed nothing is written. So any number of
//! uploads of one message can run at once, in one server or two, with none waiting for another that
//! has stalled: the first to bring a chunk adds it, and the others are told where to go on from.
//!
//! **Losing one costs only time,** so nothing here is flushed to the disk or backed up, and one may
//! be dropped to make room. A file is emptied, locked, before its name goes, so that whoever has it
//! open finds nothing there either.
//!
//! No error or log here says which file it was about.

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use std::collections::HashMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

use super::sealed::{CHUNK, ObjectKey};

/// The format's version, a file's first byte.
const VERSION: u8 = 1;
/// The version, and the whole message's length as 8 big-endian bytes.
const HEADER: usize = 9;
const NONCE: usize = 12;
/// A chunk as it is written: its nonce, then the chunk sealed, which adds 16 bytes.
const RECORD: usize = NONCE + CHUNK as usize + 16;
/// How long one is kept after a byte last came.
const KEPT: Duration = Duration::from_secs(24 * 60 * 60);

/// How much may be held, and for whom.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// How many unfinished uploads one Mailbox may have, of up to 25 MB each.
    pub per_mailbox: usize,
    /// How many there may be in all: 2.5 GB, at the most.
    pub total: usize,
    /// How long one is safe from being dropped to make room, after a byte last came.
    pub in_use: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            per_mailbox: 8,
            total: 100,
            in_use: Duration::from_secs(2 * 60),
        }
    }
}

/// An unfinished upload's file name, which shows whose it is but not its hash, and its key.
pub struct Slot {
    whose: Whose,
    name: String,
    key: ObjectKey,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Whose {
    pub workspace_id: Uuid,
    pub mailbox_id: Uuid,
}

impl Whose {
    /// Reads a file's name, `<Workspace ID>-<Mailbox ID>-<64 hex characters>`.
    fn read(name: &str) -> Option<Self> {
        let (workspace_id, rest) = name.split_at_checked(36)?;
        let (mailbox_id, hidden) = rest.strip_prefix('-')?.split_at_checked(36)?;
        super::parse_hash(hidden.strip_prefix('-')?)?;
        Some(Self {
            workspace_id: workspace_id.parse().ok()?,
            mailbox_id: mailbox_id.parse().ok()?,
        })
    }
}

impl Slot {
    pub(super) fn new(whose: Whose, name: &str, key: ObjectKey) -> Self {
        Self {
            whose,
            name: format!("{}-{}-{name}", whose.workspace_id, whose.mailbox_id),
            key,
        }
    }

    /// One that nobody else can find, under a key that is only here.
    fn alone(whose: Whose) -> Self {
        let (mut name, mut key) = ([0; 32], [0; 32]);
        for random in [&mut name, &mut key] {
            getrandom::fill(random).expect("the operating system's random source");
        }
        Self::new(whose, &super::hex(&name), ObjectKey(key))
    }
}

/// An upload that nobody is to go on with, which goes when this is dropped. If the server is killed
/// first, it goes as any other does.
pub struct Alone {
    partials: Partials,
    pub slot: Arc<Slot>,
}

impl Drop for Alone {
    fn drop(&mut self) {
        let (partials, slot) = (self.partials.clone(), self.slot.clone());
        tokio::task::spawn_blocking(move || partials.remove(&slot));
    }
}

/// What came of adding a chunk.
#[derive(Debug, PartialEq, Eq)]
pub enum Added {
    Added,
    /// Nothing was written: something else is held than what the chunk was to follow.
    Elsewhere,
    /// Nothing was written: there are too many unfinished uploads, all of them in use.
    Full,
}

/// The folder of unfinished uploads. Everything here blocks, though never for long.
#[derive(Clone)]
pub struct Partials {
    folder: Arc<Path>,
    limits: Limits,
    /// Held while a file is made, so that those made at once can't pass the limits together.
    making: Arc<Mutex<()>>,
}

/// One of the folder's files.
struct Entry {
    path: PathBuf,
    whose: Whose,
    /// How long since a byte last came.
    idle: Duration,
}

impl Partials {
    /// Those in this folder, which is made if it isn't there, for its owner alone.
    pub fn open(folder: &Path, limits: Limits) -> io::Result<Self> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
        Ok(Self {
            folder: folder.into(),
            limits,
            making: Arc::default(),
        })
    }

    /// Room for the whole of this message, apart from what is held of it. It counts towards the
    /// limits as any other does.
    pub fn alone(&self, beside: &Slot) -> Alone {
        Alone {
            partials: self.clone(),
            slot: Arc::new(Slot::alone(beside.whose)),
        }
    }

    /// How many of the message's bytes are held.
    pub fn held(&self, slot: &Slot) -> io::Result<u64> {
        let Some(file) = existing(&self.path(slot))? else {
            return Ok(0);
        };
        file.lock_shared()?;
        Ok(contents(&file)?.map_or(0, |(_, held)| held))
    }

    /// As [`Partials::held`], for a message of `total` bytes. One begun with another total is
    /// dropped.
    pub fn held_of(&self, slot: &Slot, total: u64) -> io::Result<u64> {
        let path = self.path(slot);
        let Some(file) = existing(&path)? else {
            return Ok(0);
        };
        file.lock()?;
        match contents(&file)? {
            Some((of, held)) if of == total => Ok(held),
            _ => {
                empty_and_remove(&file, &path)?;
                Ok(0)
            }
        }
    }

    /// Adds the chunk that begins at byte `at` of a message of `total` bytes.
    pub fn add(&self, slot: &Slot, total: u64, at: u64, chunk: &[u8]) -> io::Result<Added> {
        assert!(chunk.len() as u64 == CHUNK && at.is_multiple_of(CHUNK) && at + CHUNK < total);
        let path = self.path(slot);
        let file = if at == 0 {
            let _making = self.making.lock().unwrap_or_else(PoisonError::into_inner);
            if !path.try_exists()? && !self.make_room(slot.whose)? {
                return Ok(Added::Full);
            }
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&path)?
        } else {
            match existing(&path)? {
                Some(file) => file,
                None => return Ok(Added::Elsewhere),
            }
        };
        file.lock()?;
        let held = match contents(&file)? {
            Some((of, held)) if of == total => held,
            _ => 0,
        };
        if held != at {
            return Ok(Added::Elsewhere);
        }
        let index = at / CHUNK;
        let mut bytes = Vec::with_capacity(HEADER + RECORD);
        if at == 0 {
            file.set_len(0)?;
            bytes.push(VERSION);
            bytes.extend(total.to_be_bytes());
        }
        let mut nonce = [0; NONCE];
        getrandom::fill(&mut nonce).expect("the operating system's random source");
        let sealed = cipher(slot)
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: chunk,
                    aad: &bound(total, index),
                },
            )
            .expect("AES-GCM seals a 64 KiB chunk");
        bytes.extend(nonce);
        bytes.extend(sealed);
        let start = if at == 0 { 0 } else { record_start(index) };
        if let Err(error) = file.write_all_at(&bytes, start) {
            // As on a full disk. What was written counts for nothing, but takes up room.
            let _ = file.set_len(start);
            return Err(error);
        }
        Ok(Added::Added)
    }

    /// The whole message of `total` bytes: the `at` that are held, then `rest`. Nothing if
    /// something else is held by now, or if what is held can't be read, and then it is dropped.
    pub fn whole(
        &self,
        slot: &Slot,
        total: u64,
        at: u64,
        rest: Vec<u8>,
    ) -> io::Result<Option<Vec<u8>>> {
        if at == 0 {
            return Ok(Some(rest));
        }
        let Some(file) = existing(&self.path(slot))? else {
            return Ok(None);
        };
        file.lock_shared()?;
        if contents(&file)? != Some((total, at)) {
            return Ok(None);
        }
        let mut raw = Vec::with_capacity(total as usize);
        let cipher = cipher(slot);
        let mut record = vec![0; RECORD];
        for index in 0..at / CHUNK {
            file.read_exact_at(&mut record, record_start(index))?;
            let (nonce, sealed) = record.split_at(NONCE);
            let nonce: [u8; NONCE] = nonce.try_into().expect("a nonce's length");
            let opened = cipher.decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: sealed,
                    aad: &bound(total, index),
                },
            );
            let Ok(chunk) = opened else {
                file.unlock()?;
                tracing::warn!("an unfinished upload didn't decrypt, and is dropped");
                self.remove(slot)?;
                return Ok(None);
            };
            raw.extend(chunk);
        }
        raw.extend(rest);
        Ok(Some(raw))
    }

    /// Drops it, if there is one.
    pub fn remove(&self, slot: &Slot) -> io::Result<()> {
        let path = self.path(slot);
        let Some(file) = existing(&path)? else {
            return Ok(());
        };
        file.lock()?;
        empty_and_remove(&file, &path)
    }

    /// Drops those that no byte has come for in 24 hours, and returns how many. One that can't be
    /// dropped holds up no other.
    pub fn remove_old(&self) -> io::Result<usize> {
        let mut removed = 0;
        let mut failed = None;
        for entry in self.entries()? {
            if entry.idle < KEPT {
                continue;
            }
            match remove_if_idle(&entry.path, KEPT) {
                Ok(true) => removed += 1,
                Ok(false) => {}
                Err(error) => failed = Some(error),
            }
        }
        match failed {
            Some(error) => Err(error),
            None => Ok(removed),
        }
    }

    fn path(&self, slot: &Slot) -> PathBuf {
        self.folder.join(&slot.name)
    }

    /// Makes room for another, and returns whether there is any. A Mailbox with as many as it may
    /// have gives up its own that has waited longest. When the server has as many as it may, the
    /// one of all that has waited longest goes. Either must have waited a while.
    ///
    /// If none has, a Workspace that holds the most gives one up all the same, so that nobody can
    /// keep every place by sending a byte to each now and then. It does so for a Workspace that has
    /// none, or that would have no more than it even then. Otherwise the two would take the place
    /// from each other for ever.
    fn make_room(&self, whose: Whose) -> io::Result<bool> {
        let longest = |entries: &mut dyn Iterator<Item = &Entry>| {
            let longest = entries.max_by_key(|entry| entry.idle);
            longest.map(|entry| (entry.path.clone(), entry.idle))
        };
        loop {
            let entries = self.entries()?;
            let own = |entry: &&Entry| entry.whose.mailbox_id == whose.mailbox_id;
            let mailbox_full = entries.iter().filter(own).count() >= self.limits.per_mailbox;
            if !mailbox_full && entries.len() < self.limits.total {
                return Ok(true);
            }
            let waited = match mailbox_full {
                true => longest(&mut entries.iter().filter(own)),
                false => longest(&mut entries.iter()),
            };
            if let Some((path, _)) = waited.filter(|(_, idle)| *idle >= self.limits.in_use) {
                // If a byte has just come for it, the next look finds another, or none.
                remove_if_idle(&path, self.limits.in_use)?;
                continue;
            }
            if mailbox_full {
                return Ok(false);
            }
            let mut counts = HashMap::new();
            for entry in &entries {
                *counts.entry(entry.whose.workspace_id).or_insert(0) += 1;
            }
            let has = counts.get(&whose.workspace_id).copied().unwrap_or(0);
            let most = counts.values().copied().max().unwrap_or(0);
            if has > 0 && most < has + 2 {
                return Ok(false);
            }
            let theirs = |entry: &&Entry| counts[&entry.whose.workspace_id] == most;
            let Some((path, _)) = longest(&mut entries.iter().filter(theirs)) else {
                return Ok(false);
            };
            remove_if_idle(&path, Duration::ZERO)?;
        }
    }

    /// The folder's files, passing over any that isn't named as an unfinished upload is.
    fn entries(&self) -> io::Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(&self.folder)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(whose) = name.to_str().and_then(Whose::read) else {
                continue;
            };
            let idle = match entry.metadata().and_then(|found| found.modified()) {
                Ok(modified) => idle(modified),
                // It has just gone.
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            entries.push(Entry {
                path: entry.path(),
                whose,
                idle,
            });
        }
        Ok(entries)
    }
}

/// How long ago that was, or no time at all if the clock has gone back.
fn idle(modified: SystemTime) -> Duration {
    modified.elapsed().unwrap_or_default()
}

fn existing(path: &Path) -> io::Result<Option<File>> {
    match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The whole message's length, and how many of its bytes the file holds. The file must be locked.
fn contents(file: &File) -> io::Result<Option<(u64, u64)>> {
    let len = file.metadata()?.len();
    if len < HEADER as u64 {
        return Ok(None);
    }
    let mut header = [0; HEADER];
    file.read_exact_at(&mut header, 0)?;
    let [VERSION, total @ ..] = header else {
        return Ok(None);
    };
    let total = u64::from_be_bytes(total);
    let held = (len - HEADER as u64) / RECORD as u64 * CHUNK;
    Ok((held < total).then_some((total, held)))
}

/// The file must be locked by nobody else.
fn empty_and_remove(file: &File, path: &Path) -> io::Result<()> {
    file.set_len(0)?;
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Removes the file unless a byte came for it more lately than this. Returns whether it did.
fn remove_if_idle(path: &Path, at_least: Duration) -> io::Result<bool> {
    let Some(file) = existing(path)? else {
        return Ok(false);
    };
    file.lock()?;
    if idle(file.metadata()?.modified()?) < at_least {
        return Ok(false);
    }
    empty_and_remove(&file, path)?;
    Ok(true)
}

fn record_start(index: u64) -> u64 {
    HEADER as u64 + index * RECORD as u64
}

/// What a chunk's sealing is bound to: which message length it is of, and its place.
fn bound(total: u64, index: u64) -> [u8; 17] {
    let mut bound = [VERSION; 17];
    bound[1..9].copy_from_slice(&total.to_be_bytes());
    bound[9..].copy_from_slice(&index.to_be_bytes());
    bound
}

fn cipher(slot: &Slot) -> Aes256Gcm {
    slot.key.cipher()
}

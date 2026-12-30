//! Files attached to drafts (docs/engine.md, "Files").
//!
//! What a file holds is kept beside the database, in a file named by its content hash. The database
//! says which drafts and which raw messages it is for, and once none is, it goes. A raw message in
//! the store is only what is round its files, so saving a draft again and again writes none of them
//! again.

use std::collections::HashSet;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use posthouse_mime::{
    Draft, DraftFile, Frame, LINE_BYTES, LINE_LEN, encode_lines, encoded_len, frame_draft,
    largest_file, read_draft_and_files, settled_name,
};
use posthouse_protocol::MAX_RAW_BYTES;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::drafts::Written;
use super::replies::FORGET_REPLIES;
use super::{Error, Result, Store, Writes};

/// The folder beside the store's file that they are kept in.
pub const FILES_DIR: &str = "attachments";

/// What a file is called while it is copied in: an ID, then this.
const PARTIAL: &str = ".part";

/// How much of a file is read at a time: whole lines of it, encoded.
const READ_BYTES: usize = LINE_BYTES * 1024;

/// The longest raw message the server takes.
const MOST: u64 = MAX_RAW_BYTES as u64;

/// What the headers of one more file may take, with a name of any usual length.
const HEADERS_OF_ONE: u64 = 1024;

/// A file attached to a draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachedFile {
    pub id: Uuid,
    pub name: String,
    /// Its MIME type.
    pub content_type: String,
    /// In bytes.
    pub size: u64,
}

/// Why a file wasn't attached. The draft is as it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileRefusal {
    /// The message would be larger than the server takes. A file of `room` bytes would fit.
    TooLarge { room: u64 },
    /// It can't be read: it has gone, is a folder, or belongs to someone else.
    Unreadable,
    /// This Device has no room to keep it.
    DiskFull,
}

/// What a file is copied from.
#[derive(Clone, Debug)]
pub enum FileSource {
    Path(PathBuf),
    Bytes(Vec<u8>),
}

/// A row of `draft_files` that is in its draft.
#[derive(Clone, Debug)]
pub(super) struct Kept {
    pub(super) id: Uuid,
    pub(super) hash: String,
    pub(super) file: DraftFile,
}

impl Kept {
    pub(super) fn attached(&self) -> AttachedFile {
        let DraftFile {
            name,
            content_type,
            size,
        } = self.file.clone();
        AttachedFile {
            id: self.id,
            name,
            content_type,
            size,
        }
    }
}

/// The folder of the store that this connection is to.
pub(super) fn dir_of(conn: &Connection) -> PathBuf {
    let store = conn.path().map(Path::new).and_then(Path::parent);
    store.unwrap_or(Path::new("")).join(FILES_DIR)
}

/// A file copied into the folder, that nothing names yet. It goes if it is dropped.
#[derive(Debug)]
pub(crate) struct Staged {
    path: PathBuf,
    hash: String,
    size: u64,
}

impl Drop for Staged {
    fn drop(&mut self) {
        // Gone already, if it was kept.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Copies what `source` holds into the folder, unless that is more than `room` bytes, and has it on
/// the disk before this returns. Nothing of the store is held meanwhile.
fn stage(dir: &Path, source: FileSource, room: u64) -> Result<Staged> {
    let refuse = |why| Err(Error::FileRefused(why));
    match source {
        FileSource::Bytes(bytes) if bytes.len() as u64 > room => {
            refuse(FileRefusal::TooLarge { room })
        }
        FileSource::Bytes(bytes) => copy_in(dir, &bytes[..], room),
        FileSource::Path(path) => {
            let Ok(file) = File::open(path) else {
                return refuse(FileRefusal::Unreadable);
            };
            match file.metadata() {
                Ok(about) if !about.is_file() => refuse(FileRefusal::Unreadable),
                Err(_) => refuse(FileRefusal::Unreadable),
                Ok(about) if about.len() > room => refuse(FileRefusal::TooLarge { room }),
                Ok(_) => copy_in(dir, file, room),
            }
        }
    }
}

/// A path in the folder for a file about to be written there. It goes if this is dropped.
#[derive(Debug)]
pub(crate) struct Unwritten(PathBuf);

impl AsRef<Path> for Unwritten {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Unwritten {
    /// Takes the file that was written there, once all of it is on the disk.
    pub(crate) fn written(mut self) -> Result<Staged> {
        let mut staged = Staged {
            path: std::mem::take(&mut self.0),
            hash: String::new(),
            size: 0,
        };
        let mut file = File::open(&staged.path)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0; READ_BYTES];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            staged.size += read as u64;
        }
        file.sync_all().map_err(cant_write)?;
        staged.hash = hex(&hasher.finalize());
        Ok(staged)
    }
}

impl Drop for Unwritten {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// Makes the folder if there is none, but not the one it is in. Once that has gone, as signing out
/// has it go, nothing that was still on its way may bring it back.
fn make_dir(dir: &Path) -> Result<()> {
    match std::fs::create_dir(dir) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => Err(cant_write(error)),
        _ => Ok(()),
    }
}

fn copy_in(dir: &Path, mut source: impl Read, room: u64) -> Result<Staged> {
    make_dir(dir)?;
    let path = dir.join(format!("{}{PARTIAL}", Uuid::now_v7()));
    let mut file = File::create_new(&path).map_err(cant_write)?;
    // From here on it goes if this fails.
    let mut staged = Staged {
        path,
        hash: String::new(),
        size: 0,
    };
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; READ_BYTES];
    loop {
        let read = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(Error::FileRefused(FileRefusal::Unreadable)),
        };
        staged.size += read as u64;
        // It can have grown since it was measured.
        if staged.size > room {
            return Err(Error::FileRefused(FileRefusal::TooLarge { room }));
        }
        hasher.update(&buffer[..read]);
        file.write_all(&buffer[..read]).map_err(cant_write)?;
    }
    file.sync_all().map_err(cant_write)?;
    staged.hash = hex(&hasher.finalize());
    Ok(staged)
}

fn cant_write(error: std::io::Error) -> Error {
    match error.kind() {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => {
            Error::FileRefused(FileRefusal::DiskFull)
        }
        _ => Error::Io(error),
    }
}

pub(super) fn hex(hash: &[u8]) -> String {
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Deletes every file in the folder that nothing in the store names. With `everything`, as the
/// store opens, so does one that was being copied in when the app was killed.
///
/// It is for the thread that writes, between two writes. So no file goes that a write is about to
/// name, nor one that a write named which then failed. What can't be deleted now is tried again the
/// next time.
pub(super) fn sweep(conn: &Connection, everything: bool) {
    let Ok(entries) = std::fs::read_dir(dir_of(conn)) else {
        // There has never been one.
        return;
    };
    let named = || -> Result<HashSet<String>> {
        Ok(conn
            .prepare_cached(
                "SELECT hash FROM draft_files UNION SELECT hash FROM draft_raw_files
                 UNION SELECT hash FROM reply_pictures UNION SELECT hash FROM reply_files",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    };
    let Ok(named) = named() else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_copying = name.ends_with(PARTIAL) && !everything;
        if !is_copying
            && !named.contains(&name)
            && let Err(error) = std::fs::remove_file(entry.path())
        {
            tracing::warn!(error = ?error.kind(), "couldn't delete an attached file");
        }
    }
}

/// A raw message of a draft: what is round its files and its quote's pictures, and where those
/// are.
#[derive(Clone, Debug)]
pub(crate) struct Raw {
    frame: Frame,
    files: Vec<RawFile>,
}

#[derive(Clone, Debug)]
struct RawFile {
    path: PathBuf,
    hash: String,
    size: u64,
}

/// A run of a raw message's bytes.
enum Piece<'a> {
    Said(&'a [u8]),
    Held(&'a RawFile),
}

impl Raw {
    /// That of a draft with these pictures in its quote and these files.
    pub(super) fn build(dir: &Path, draft: &Draft, pictures: &[Kept], files: &[Kept]) -> Raw {
        let named: Vec<DraftFile> = files.iter().map(|kept| kept.file.clone()).collect();
        let files = pictures.iter().chain(files).map(|kept| RawFile {
            path: dir.join(&kept.hash),
            hash: kept.hash.clone(),
            size: kept.file.size,
        });
        Raw {
            frame: frame_draft(draft, &named),
            files: files.collect(),
        }
    }

    /// One that is here whole.
    pub(super) fn whole(bytes: Vec<u8>) -> Raw {
        let frame = Frame {
            bytes,
            gaps: Vec::new(),
        };
        Raw {
            frame,
            files: Vec::new(),
        }
    }

    pub(super) fn frame(&self) -> &[u8] {
        &self.frame.bytes
    }

    /// The size of the file that goes in at this byte of what is round them.
    pub(super) fn size_at(&self, gap: u64) -> Option<u64> {
        let at = self.frame.gaps.iter().position(|at| *at as u64 == gap)?;
        Some(self.files[at].size)
    }

    /// The size of each picture and each file, in order.
    fn sizes(&self) -> impl Iterator<Item = u64> {
        self.files.iter().map(|file| file.size)
    }

    pub(crate) fn len(&self) -> u64 {
        self.frame.bytes.len() as u64 + self.sizes().map(encoded_len).sum::<u64>()
    }

    fn pieces(&self) -> impl Iterator<Item = Piece<'_>> {
        let mut from = 0;
        let files = self.frame.gaps.iter().zip(&self.files);
        let files: Vec<_> = files
            .flat_map(|(&gap, file)| {
                let said = &self.frame.bytes[std::mem::replace(&mut from, gap)..gap];
                [Piece::Said(said), Piece::Held(file)]
            })
            .collect();
        files
            .into_iter()
            .chain([Piece::Said(&self.frame.bytes[from..])])
    }

    /// Up to `most` bytes of it, from byte `from` on. It fails if a file has gone, or isn't as long
    /// as it was.
    pub(crate) fn read(&self, from: u64, most: usize) -> std::io::Result<Vec<u8>> {
        let mut read = Vec::with_capacity(most.min((self.len().saturating_sub(from)) as usize));
        // How far into the piece at hand to begin.
        let mut skip = from;
        for piece in self.pieces() {
            let left = most - read.len();
            if left == 0 {
                break;
            }
            let len = match piece {
                Piece::Said(said) => said.len() as u64,
                Piece::Held(file) => encoded_len(file.size),
            };
            if skip >= len {
                skip -= len;
                continue;
            }
            match piece {
                Piece::Said(said) => {
                    let said = &said[skip as usize..];
                    read.extend_from_slice(&said[..said.len().min(left)]);
                }
                Piece::Held(file) => file.read(skip, left, &mut read)?,
            }
            skip = 0;
        }
        Ok(read)
    }

    /// Its content hash.
    pub(super) fn hash(&self) -> std::io::Result<String> {
        let mut hasher = Sha256::new();
        let (mut from, len) = (0, self.len());
        while from < len {
            let read = self.read(from, READ_BYTES / LINE_BYTES * LINE_LEN)?;
            hasher.update(&read);
            from += read.len() as u64;
        }
        Ok(hex(&hasher.finalize()))
    }

    /// The draft that this is, with its files as they were then, or `None` if it holds anything
    /// else.
    fn draft(&self) -> Option<(Draft, Vec<DraftFile>)> {
        let (draft, found) = read_draft_and_files(self.frame())?;
        // One that another build made is here whole.
        (found.len() == self.files.len()).then_some(())?;
        let pictures = draft.quote.as_ref().map_or(0, |quote| quote.pictures.len());
        let files = found.into_iter().zip(self.sizes()).skip(pictures);
        let files = files.map(|(found, size)| DraftFile { size, ..found.file });
        Some((draft, files.collect()))
    }

    /// The same with the `Message-ID` and the `From` of `other`, or `None` if it isn't a draft.
    pub(super) fn with_headers_of(&self, other: &Draft) -> Option<Raw> {
        let (mut draft, files) = self.draft()?;
        other.message_id.clone_into(&mut draft.message_id);
        other.from.clone_into(&mut draft.from);
        Some(Raw {
            frame: frame_draft(&draft, &files),
            files: self.files.clone(),
        })
    }

    /// What it says as a draft, or `None` if it isn't one.
    pub(super) fn as_draft(&self) -> Option<Draft> {
        read_draft_and_files(self.frame()).map(|(draft, _)| draft)
    }
}

impl RawFile {
    /// Adds up to `most` bytes of the file as it is encoded, from byte `from` of that.
    fn read(&self, from: u64, most: usize, onto: &mut Vec<u8>) -> std::io::Result<()> {
        let end = encoded_len(self.size).min(from + most as u64);
        let (first, last) = (from / LINE_LEN as u64, end.div_ceil(LINE_LEN as u64));
        let start = first * LINE_BYTES as u64;
        let mut bytes = vec![0; ((last * LINE_BYTES as u64).min(self.size) - start) as usize];
        let mut file = File::open(&self.path)?;
        if file.metadata()?.len() != self.size {
            return Err(ErrorKind::InvalidData.into());
        }
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut bytes)?;
        let mut encoded = Vec::new();
        encode_lines(&bytes, &mut encoded);
        let skip = from - first * LINE_LEN as u64;
        onto.extend_from_slice(&encoded[skip as usize..(skip + end - from) as usize]);
        Ok(())
    }
}

/// The raw message with this hash, if it was built or opened here and is still wanted.
pub(super) fn raw_of(conn: &Connection, hash: &str) -> Result<Option<Raw>> {
    let bytes: Option<Vec<u8>> = conn
        .prepare_cached("SELECT raw FROM draft_raws WHERE hash = ?1")?
        .query_row([hash], |row| row.get(0))
        .optional()?;
    let Some(bytes) = bytes else { return Ok(None) };
    let dir = dir_of(conn);
    let mut files = conn.prepare_cached(
        "SELECT gap, hash, size FROM draft_raw_files WHERE raw = ?1 ORDER BY gap",
    )?;
    let files = files
        .query_map([hash], |row| {
            let hash: String = row.get(1)?;
            let file = RawFile {
                path: dir.join(&hash),
                hash,
                size: row.get(2)?,
            };
            Ok((row.get(0)?, file))
        })?
        .collect::<rusqlite::Result<Vec<(usize, RawFile)>>>()?;
    let (gaps, files) = files.into_iter().unzip();
    Ok(Some(Raw {
        frame: Frame { bytes, gaps },
        files,
    }))
}

/// The files in the draft, in order.
pub(super) fn files_of(conn: &Connection, draft: Uuid) -> rusqlite::Result<Vec<Kept>> {
    let which = "SELECT id, hash, name, content_type, size FROM draft_files
                 WHERE draft = ?1 AND is_removed = 0 ORDER BY place";
    files_in(conn, which, draft)
}

fn files_in(conn: &Connection, which: &str, of: Uuid) -> rusqlite::Result<Vec<Kept>> {
    conn.prepare_cached(which)?
        .query_map([of], |row| {
            Ok(Kept {
                id: row.get(0)?,
                hash: row.get(1)?,
                file: DraftFile {
                    name: row.get(2)?,
                    content_type: row.get(3)?,
                    size: row.get(4)?,
                },
            })
        })?
        .collect()
}

/// The files that a forward began with, in order.
pub(super) fn begun_files_of(conn: &Connection, reply: Uuid) -> rusqlite::Result<Vec<Kept>> {
    let which = "SELECT id, hash, name, content_type, size FROM reply_files
                 WHERE reply = ?1 ORDER BY place";
    files_in(conn, which, reply)
}

/// The largest file that fits beside a raw message of this length, or `None` if that is too long as
/// it is.
pub(super) fn room_beside(length: u64) -> Option<u64> {
    let left = MOST.checked_sub(length)?;
    Some(largest_file(left.saturating_sub(HEADERS_OF_ONE)))
}

/// A draft's raw message from elsewhere, taken apart, with what its files hold copied in.
pub(crate) struct Opened {
    pub(super) draft: Draft,
    /// The pictures of its quote, then its files.
    held: Vec<(DraftFile, Staged)>,
    pub(super) raw: Raw,
    pub(super) hash: String,
}

impl Store {
    /// The folder beside the store that files are kept in.
    fn files_dir(&self) -> Result<PathBuf> {
        self.readers.read(|conn| Ok(dir_of(conn)))
    }

    /// Copies a file in for [`Writes::add_file`], unless the draft has no room for it. It takes as
    /// long as that takes, and holds up nothing else.
    pub(crate) fn stage_file(
        &self,
        mailbox_id: Uuid,
        draft: Uuid,
        name: &str,
        content_type: &str,
        source: FileSource,
    ) -> Result<Staged> {
        // It may have more by the time this is copied. The write that adds it has the last word.
        let room = self.readers.read(|conn| {
            let written = Written::here(conn, mailbox_id, draft)?;
            let (draft, pictures, mut files) = written.map_or_else(Default::default, |written| {
                (written.draft, written.pictures, written.files)
            });
            files.push(Kept {
                id: Uuid::nil(),
                hash: String::new(),
                file: DraftFile {
                    name: settled_name(name),
                    content_type: content_type.to_owned(),
                    size: 0,
                },
            });
            let length = Raw::build(Path::new(""), &draft, &pictures, &files).len();
            Ok(largest_file(MOST.saturating_sub(length)))
        })?;
        stage(&self.files_dir()?, source, room)
    }

    /// A new file for what a part of the original holds, for [`Writes::begin_answer`].
    pub(crate) fn new_file(&self) -> Result<Unwritten> {
        let dir = self.files_dir()?;
        make_dir(&dir)?;
        Ok(Unwritten(dir.join(format!("{}{PARTIAL}", Uuid::now_v7()))))
    }

    /// Copies in what a part of the original holds, for [`Writes::begin_answer`].
    pub(crate) fn stage(&self, holds: &[u8]) -> Result<Staged> {
        copy_in(&self.files_dir()?, holds, u64::MAX)
    }

    /// Takes a draft's raw message apart, to be opened by [`Writes::open_draft`]. `None` if it
    /// holds more than a draft written here can.
    pub(crate) fn take_apart(&self, raw: Vec<u8>) -> Result<Option<Opened>> {
        let Some((draft, found)) = read_draft_and_files(&raw) else {
            return Ok(None);
        };
        let dir = self.files_dir()?;
        let mut held = Vec::with_capacity(found.len());
        for found in found {
            let holds = found.decode(&raw);
            held.push((found.file, copy_in(&dir, &holds[..], u64::MAX)?));
        }
        let hash = hex(&Sha256::digest(&raw));
        let mut pictures: Vec<Kept> = held
            .iter()
            .map(|(file, staged)| Kept {
                id: Uuid::nil(),
                hash: staged.hash.clone(),
                file: file.clone(),
            })
            .collect();
        let count = draft.quote.as_ref().map_or(0, |quote| quote.pictures.len());
        let files = pictures.split_off(count);
        let built = Raw::build(&dir, &draft, &pictures, &files);
        // Built again it is the same, unless another build of the app made it. That one is kept
        // whole, since only its own bytes have its hash.
        let mut whole = Vec::new();
        encode_onto(&built, &held, &mut whole)?;
        let raw = if whole == raw { built } else { Raw::whole(raw) };
        Ok(Some(Opened {
            draft,
            held,
            raw,
            hash,
        }))
    }

    /// The files attached to a draft that is being written here, in order.
    pub fn draft_files(&self, mailbox_id: Uuid, draft: Uuid) -> Result<Vec<AttachedFile>> {
        self.readers.read(|conn| {
            let written = Written::here(conn, mailbox_id, draft)?;
            let files = written.map_or(Vec::new(), |written| written.files);
            Ok(files.iter().map(Kept::attached).collect())
        })
    }

    /// Where what a file attached to this draft holds is, to be read and never written. It goes
    /// once nothing names it.
    pub fn file_path(&self, mailbox_id: Uuid, draft: Uuid, file: Uuid) -> Result<Option<PathBuf>> {
        self.readers.read(|conn| {
            let hash: Option<String> = conn
                .prepare_cached(
                    "SELECT f.hash FROM draft_files f JOIN drafts d ON d.id = f.draft
                     WHERE f.id = ?1 AND d.id = ?2 AND d.mailbox_id = ?3
                     UNION
                     SELECT f.hash FROM reply_files f JOIN replies r ON r.id = f.reply
                     WHERE f.id = ?1 AND r.id = ?2 AND r.mailbox_id = ?3
                       AND NOT EXISTS (SELECT 1 FROM drafts WHERE id = r.id)",
                )?
                .query_row([file, draft, mailbox_id], |row| row.get(0))
                .optional()?;
            Ok(hash.map(|hash| dir_of(conn).join(hash)))
        })
    }

    /// The raw message with this hash, if it was built or opened here and is still wanted.
    pub(crate) fn raw_source(&self, hash: &str) -> Result<Option<Raw>> {
        self.readers.read(|conn| raw_of(conn, hash))
    }

    /// All of the raw message with this hash, as [`Store::raw_source`].
    pub(crate) fn draft_raw(&self, hash: &str) -> Result<Option<Vec<u8>>> {
        let Some(raw) = self.raw_source(hash)? else {
            return Ok(None);
        };
        if raw.files.is_empty() {
            return Ok(Some(raw.frame.bytes));
        }
        match raw.read(0, usize::MAX) {
            Ok(bytes) => Ok(Some(bytes)),
            // Its files can go as this reads them, once nothing wants it.
            Err(_) if self.raw_source(hash)?.is_none() => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

/// The raw message, read from files that are still only staged.
fn encode_onto(raw: &Raw, files: &[(DraftFile, Staged)], onto: &mut Vec<u8>) -> Result<()> {
    onto.reserve(raw.len() as usize);
    let mut staged = files.iter();
    for piece in raw.pieces() {
        match (piece, staged.as_slice().first()) {
            (Piece::Said(said), _) => onto.extend_from_slice(said),
            (Piece::Held(file), Some((_, from))) => {
                staged.next();
                let file = RawFile {
                    path: from.path.clone(),
                    ..file.clone()
                };
                file.read(0, usize::MAX >> 1, onto)?;
            }
            (Piece::Held(_), None) => {}
        }
    }
    Ok(())
}

impl Writes<'_> {
    /// Attaches a file to the draft the app calls `id`, after those it has, and begins that if
    /// there is none. Fails with [`Error::FileRefused`], and changes nothing, if the message would
    /// be larger than the server takes. `now` is in seconds since 1970.
    pub(crate) fn add_file(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        name: &str,
        content_type: &str,
        staged: Staged,
        now: i64,
    ) -> Result<AttachedFile> {
        self.write_on(mailbox_id, id)?;
        let before = Written::by_id(self.tx, mailbox_id, id)?.ok_or(Error::DraftGone)?;
        let kept = Kept {
            id: Uuid::now_v7(),
            hash: staged.hash.clone(),
            file: DraftFile {
                name: settled_name(name),
                content_type: content_type.to_owned(),
                size: staged.size,
            },
        };
        let mut files = before.files.clone();
        files.push(kept.clone());
        let length = Raw::build(&dir_of(self.tx), &before.draft, &before.pictures, &files).len();
        if length > MOST {
            let others = length - encoded_len(staged.size);
            let room = largest_file(MOST.saturating_sub(others));
            return Err(Error::FileRefused(FileRefusal::TooLarge { room }));
        }
        self.keep_file(id, &kept, staged)?;
        self.has_changed(id, now)?;
        Ok(kept.attached())
    }

    /// Takes a file out of the draft, or puts back one that was taken out, in its place among the
    /// others. Returns whether that changed the draft. Putting it back can make the message too
    /// large, which then fails to be saved until something else goes.
    pub(crate) fn set_file_removed(
        &self,
        mailbox_id: Uuid,
        id: Uuid,
        file: Uuid,
        is_removed: bool,
        now: i64,
    ) -> Result<bool> {
        if is_removed
            && Written::by_id(self.tx, mailbox_id, id)?.is_none()
            && let Some(begun) = Written::begun(self.tx, mailbox_id, id)?
            && begun.files.iter().any(|kept| kept.id == file)
        {
            // The first change to a forward, which makes it a draft.
            self.write_on(mailbox_id, id)?;
        }
        let is_there = self
            .tx
            .prepare_cached(
                "SELECT 1 FROM draft_files f JOIN drafts d ON d.id = f.draft
                 WHERE f.id = ?1 AND d.id = ?2 AND d.mailbox_id = ?3 AND f.is_removed <> ?4",
            )?
            .exists(params![file, id, mailbox_id, is_removed])?;
        if !is_there {
            return Ok(false);
        }
        self.write_on(mailbox_id, id)?;
        self.tx
            .prepare_cached("UPDATE draft_files SET is_removed = ?2 WHERE id = ?1")?
            .execute(params![file, is_removed])?;
        self.has_changed(id, now)?;
        Ok(true)
    }

    /// Forgets the files taken out of the draft, or out of every draft, once that can't be undone.
    /// With them goes what the draft was a reply to or a forward of, if it is no draft: its window
    /// has closed.
    pub(crate) fn forget_removed_files(&self, draft: Option<Uuid>) -> Result<()> {
        self.tx
            .prepare_cached(
                "DELETE FROM draft_files WHERE is_removed = 1 AND (?1 IS NULL OR draft = ?1)",
            )?
            .execute([draft])?;
        self.tx
            .prepare_cached("DELETE FROM reply_files WHERE ?1 IS NULL OR reply = ?1")?
            .execute([draft])?;
        if let Some(draft) = draft {
            self.tx
                .prepare_cached(&format!("{FORGET_REPLIES} AND id = ?1"))?
                .execute([draft])?;
        }
        self.frees_files.set(true);
        Ok(())
    }

    /// Has what was copied in be there for good, for a write that names it by its hash. Returns that
    /// and its size.
    pub(super) fn settle(&self, staged: Staged) -> Result<(String, u64)> {
        let dir = dir_of(self.tx);
        // The same file may be there already, and then this takes its place. If the write fails,
        // the next sweep has it.
        self.frees_files.set(true);
        std::fs::rename(&staged.path, dir.join(&staged.hash))?;
        // Its name must be on the disk before the write that counts on it is.
        File::open(&dir)?.sync_all()?;
        Ok((staged.hash.clone(), staged.size))
    }

    /// Names the file, and has it be there for good.
    fn keep_file(&self, draft: Uuid, kept: &Kept, staged: Staged) -> Result<()> {
        self.settle(staged)?;
        self.tx
            .prepare_cached(
                "INSERT INTO draft_files (id, draft, place, hash, name, content_type, size)
                 VALUES (?1, ?2, (SELECT coalesce(max(place), 0) + 1 FROM draft_files
                                  WHERE draft = ?2), ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                kept.id,
                draft,
                kept.hash,
                kept.file.name,
                kept.file.content_type,
                kept.file.size
            ])?;
        Ok(())
    }

    /// Keeps the files that a forward begins with.
    pub(super) fn keep_reply_files(
        &self,
        reply: Uuid,
        files: Vec<(DraftFile, Staged)>,
    ) -> Result<()> {
        for (place, (file, staged)) in (1_i64..).zip(files) {
            let (hash, size) = self.settle(staged)?;
            self.tx
                .prepare_cached(
                    "INSERT INTO reply_files (id, reply, place, hash, name, content_type, size)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )?
                .execute(params![
                    Uuid::now_v7(),
                    reply,
                    place,
                    hash,
                    file.name,
                    file.content_type,
                    size
                ])?;
        }
        Ok(())
    }

    /// Gives a draft just begun the files that it began with as a forward, by the same names.
    pub(super) fn take_reply_files(&self, id: Uuid) -> Result<()> {
        self.tx
            .prepare_cached(
                "INSERT INTO draft_files (id, draft, place, hash, name, content_type, size)
                 SELECT id, reply, place, hash, name, content_type, size
                 FROM reply_files WHERE reply = ?1",
            )?
            .execute([id])?;
        Ok(())
    }

    /// Gives a draft just begun the files it was opened with, and what it is a reply to.
    pub(super) fn keep_opened(&self, mailbox_id: Uuid, id: Uuid, opened: Opened) -> Result<()> {
        let mut pictures = opened.held;
        let quote = opened.draft.quote.as_ref();
        let files = pictures.split_off(quote.map_or(0, |quote| quote.pictures.len()));
        let pictures = pictures.into_iter().map(|(_, staged)| staged).collect();
        self.keep_reply(mailbox_id, id, &opened.draft, None, pictures)?;
        for (file, staged) in files {
            let kept = Kept {
                id: Uuid::now_v7(),
                hash: staged.hash.clone(),
                file,
            };
            self.keep_file(id, &kept, staged)?;
        }
        self.keep_raw(&opened.hash, &opened.raw)
    }

    /// Gives the draft `to` the files that `from` has too.
    pub(super) fn copy_files(&self, from: Uuid, to: Uuid) -> Result<()> {
        self.tx
            .prepare_cached(
                "INSERT INTO draft_files (id, draft, place, hash, name, content_type, size)
                 SELECT randomblob(16), ?2, place, hash, name, content_type, size
                 FROM draft_files WHERE draft = ?1 AND is_removed = 0",
            )?
            .execute([from, to])?;
        Ok(())
    }

    /// The raw message of all that the draft has.
    pub(super) fn build(&self, written: &Written) -> Raw {
        written.build(&dir_of(self.tx))
    }

    pub(super) fn keep_raw(&self, hash: &str, raw: &Raw) -> Result<()> {
        let is_new = self
            .tx
            .prepare_cached("INSERT OR IGNORE INTO draft_raws (hash, raw) VALUES (?1, ?2)")?
            .execute(params![hash, raw.frame()])?;
        if is_new == 0 {
            return Ok(());
        }
        let mut name = self.tx.prepare_cached(
            "INSERT INTO draft_raw_files (raw, gap, hash, size) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (gap, file) in raw.frame.gaps.iter().zip(&raw.files) {
            name.execute(params![hash, gap, file.hash, file.size])?;
        }
        Ok(())
    }
}

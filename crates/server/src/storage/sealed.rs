//! The format raw messages are stored in (docs/adr/0018): a version byte,
//! then the message sealed with AES-256-GCM in 64 KiB chunks, using the
//! STREAM construction. Each chunk's nonce is its index and whether it is
//! the last, so chunks can't be reordered, dropped or cut off at the end
//! without failing to decrypt, and any run of chunks decrypts on its own.
//!
//! Each object has its own key, derived from its Workspace's key and the
//! message's hash (see [`super::WorkspaceKey`]), so a key only ever seals
//! one message, and fixed nonces are safe. Sealing is pure: the same
//! message always gives the same bytes.

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use std::fmt;
use std::ops::Range;

/// The format's version, the object's first byte. It is bound into every
/// chunk, so bytes in another format never decrypt as this one.
pub const VERSION: u8 = 1;
/// The plaintext in each chunk but the last.
pub const CHUNK: u64 = 64 * 1024;
/// What AES-GCM adds to each chunk.
const TAG: u64 = 16;
/// A whole chunk, sealed.
const SEALED_CHUNK: u64 = CHUNK + TAG;
/// The version byte.
const HEADER: u64 = 1;

/// The key one object is sealed with.
#[derive(Clone)]
pub struct ObjectKey(pub(super) [u8; 32]);

/// Never shows the key.
impl fmt::Debug for ObjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ObjectKey([secret])")
    }
}

impl ObjectKey {
    pub(super) fn cipher(&self) -> Aes256Gcm {
        Aes256Gcm::new_from_slice(&self.0).expect("a 32-byte key")
    }
}

/// An object that didn't decrypt: altered, cut short, or not in this
/// format.
#[derive(Debug, PartialEq, Eq)]
pub struct Broken;

impl fmt::Display for Broken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a stored object didn't decrypt")
    }
}

impl std::error::Error for Broken {}

/// The nonce of the chunk at `index`: 7 zero bytes, the index as 4
/// big-endian bytes, and 1 if it is the last chunk.
fn nonce(index: u64, last: bool) -> [u8; 12] {
    let index = u32::try_from(index).expect("under 2^32 chunks, 256 TiB");
    let mut nonce = [0u8; 12];
    nonce[7..11].copy_from_slice(&index.to_be_bytes());
    nonce[11] = u8::from(last);
    nonce
}

/// How many chunks a message of `len` bytes is sealed in: at least one, so
/// an empty message is a single empty chunk.
fn chunk_count(len: u64) -> u64 {
    len.div_ceil(CHUNK).max(1)
}

/// Seals a whole message.
pub fn seal(key: &ObjectKey, plain: &[u8]) -> Vec<u8> {
    let cipher = key.cipher();
    let len = plain.len() as u64;
    let chunks = chunk_count(len);
    let mut sealed = Vec::with_capacity((HEADER + len + chunks * TAG) as usize);
    sealed.push(VERSION);
    for index in 0..chunks {
        let start = (index * CHUNK) as usize;
        let end = ((index + 1) * CHUNK).min(len) as usize;
        let chunk = cipher
            .encrypt(
                &Nonce::from(nonce(index, index + 1 == chunks)),
                Payload {
                    msg: &plain[start..end],
                    aad: &[VERSION],
                },
            )
            .expect("AES-GCM seals a 64 KiB chunk");
        sealed.extend_from_slice(&chunk);
    }
    sealed
}

/// Where a sealed object's chunks lie, worked out from its length alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    sealed_len: u64,
    chunks: u64,
    /// The message's length.
    pub plain_len: u64,
}

/// The sealed bytes to read for part of a message, and where in them its
/// chunks start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    /// The sealed bytes holding the chunks the part is in.
    pub sealed: Range<u64>,
    /// The index of the first of those chunks.
    first: u64,
    /// The part, within those chunks once opened.
    within: Range<usize>,
}

impl Layout {
    /// The layout of a sealed object `sealed_len` bytes long, or nothing if
    /// no message seals to that length.
    pub fn of(sealed_len: u64) -> Option<Self> {
        let body = sealed_len.checked_sub(HEADER)?;
        let whole = body / SEALED_CHUNK;
        let rest = body % SEALED_CHUNK;
        let (chunks, plain_len) = match rest {
            0 if whole > 0 => (whole, whole * CHUNK),
            // Only a message with no bytes has an empty last chunk.
            TAG if whole == 0 => (1, 0),
            rest if rest > TAG => (whole + 1, whole * CHUNK + rest - TAG),
            _ => return None,
        };
        Some(Self {
            sealed_len,
            chunks,
            plain_len,
        })
    }

    /// The sealed bytes holding `range` of the message, which must be
    /// within it and not empty, except for an empty message, whose one
    /// empty chunk is still opened, so a message cut short to look empty
    /// fails to.
    pub fn span(&self, range: Range<u64>) -> Span {
        if self.plain_len == 0 {
            assert!(range == (0..0), "{range:?} isn't within an empty message");
            return Span {
                sealed: HEADER..self.sealed_len,
                first: 0,
                within: 0..0,
            };
        }
        assert!(
            range.start < range.end && range.end <= self.plain_len,
            "{range:?} isn't within {} bytes",
            self.plain_len
        );
        let first = range.start / CHUNK;
        let last = (range.end - 1) / CHUNK;
        let start = HEADER + first * SEALED_CHUNK;
        let end = (HEADER + (last + 1) * SEALED_CHUNK).min(self.sealed_len);
        let skip = (range.start - first * CHUNK) as usize;
        Span {
            sealed: start..end,
            first,
            within: skip..skip + (range.end - range.start) as usize,
        }
    }

    /// Opens the sealed bytes a [`Span`] names, giving its part of the
    /// message.
    pub fn open(&self, key: &ObjectKey, span: &Span, sealed: &[u8]) -> Result<Vec<u8>, Broken> {
        if sealed.len() as u64 != span.sealed.end - span.sealed.start {
            return Err(Broken);
        }
        let cipher = key.cipher();
        let mut plain = Vec::with_capacity(sealed.len());
        for (offset, chunk) in sealed.chunks(SEALED_CHUNK as usize).enumerate() {
            let index = span.first + offset as u64;
            let opened = cipher
                .decrypt(
                    &Nonce::from(nonce(index, index + 1 == self.chunks)),
                    Payload {
                        msg: chunk,
                        aad: &[VERSION],
                    },
                )
                .map_err(|_| Broken)?;
            plain.extend_from_slice(&opened);
        }
        if span.within.end > plain.len() {
            return Err(Broken);
        }
        plain.truncate(span.within.end);
        plain.drain(..span.within.start);
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> ObjectKey {
        ObjectKey([7; 32])
    }

    fn message(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    /// Opens `range` of a sealed message, as a download does.
    fn read(sealed: &[u8], range: Range<u64>) -> Result<Vec<u8>, Broken> {
        let layout = Layout::of(sealed.len() as u64).ok_or(Broken)?;
        let span = layout.span(range);
        let bytes = &sealed[span.sealed.start as usize..span.sealed.end as usize];
        layout.open(&key(), &span, bytes)
    }

    #[test]
    fn every_size_round_trips_whole_and_in_parts() {
        let chunk = CHUNK as usize;
        for len in [
            1,
            100,
            chunk - 1,
            chunk,
            chunk + 1,
            3 * chunk,
            3 * chunk + 7,
        ] {
            let plain = message(len);
            let sealed = seal(&key(), &plain);
            let layout = Layout::of(sealed.len() as u64).unwrap();
            assert_eq!(layout.plain_len, len as u64, "length of {len}");
            assert_eq!(read(&sealed, 0..len as u64).unwrap(), plain, "{len} whole");
            for range in [0..1, len - 1..len, len / 3..len / 2 + 1] {
                let expected = &plain[range.clone()];
                let range = range.start as u64..range.end as u64;
                assert_eq!(
                    read(&sealed, range.clone()).unwrap(),
                    expected,
                    "{range:?} of {len}"
                );
            }
        }
    }

    #[test]
    fn an_empty_message_is_one_empty_chunk() {
        let sealed = seal(&key(), b"");
        assert_eq!(sealed.len() as u64, HEADER + TAG);
        assert_eq!(Layout::of(sealed.len() as u64).unwrap().plain_len, 0);
        assert_eq!(read(&sealed, 0..0), Ok(Vec::new()));
    }

    #[test]
    fn a_message_cut_short_to_look_empty_doesnt_open() {
        let sealed = seal(&key(), &message(100));
        let cut = &sealed[..(HEADER + TAG) as usize];
        assert_eq!(read(cut, 0..0), Err(Broken));
    }

    #[test]
    fn a_range_reads_only_its_chunks() {
        let sealed = seal(&key(), &message(10 * CHUNK as usize));
        let layout = Layout::of(sealed.len() as u64).unwrap();
        let span = layout.span(5 * CHUNK + 10..5 * CHUNK + 20);
        assert_eq!(span.sealed.end - span.sealed.start, SEALED_CHUNK);
        let span = layout.span(5 * CHUNK - 1..5 * CHUNK + 1);
        assert_eq!(span.sealed.end - span.sealed.start, 2 * SEALED_CHUNK);
    }

    #[test]
    fn lengths_no_message_seals_to_have_no_layout() {
        assert_eq!(Layout::of(0), None);
        assert_eq!(Layout::of(HEADER + TAG - 1), None);
        // A full chunk followed by an empty one.
        assert_eq!(Layout::of(HEADER + SEALED_CHUNK + TAG), None);
    }

    #[test]
    fn an_altered_moved_or_shortened_object_doesnt_open() {
        let plain = message(3 * CHUNK as usize);
        let sealed = seal(&key(), &plain);
        let mut altered = sealed.clone();
        altered[100] ^= 1;
        assert_eq!(read(&altered, 0..10), Err(Broken));

        // Two chunks swapped.
        let mut swapped = sealed.clone();
        let (one, two) = (HEADER as usize, (HEADER + SEALED_CHUNK) as usize);
        let first: Vec<u8> = swapped[one..two].to_vec();
        swapped.copy_within(two..two + SEALED_CHUNK as usize, one);
        swapped[two..two + SEALED_CHUNK as usize].copy_from_slice(&first);
        assert_eq!(read(&swapped, 0..10), Err(Broken));

        // The last chunk dropped: the new last chunk wasn't sealed as last.
        let cut = &sealed[..(HEADER + 2 * SEALED_CHUNK) as usize];
        assert_eq!(read(cut, 2 * CHUNK - 10..2 * CHUNK), Err(Broken));

        let wrong_key = ObjectKey([8; 32]);
        let layout = Layout::of(sealed.len() as u64).unwrap();
        let span = layout.span(0..10);
        let bytes = &sealed[span.sealed.start as usize..span.sealed.end as usize];
        assert_eq!(layout.open(&wrong_key, &span, bytes), Err(Broken));
    }
}

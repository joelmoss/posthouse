//! Finds a part of a raw message, and decodes it, without the whole message in memory.
//!
//! A [`Skim`] takes the message a piece at a time, and keeps all of it but the middle of each long
//! part. What is left has the same parts as the message, so the parser says where each lies. A
//! [`SpanDecoder`] then decodes one a piece at a time.

use std::collections::{BTreeSet, HashMap};
use std::ops::Bound;

use mail_parser::{Encoding, MessageParser};

use super::{AttachmentSpan, TransferEncoding, leaf_parts, span_of};

/// How much is kept of the start of each part, in bytes. The headers of a message inside it are
/// there, so that is still read as one.
const KEPT: usize = 64 * 1024;
/// How much is kept of the end of each. It has the line ending that isn't the part's own.
const TAIL: usize = 256;
/// What stands where some was cut. No line goes on across it, and none begins with it that parts
/// two parts.
const GAP: &[u8] = b"\n ";
/// How much is decoded at a time, at least.
const DECODED: usize = 64 * 1024;

/// A raw message on its way through.
///
/// It must see every line that the parser may take for one that parts two parts, or the ends of
/// headers. It doesn't know which the parser does take, so it keeps all of both, and what is near.
pub struct Skim {
    /// How much is kept of the start of each part, and of its end.
    most_kept: usize,
    most_tail: usize,
    kept: Vec<u8>,
    cuts: Vec<Cut>,
    /// What each multipart says parts its parts, but for any that begins with another.
    boundaries: BTreeSet<Vec<u8>>,
    /// All that any says.
    every: BTreeSet<Vec<u8>>,
    /// The longest of them.
    longest: usize,
    /// It has a digest, whose parts are messages if they don't say what they are.
    has_digest: bool,
    /// The headers at hand are of a message inside this one, as far as they have been read.
    is_message: bool,
    at: At,
    /// How much of the body at hand has been cut.
    cut: u64,
    /// What came last of it, once some may be cut.
    tail: Option<Vec<u8>>,
    /// What has come and can't be read without what comes next.
    ahead: Vec<u8>,
}

/// What comes next.
#[derive(Clone, Copy, Debug)]
enum At {
    /// A line of headers, which began here in `kept`. `has_name` once the field at hand does, and
    /// then a line that goes on with it can't end them.
    Head {
        start: usize,
        is_first: bool,
        has_name: bool,
    },
    /// The rest of a line that parts two parts.
    Delimiter,
    /// A body, which began here in `kept`.
    Body { start: usize },
}

/// So many bytes of the message were where [`GAP`] is, which begins at this byte of what was kept.
#[derive(Clone, Copy, Debug)]
struct Cut {
    at: usize,
    len: u64,
}

/// A raw message but for the middle of each long part.
#[derive(Clone, Debug)]
pub struct Skimmed {
    kept: Vec<u8>,
    cuts: Vec<Cut>,
}

impl Default for Skim {
    fn default() -> Skim {
        Skim::keeping(KEPT, TAIL)
    }
}

impl Skim {
    fn keeping(most_kept: usize, most_tail: usize) -> Skim {
        Skim {
            most_kept,
            most_tail,
            kept: Vec::new(),
            cuts: Vec::new(),
            boundaries: BTreeSet::new(),
            every: BTreeSet::new(),
            longest: 0,
            has_digest: false,
            is_message: false,
            at: At::head(0),
            cut: 0,
            tail: None,
            ahead: Vec::new(),
        }
    }

    /// Takes the next piece of the message.
    pub fn push(&mut self, piece: &[u8]) {
        self.ahead.extend_from_slice(piece);
        self.read(false);
    }

    pub fn finish(mut self) -> Skimmed {
        self.read(true);
        self.end_body();
        Skimmed {
            kept: self.kept,
            cuts: self.cuts,
        }
    }

    /// Reads as much as it can of what has come, which is the last if `is_all`.
    fn read(&mut self, is_all: bool) {
        let ahead = std::mem::take(&mut self.ahead);
        let mut from = 0;
        while from < ahead.len() {
            let rest = &ahead[from..];
            let read = match self.at {
                At::Head {
                    start,
                    is_first,
                    has_name,
                } => self.read_head(rest, is_all, start, is_first, has_name),
                At::Delimiter => {
                    let end = rest.iter().position(|&byte| byte == b'\n');
                    let read = end.map_or(rest.len(), |end| end + 1);
                    self.kept.extend_from_slice(&rest[..read]);
                    if end.is_some() {
                        self.at = At::head(self.kept.len());
                    }
                    read
                }
                At::Body { start } => self.read_body(rest, is_all, start),
            };
            if read == 0 {
                break;
            }
            from += read;
        }
        self.ahead = ahead;
        self.ahead.drain(..from);
    }

    /// Reads one line of headers, if all of it is there, and returns how long that is.
    fn read_head(
        &mut self,
        rest: &[u8],
        is_all: bool,
        start: usize,
        is_first: bool,
        has_name: bool,
    ) -> usize {
        let end = rest.iter().position(|&byte| byte == b'\n');
        let Some(read) = end.map(|end| end + 1).or(is_all.then_some(rest.len())) else {
            return 0;
        };
        if rest.starts_with(b"--") {
            if rest.len() < self.longest + 4 && !is_all {
                return 0;
            }
            if let Some(len) = self.whole_boundary_of(&rest[2..]) {
                // The parser may take it for a line of these headers, as after its multipart has
                // ended.
                self.read_type(start);
                self.kept.extend_from_slice(&rest[..2 + len]);
                self.at = At::Delimiter;
                return 2 + len;
            }
        }
        let line = &rest[..read];
        self.kept.extend_from_slice(line);
        let goes_on = !is_first && matches!(line[0], b' ' | b'\t');
        if goes_on && has_name {
            return read;
        }
        let is_space = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\r' | b'\x0c');
        let said = line.iter().position(|byte| !is_space(byte));
        let said = said.map_or(&[][..], |at| &line[at..]);
        if said == b"\n" {
            self.end_head(start);
        } else {
            let named = said.iter().skip_while(|&&byte| byte == b':');
            self.at = At::Head {
                start,
                is_first: false,
                has_name: named.into_iter().any(|&byte| byte == b':'),
            };
        }
        read
    }

    fn end_head(&mut self, start: usize) {
        self.read_type(start);
        let end = self.kept.len();
        // A message inside this has headers of its own.
        self.at = if std::mem::take(&mut self.is_message) {
            At::head(end)
        } else {
            At::Body { start: end }
        };
    }

    /// Notes what the headers from here on say of the part they are of.
    fn read_type(&mut self, start: usize) {
        // With a body after them, or there is nothing to read them of.
        let head = [&self.kept[start..], b"\n\nx"].concat();
        let Some(message) = MessageParser::new().parse_headers(&head) else {
            return;
        };
        let part = message.root().root_part();
        let kind = part.content_type();
        let is_message = kind.map_or(self.has_digest, |kind| {
            kind.ctype().eq_ignore_ascii_case("message")
        });
        self.is_message |= is_message && matches!(part.encoding(), Encoding::None);
        let subtype = kind.and_then(|kind| kind.subtype());
        self.has_digest |= subtype.is_some_and(|kind| kind.eq_ignore_ascii_case("digest"));
        let boundary = kind.and_then(|kind| kind.attribute("boundary"));
        if let Some(boundary) = boundary.filter(|boundary| !boundary.is_empty()) {
            self.add_boundary(boundary.as_bytes());
        }
    }

    fn add_boundary(&mut self, boundary: &[u8]) {
        self.longest = self.longest.max(boundary.len());
        self.every.insert(boundary.to_vec());
        if self.boundary_of(boundary).is_some() {
            return;
        }
        let from = (Bound::Included(boundary), Bound::Unbounded);
        let longer = self.boundaries.range::<[u8], _>(from);
        let longer = longer.take_while(|other| other.starts_with(boundary));
        for other in longer.cloned().collect::<Vec<_>>() {
            self.boundaries.remove(&other);
        }
        self.boundaries.insert(boundary.to_vec());
    }

    /// How long the boundary is that this begins with, if it does with one. As none begins with
    /// another, only the last that sorts before it can be. A message can have hundreds of thousands.
    fn boundary_of(&self, named: &[u8]) -> Option<usize> {
        let up_to = (Bound::Unbounded, Bound::Included(named));
        let last = self.boundaries.range::<[u8], _>(up_to).next_back()?;
        named.starts_with(last).then_some(last.len())
    }

    /// The same for a line of headers, of which nothing else is one: after the boundary the line
    /// must end, or a space or the two dashes come that say it is the last.
    fn whole_boundary_of(&self, named: &[u8]) -> Option<usize> {
        let mut up_to = named;
        loop {
            let range = (Bound::Unbounded, Bound::Included(up_to));
            let last = self.every.range::<[u8], _>(range).next_back()?;
            let same = named.iter().zip(last).take_while(|(a, b)| a == b).count();
            if same < last.len() {
                up_to = &named[..same];
                continue;
            }
            let after = &named[same..];
            if after.starts_with(b"--")
                || matches!(after.first(), None | Some(b'\n' | b'\r' | b' ' | b'\t'))
            {
                return Some(same);
            }
            up_to = &named[..same - 1];
        }
    }

    /// Reads up to the next boundary, and returns how much that is. The parser takes one within a
    /// line too, if no line begins with it.
    fn read_body(&mut self, rest: &[u8], is_all: bool, start: usize) -> usize {
        let mut at = 0;
        while let Some(dash) = rest[at..].iter().position(|&byte| byte == b'-') {
            at += dash;
            let after = &rest[at..];
            // What is left may be the start of one.
            if after.len() < self.longest + 2 && !is_all {
                self.take_body(&rest[..at], start);
                return at;
            }
            if let Some(named) = after.strip_prefix(b"--")
                && let Some(len) = self.boundary_of(named)
            {
                self.take_body(&rest[..at], start);
                self.end_body();
                self.is_message = false;
                self.kept.extend_from_slice(&after[..2 + len]);
                self.at = At::Delimiter;
                return at + 2 + len;
            }
            at += 1;
        }
        self.take_body(rest, start);
        rest.len()
    }

    /// Keeps the start of a body, and its end.
    fn take_body(&mut self, mut bytes: &[u8], start: usize) {
        if self.tail.is_none() {
            let room = (self.most_kept + start).saturating_sub(self.kept.len());
            let (first, rest) = bytes.split_at(room.min(bytes.len()));
            self.kept.extend_from_slice(first);
            bytes = rest;
        }
        if bytes.is_empty() {
            return;
        }
        let tail = self.tail.get_or_insert_default();
        // Most of a long piece is never copied.
        if let Some(over) = bytes.len().checked_sub(self.most_tail) {
            self.cut += (tail.len() + over) as u64;
            tail.clear();
            bytes = &bytes[over..];
        }
        tail.extend_from_slice(bytes);
        if tail.len() > 2 * self.most_tail {
            self.cut += tail.drain(..tail.len() - self.most_tail).len() as u64;
        }
    }

    fn end_body(&mut self) {
        let Some(tail) = self.tail.take() else { return };
        let len = std::mem::take(&mut self.cut);
        if len > 0 {
            let at = self.kept.len();
            self.cuts.push(Cut { at, len });
            self.kept.extend_from_slice(GAP);
        }
        self.kept.extend_from_slice(&tail);
    }
}

impl At {
    fn head(start: usize) -> At {
        At::Head {
            start,
            is_first: true,
            has_name: false,
        }
    }
}

impl Skimmed {
    /// How much was kept, in bytes.
    pub fn kept_len(&self) -> usize {
        self.kept.len()
    }

    /// Where each part lies in the message, by its number, but for those of a message forwarded
    /// inside it. What was kept is parsed once.
    pub fn spans(&self) -> HashMap<String, AttachmentSpan> {
        let Some(message) = MessageParser::new().parse(&self.kept) else {
            return HashMap::new();
        };
        let mut more = 0;
        let cuts = self.cuts.iter().map(|one| {
            more += one.len as i64 - GAP.len() as i64;
            (one.at as u64, more)
        });
        let cuts: Vec<(u64, i64)> = cuts.collect();
        let in_message = |at: u64| {
            let before = cuts.partition_point(|(cut_at, _)| *cut_at < at);
            let more = before.checked_sub(1).map_or(0, |last| cuts[last].1);
            at.saturating_add_signed(more)
        };
        let leaves = leaf_parts(&message.root()).into_iter();
        let spans = leaves.map(|(number, part)| {
            let mut span = span_of(number.clone(), &part);
            span.start = in_message(span.start);
            span.end = in_message(span.end);
            (number, span)
        });
        spans.collect()
    }
}

/// Decodes a part a piece at a time, as [`super::decode_span`] does all at once.
pub struct SpanDecoder {
    encoding: TransferEncoding,
    /// What can't be decoded without what comes next.
    left: Vec<u8>,
}

impl SpanDecoder {
    pub fn new(encoding: TransferEncoding) -> SpanDecoder {
        SpanDecoder {
            encoding,
            left: Vec::new(),
        }
    }

    /// Takes the next piece, and returns what more of the part that gives.
    pub fn push(&mut self, piece: &[u8]) -> Vec<u8> {
        self.left.extend_from_slice(piece);
        let end = match self.encoding {
            TransferEncoding::None => self.left.len(),
            _ if self.left.len() < DECODED => 0,
            TransferEncoding::Base64 => whole_groups(&self.left),
            TransferEncoding::QuotedPrintable => {
                let line = self.left.iter().rposition(|&byte| byte == b'\n');
                line.map_or(0, |line| line + 1)
            }
        };
        let rest = self.left.split_off(end);
        self.decode(rest)
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.decode(Vec::new())
    }

    fn decode(&mut self, rest: Vec<u8>) -> Vec<u8> {
        let encoded = std::mem::replace(&mut self.left, rest);
        let encoding = match self.encoding {
            TransferEncoding::None => return encoded,
            TransferEncoding::Base64 => Encoding::Base64,
            TransferEncoding::QuotedPrintable => Encoding::QuotedPrintable,
        };
        encoding.decode(&encoded).into_owned()
    }
}

/// How much of this base64 stands for whole bytes, with nothing of the next group.
fn whole_groups(encoded: &[u8]) -> usize {
    let (mut symbols, mut end) = (0, 0);
    for (at, byte) in encoded.iter().enumerate() {
        match byte {
            b'=' => symbols = 0,
            b'+' | b'/' => symbols += 1,
            byte if byte.is_ascii_alphanumeric() => symbols += 1,
            _ => continue,
        }
        if symbols % 4 == 0 {
            end = at + 1;
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lines that are read as headers, as the end of them, or as what parts two parts, by one way
    /// of reading a message and not by another.
    fn hostile(random: &mut fastrand::Rng) -> Vec<u8> {
        let long = "y".repeat(5000);
        let boundaries = ["b", "bb", "-", "b-", "a b", "b--", &long];
        let mut raw = Vec::new();
        for _ in 0..random.usize(1..40) {
            let boundary = boundaries[random.usize(..boundaries.len())];
            let line = match random.u8(..24) {
                0..=3 => format!("Content-Type: multipart/mixed; boundary=\"{boundary}\""),
                4 => "Content-Type: multipart/related;".into(),
                5 => format!("\tboundary=\"{boundary}\""),
                6..=8 => format!("--{boundary}"),
                9 => format!("--{boundary}--"),
                10 => format!("--{boundary}{}", " ".repeat(random.usize(..9000))),
                11 => format!("x--{boundary}"),
                12 => format!("--{boundary}x"),
                13 => ["\r", "\x0c", " ", "\t", " \r"][random.usize(..5)].into(),
                14 => "Content-Type: message/rfc822".into(),
                15 => "Content-Type: application/pdf; name=a".into(),
                16 => "Content-Type: multipart/digest; boundary=b".into(),
                17 => "Content-Transfer-Encoding: base64".into(),
                18 => ["no colon", ":", "::", " folded: x", "X:", "-- "][random.usize(..6)].into(),
                19 => "QUJD".repeat(random.usize(..100)),
                20 => "-".repeat(random.usize(..100)),
                _ => String::new(),
            };
            raw.extend_from_slice(line.as_bytes());
            raw.extend_from_slice(["\r\n", "\r\n", "\r\n", "\n", ""][random.usize(..5)].as_bytes());
        }
        raw
    }

    #[test]
    fn every_part_lies_where_the_whole_message_says() {
        let seeds = std::env::var("POSTHOUSE_SKIM_SEEDS").unwrap_or("0..500".into());
        let (from, to) = seeds.split_once("..").unwrap();
        let (mut cut, mut parts) = (0, 0);
        for seed in from.parse().unwrap()..to.parse().unwrap() {
            let mut random = fastrand::Rng::with_seed(seed);
            let raw = hostile(&mut random);
            // Far less than is really kept, though not so little that the headers go of a message
            // that only being in a digest makes one.
            let kept = [100, 200, 1000][random.usize(..3)];
            let mut skim = Skim::keeping(kept, [2, 3, 20][random.usize(..3)]);
            let mut rest = &raw[..];
            let most = [1, 7, 4096, usize::MAX][random.usize(..4)];
            while !rest.is_empty() {
                let (piece, after) = rest.split_at(random.usize(1..=most).min(rest.len()));
                skim.push(piece);
                rest = after;
            }
            let skimmed = skim.finish();
            cut += usize::from(!skimmed.cuts.is_empty());
            let message = MessageParser::new().parse(&raw);
            let leaves = message.as_ref().map(|message| leaf_parts(&message.root()));
            let spans = skimmed.spans();
            for (number, part) in leaves.into_iter().flatten() {
                parts += 1;
                let expected = span_of(number.clone(), &part);
                let mut found = spans.get(&number).cloned();
                if expected.encoding != TransferEncoding::None {
                    // What an encoded message is depends on what it holds, which is cut to nothing.
                    found = found.map(|found| AttachmentSpan {
                        content_type: expected.content_type.clone(),
                        ..found
                    });
                }
                assert!(
                    found.as_ref() == Some(&expected),
                    "seed {seed}, keeping {kept}: {found:?} isn't {expected:?} in {:?}",
                    String::from_utf8_lossy(&raw).replace(&"y".repeat(5000), "LONG")
                );
            }
        }
        println!("{cut} were cut, with {parts} parts");
        assert!(from != "0" || cut > 50 && parts > 300, "{cut} {parts}");
    }
}

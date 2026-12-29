//! Finds a part of a raw message, and decodes it, without the whole message in memory.
//!
//! A [`Skim`] takes the message a piece at a time, and keeps all of it but the middle of each long
//! part. What is left has the same parts as the message, so the parser says where each lies. A
//! [`SpanDecoder`] then decodes one a piece at a time.

use mail_parser::{Encoding, MessageParser};

use super::{AttachmentSpan, TransferEncoding, find_part, span_of};

/// How much is kept of the start of each part, in bytes. The headers of a message inside it are
/// there, so that is still read as one.
const KEPT: usize = 64 * 1024;
/// How much is kept of the end of each. It has the line ending that isn't the part's own.
const TAIL: usize = 256;
/// How much of a line is looked at to see whether it parts one part from the next.
const LINE: usize = 4096;
/// How much is decoded at a time, at least.
const DECODED: usize = 64 * 1024;

/// A raw message on its way through.
#[derive(Default)]
pub struct Skim {
    kept: Vec<u8>,
    cuts: Vec<Cut>,
    /// What each multipart says parts its parts.
    boundaries: Vec<Vec<u8>>,
    /// Where in `kept` the body of the part at hand begins, or `None` within its headers.
    body: Option<usize>,
    /// Where in `kept` its headers do.
    head: usize,
    /// How much of the part at hand has been cut.
    cut: u64,
    /// What came last of it, once some may be cut.
    tail: Option<Vec<u8>>,
    /// The start of a line whose end hasn't come.
    line: Vec<u8>,
    /// The start of the line at hand has been dealt with.
    is_within_line: bool,
}

/// So many bytes of the message were before this byte of what was kept, and aren't there.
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

impl Skim {
    /// Takes the next piece of the message.
    pub fn push(&mut self, mut piece: &[u8]) {
        while !piece.is_empty() {
            let end = piece.iter().position(|&byte| byte == b'\n');
            let (line, rest) = piece.split_at(end.map_or(piece.len(), |end| end + 1));
            piece = rest;
            self.line.extend_from_slice(line);
            if end.is_some() || self.line.len() >= LINE {
                self.take_line(end.is_some());
            }
        }
    }

    pub fn finish(mut self) -> Skimmed {
        self.take_line(true);
        self.end_part();
        Skimmed {
            kept: self.kept,
            cuts: self.cuts,
        }
    }

    fn take_line(&mut self, has_ended: bool) {
        let mut line = std::mem::take(&mut self.line);
        let starts = !std::mem::replace(&mut self.is_within_line, !has_ended);
        if starts && self.parts(&line) {
            self.end_part();
            self.kept.append(&mut line);
            self.body = None;
            self.head = self.kept.len();
        } else if self.body.is_some() {
            self.take_body(&line);
        } else {
            let ends_head = starts && matches!(&line[..], b"\n" | b"\r\n");
            self.kept.append(&mut line);
            if ends_head {
                self.body = Some(self.kept.len());
                self.find_boundary();
            }
        }
        line.clear();
        // Its room is used again.
        self.line = line;
    }

    /// Whether the line is one that parts two parts, or ends the last.
    fn parts(&self, line: &[u8]) -> bool {
        let named = line.strip_prefix(b"--");
        named.is_some_and(|named| self.boundaries.iter().any(|b| named.starts_with(b)))
    }

    fn take_body(&mut self, line: &[u8]) {
        if let Some(tail) = &mut self.tail {
            tail.extend_from_slice(line);
            if tail.len() > 2 * TAIL {
                self.cut += tail.drain(..tail.len() - TAIL).len() as u64;
            }
            return;
        }
        self.kept.extend_from_slice(line);
        if self.kept.len() - self.body.unwrap_or_default() < KEPT {
            return;
        }
        // What comes after the cut goes on with a line, so it is never taken for the start of one.
        let end = line.iter().rposition(|byte| !matches!(byte, b'\r' | b'\n'));
        if let Some(end) = end {
            let ending = line.len() - end - 1;
            self.tail = Some(self.kept.split_off(self.kept.len() - ending));
        }
    }

    fn end_part(&mut self) {
        let Some(tail) = self.tail.take() else { return };
        let len = std::mem::take(&mut self.cut);
        if len > 0 {
            let at = self.kept.len();
            self.cuts.push(Cut { at, len });
        }
        self.kept.extend_from_slice(&tail);
    }

    /// Notes what the headers just read say parts the parts below them.
    fn find_boundary(&mut self) {
        // With a body after them, or there is nothing to read them of.
        let head = [&self.kept[self.head..], b"x"].concat();
        let parsed = MessageParser::new().parse_headers(&head);
        let boundary = parsed.and_then(|message| {
            let content_type = message.root().root_part().content_type()?;
            Some(content_type.attribute("boundary")?.as_bytes().to_vec())
        });
        self.boundaries
            .extend(boundary.filter(|boundary| !boundary.is_empty()));
    }
}

impl Skimmed {
    /// How much was kept, in bytes.
    pub fn kept_len(&self) -> usize {
        self.kept.len()
    }

    /// Where the part with this number lies in the message. `None` if there is no such part.
    pub fn span(&self, part: &str) -> Option<AttachmentSpan> {
        let message = MessageParser::new().parse(&self.kept)?;
        let found = find_part(&message.root(), part)?;
        let mut span = span_of(part.to_owned(), &found);
        for end in [&mut span.start, &mut span.end] {
            let cuts = self.cuts.iter().take_while(|cut| (cut.at as u64) < *end);
            *end += cuts.map(|cut| cut.len).sum::<u64>();
        }
        Some(span)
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

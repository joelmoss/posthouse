//! A raw message that is here whole, read a piece at a time (docs/engine.md, "Attachments of a
//! Message"). What its attachments hold is never all in memory.

use std::collections::HashMap;
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;

use posthouse_mime::{AttachmentSpan, Skim, SpanDecoder, decode_part, without_attachments};
use posthouse_protocol::Attachment;

use crate::store::Raw;

/// How much is read at a time.
const PIECE: usize = 256 * 1024;

/// Where each part of a raw message lies, by its number.
pub(crate) type Spans = HashMap<String, AttachmentSpan>;

/// Where it is.
pub(crate) enum Whole {
    File(File, u64),
    /// One that was built or opened here as a draft, beside whose text its files are.
    Draft(Raw),
}

impl Whole {
    /// The file with it, or `None` if there is none.
    pub(crate) fn at(path: &Path) -> std::io::Result<Option<Whole>> {
        match File::open(path) {
            Ok(file) => {
                let len = file.metadata()?.len();
                Ok(Some(Whole::File(file, len)))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn len(&self) -> u64 {
        match self {
            Whole::File(_, len) => *len,
            Whole::Draft(raw) => raw.len(),
        }
    }

    /// Up to `most` bytes of it, from byte `from` on.
    fn read(&self, from: u64, most: usize) -> std::io::Result<Vec<u8>> {
        match self {
            Whole::File(file, len) => {
                let left = usize::try_from(len.saturating_sub(from)).unwrap_or(usize::MAX);
                let mut read = vec![0; most.min(left)];
                file.read_exact_at(&mut read, from)?;
                Ok(read)
            }
            Whole::Draft(raw) => raw.read(from, most),
        }
    }

    /// Hands over the bytes from `from` to `to`, a piece at a time.
    fn each(
        &self,
        mut from: u64,
        to: u64,
        mut take: impl FnMut(&[u8]) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        while from < to {
            let most = usize::try_from(to - from).map_or(PIECE, |left| left.min(PIECE));
            let read = self.read(from, most)?;
            if read.is_empty() {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            take(&read)?;
            from += read.len() as u64;
        }
        Ok(())
    }

    /// Where each of its parts lies. All of it is read for that.
    pub(crate) fn spans(&self) -> std::io::Result<Spans> {
        let mut skim = Skim::default();
        self.each(0, self.len(), |piece| {
            skim.push(piece);
            Ok(())
        })?;
        Ok(skim.finish().spans())
    }

    fn all(&self) -> std::io::Result<Vec<u8>> {
        let mut all = Vec::with_capacity(self.len() as usize);
        self.each(0, self.len(), |piece| {
            all.extend_from_slice(piece);
            Ok(())
        })?;
        Ok(all)
    }

    /// All of it but what these attachments hold, whose headers stay.
    pub(crate) fn without(
        &self,
        attachments: &[Attachment],
        spans: &Spans,
    ) -> std::io::Result<Vec<u8>> {
        let own = attachments.iter().map(|a| spans.get(&a.part).cloned());
        let own: Option<Vec<AttachmentSpan>> = own.collect();
        let kept = own.and_then(|own| without_attachments(&own, self.len()));
        let Some(kept) = kept else {
            return self.all();
        };
        let mut without = Vec::new();
        for range in kept {
            self.each(range.start, range.end, |piece| {
                without.extend_from_slice(piece);
                Ok(())
            })?;
        }
        Ok(without)
    }

    /// Writes what the attachment holds to a new file, and says whether there is such a part. If
    /// it fails, there is no file.
    pub(crate) fn copy_part(
        &self,
        attachment: &Attachment,
        spans: &Spans,
        to: &Path,
    ) -> std::io::Result<bool> {
        let mut file = File::create_new(to)?;
        let copied = self.decode_onto(attachment, spans, &mut file);
        if !matches!(copied, Ok(true)) {
            let _ = std::fs::remove_file(to);
        }
        copied
    }

    fn decode_onto(
        &self,
        attachment: &Attachment,
        spans: &Spans,
        file: &mut File,
    ) -> std::io::Result<bool> {
        if let Some(span) = spans.get(&attachment.part) {
            let mut decoder = SpanDecoder::new(span.encoding);
            let mut written = 0;
            let mut write = |decoded: Vec<u8>| {
                written += decoded.len();
                file.write_all(&decoded)
            };
            self.each(span.start, span.end, |piece| write(decoder.push(piece)))?;
            write(decoder.finish())?;
            if i64::try_from(written) == Ok(attachment.size) {
                return Ok(true);
            }
        }
        // It is laid out in a way that can't be read a piece at a time.
        let Some(part) = decode_part(&self.all()?, &attachment.part) else {
            return Ok(false);
        };
        file.set_len(0)?;
        file.write_all_at(&part.body, 0)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_an_attachment_holds_is_read_and_left_out_as_the_server_does() {
        let mut raw = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n\
            --b\r\nContent-Type: text/plain\r\n\r\nSee attached.\r\n"
            .to_vec();
        let holds: Vec<u8> = (0..1_000_000_u32).map(|n| (n % 251) as u8).collect();
        raw.extend_from_slice(
            b"--b\r\nContent-Type: application/pdf; name=a.pdf\r\n\
              Content-Transfer-Encoding: base64\r\n\r\n",
        );
        posthouse_mime::encode_lines(&holds, &mut raw);
        raw.extend_from_slice(
            b"\r\n--b\r\nContent-Type: text/x-sql; name=b.sql\r\n\
              Content-Disposition: attachment\r\n\r\nDROP\r\n--b--\r\n",
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raw");
        assert!(Whole::at(&path).unwrap().is_none());
        std::fs::write(&path, &raw).unwrap();
        let whole = Whole::at(&path).unwrap().unwrap();

        let spans = whole.spans().unwrap();
        let parsed = posthouse_mime::parse(&raw);
        let kept = without_attachments(&parsed.attachment_spans, raw.len() as u64).unwrap();
        let expected: Vec<u8> = kept
            .into_iter()
            .flat_map(|range| raw[range.start as usize..range.end as usize].to_vec())
            .collect();
        assert!(whole.without(&parsed.attachments, &spans).unwrap() == expected);

        let to = dir.path().join("copy");
        let [pdf, sql] = &parsed.attachments[..] else {
            panic!("{:?}", parsed.attachments);
        };
        assert!(whole.copy_part(pdf, &spans, &to).unwrap());
        assert!(std::fs::read(&to).unwrap() == holds);
        // Never over another file.
        assert!(whole.copy_part(sql, &spans, &to).is_err());
        assert!(std::fs::read(&to).unwrap() == holds);
        std::fs::remove_file(&to).unwrap();
        // The size that the server gave may be another.
        let odd = Attachment {
            size: 9,
            ..sql.clone()
        };
        assert!(whole.copy_part(&odd, &spans, &to).unwrap());
        assert_eq!(std::fs::read(&to).unwrap(), b"DROP");
        std::fs::remove_file(&to).unwrap();
        let gone = Attachment {
            part: "9".into(),
            ..sql.clone()
        };
        assert!(!whole.copy_part(&gone, &spans, &to).unwrap());
        assert!(!to.exists());
    }
}

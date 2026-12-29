//! What a reply or a forward begins with, from the message it is of (docs/engine.md, "Replies" and
//! "Forwarding"). Pure, with no I/O.

use posthouse_mime::{Draft, DraftFile, encoded_len, frame_draft, settled_name};
use posthouse_protocol::{Attachment, MAX_RAW_BYTES};
use uuid::Uuid;

use crate::quote::{self, Above};
use crate::store::{Answered, Answering, Begun, LeftOut, People};

/// How much of the largest message the files of a forward leave for who it is to and what is typed,
/// in bytes.
const SPARE: u64 = 64 * 1024;

/// What a picture that the quote shows holds.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Holds {
    Bytes(Vec<u8>),
    /// What one of the attachments listed does, which may have yet to be downloaded.
    Listed(Attachment),
}

/// A reply or a forward, but for what the files and pictures it needs hold.
pub(crate) struct Planned {
    pub(crate) begun: Begun,
    /// The quote's pictures, in order.
    pub(crate) pictures: Vec<Holds>,
    /// The original's files that come along, in order.
    pub(crate) files: Vec<(Attachment, DraftFile)>,
}

/// Lays out what answers or forwards the Message with this raw message, which needn't have what its
/// attachments hold, `listed` here. The line that says when it was written is by a clock
/// `utc_offset` seconds ahead of UTC.
pub(crate) fn plan(
    message_id: Uuid,
    raw: &[u8],
    listed: &[Attachment],
    answered: &Answered,
    answering: Answering,
    utc_offset: i32,
) -> Planned {
    let parsed = posthouse_mime::parse(raw);
    let date = parsed.date.as_ref().unwrap_or(&answered.received_at);
    let is_forward = answering == Answering::Forward;
    let attribution = if is_forward {
        posthouse_mime::forwarded_from(&parsed, date, utc_offset)
    } else {
        posthouse_mime::attribution(date, utc_offset, parsed.from.first())
    };
    let primary = answered.own.primary.as_deref().unwrap_or_default();
    let domain = primary.rsplit_once('@').map_or("localhost", |(_, d)| d);
    let above = Above {
        attribution: &attribution,
        is_forward,
    };
    let quoted = quote::quote(message_id, raw, listed, above, domain);
    let pictures: Vec<Holds> = quoted
        .parts
        .iter()
        .map(|part| match listed.iter().find(|a| a.part == *part) {
            // What the server took for an attachment is a picture in the text.
            Some(attachment) => Holds::Listed(attachment.clone()),
            None => {
                let part = posthouse_mime::decode_part(raw, part);
                Holds::Bytes(part.map_or(Vec::new(), |part| part.body))
            }
        })
        .collect();
    let (mut files, mut left_out) = (Vec::new(), Vec::new());
    if is_forward {
        let own = listed.iter().filter(|a| !quoted.parts.contains(&a.part));
        let own = own.map(|attachment| (attachment.clone(), file_of(raw, attachment)));
        let draft = Draft {
            quote: Some(quoted.quote.clone()),
            ..Draft::default()
        };
        let shown = pictures.iter().map(|picture| match picture {
            Holds::Bytes(bytes) => bytes.len() as u64,
            Holds::Listed(attachment) => size_of(attachment),
        });
        let taken = frame_draft(&draft, &[]).bytes.len() as u64
            + shown.map(encoded_len).sum::<u64>()
            + SPARE;
        (files, left_out) = that_fit((MAX_RAW_BYTES as u64).saturating_sub(taken), own);
    }
    let (in_reply_to, references) = posthouse_mime::reply_references(&parsed);
    Planned {
        begun: Begun {
            people: People {
                from: parsed.from,
                reply_to: parsed.reply_to,
                to: parsed.to,
                cc: parsed.cc,
            },
            answering,
            subject: parsed.subject,
            in_reply_to,
            references,
            quote: quoted.quote,
            is_shortened: quoted.is_shortened,
            pictures: Vec::new(),
            files: Vec::new(),
            left_out,
        },
        pictures,
        files,
    }
}

/// The files that there is room for, taking each in order that fits, and those left out.
fn that_fit(
    mut room: u64,
    files: impl Iterator<Item = (Attachment, DraftFile)>,
) -> (Vec<(Attachment, DraftFile)>, Vec<LeftOut>) {
    // As long as those that drafts here have, which is in what parts each file from the next.
    let envelope = Draft {
        message_id: "0".repeat(32),
        ..Draft::default()
    };
    let round = |files: &[DraftFile]| frame_draft(&envelope, files).bytes.len() as u64;
    let (mut taken, mut left_out) = (Vec::new(), Vec::new());
    for (attachment, file) in files {
        // What the first has round it is for them all.
        let (one, two) = (file.clone(), [file.clone(), file.clone()]);
        let needs = round(&two) - round(&[one]) + encoded_len(file.size);
        match room.checked_sub(needs) {
            Some(left) => {
                room = left;
                taken.push((attachment, file));
            }
            None => left_out.push(LeftOut {
                name: file.name,
                size: file.size,
            }),
        }
    }
    (taken, left_out)
}

pub(crate) fn size_of(attachment: &Attachment) -> u64 {
    u64::try_from(attachment.size).unwrap_or(0)
}

/// The attachment as a draft's own file.
fn file_of(raw: &[u8], attachment: &Attachment) -> DraftFile {
    let mut name = settled_name(attachment.filename.as_deref().unwrap_or_default());
    // Mail allows no base64 round a message, so its type goes, and only its name says what it is.
    if attachment.content_type == "message/rfc822" && !name.to_lowercase().ends_with(".eml") {
        name.push_str(".eml");
    }
    let content_type = posthouse_mime::full_type(raw, &attachment.part);
    DraftFile {
        name,
        content_type: content_type.unwrap_or_else(|| attachment.content_type.clone()),
        size: size_of(attachment),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(sizes: &[u64]) -> Vec<(Attachment, DraftFile)> {
        let file = |(at, size): (usize, &u64)| {
            let attachment = Attachment {
                part: format!("{}", at + 2),
                filename: Some(format!("{at}.pdf")),
                content_type: "application/pdf".into(),
                size: i64::try_from(*size).unwrap(),
            };
            let file = file_of(b"", &attachment);
            (attachment, file)
        };
        sizes.iter().enumerate().map(file).collect()
    }

    #[test]
    fn the_files_that_fit_come_along_in_order_and_the_rest_are_named() {
        let named = |sizes: &[u64], room| {
            let (taken, left_out) = that_fit(room, files(sizes).into_iter());
            let taken: Vec<String> = taken.into_iter().map(|(_, file)| file.name).collect();
            let left_out: Vec<String> = left_out.into_iter().map(|file| file.name).collect();
            (taken.join(" "), left_out.join(" "))
        };
        let both = |taken: &str, left_out: &str| (taken.to_owned(), left_out.to_owned());
        let mb = 1_000_000;
        assert_eq!(named(&[mb, mb], 3 * mb), both("0.pdf 1.pdf", ""));
        assert_eq!(
            named(&[mb, 9 * mb, mb, 3 * mb, 0], 3 * mb),
            both("0.pdf 2.pdf 4.pdf", "1.pdf 3.pdf")
        );
        assert_eq!(named(&[mb], mb), both("", "0.pdf"));
        assert_eq!(named(&[0], 0), both("", "0.pdf"));
        // What is counted for them is no less than they take.
        let many = files(&[100; 500]);
        let named: Vec<DraftFile> = many.iter().map(|(_, file)| file.clone()).collect();
        let draft = Draft {
            message_id: format!("{}@example.com", Uuid::nil()),
            ..Draft::default()
        };
        let takes = |files: &[DraftFile]| {
            let round_them = frame_draft(&draft, files).bytes.len() as u64;
            round_them + files.iter().map(|f| encoded_len(f.size)).sum::<u64>()
        };
        let room = takes(&named) - takes(&named[..1]);
        let left_out = |room| {
            let rest = files(&[100; 500]).split_off(1);
            that_fit(room, rest.into_iter()).1.len()
        };
        assert_eq!((left_out(room), left_out(room - 1)), (0, 1));
    }

    #[test]
    fn a_message_within_the_original_keeps_an_ending_that_says_so() {
        let of = |filename: Option<&str>| {
            let attachment = Attachment {
                part: "2".into(),
                filename: filename.map(Into::into),
                content_type: "message/rfc822".into(),
                size: 1,
            };
            file_of(b"", &attachment).name
        };
        assert_eq!(of(None), "Attachment.eml");
        assert_eq!(of(Some("Re: Lunch")), "Re: Lunch.eml");
        assert_eq!(of(Some("a.EML")), "a.EML");
    }
}

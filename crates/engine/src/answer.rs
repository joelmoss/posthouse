//! What a reply or a forward begins with, from the message it is of (docs/engine.md, "Replies" and
//! "Forwarding"). Pure, with no I/O.

use posthouse_mime::{Draft, DraftFile, encoded_len, frame_draft, settled_name};
use posthouse_protocol::{Attachment, MAX_RAW_BYTES};
use uuid::Uuid;

use crate::quote::{self, Above};
use crate::store::{Answered, Answering, Begun, LeftOut, People, WhyLeftOut};

/// How much of the largest message the files of a forward leave for who it is to and what is typed,
/// in bytes.
const SPARE: u64 = 64 * 1024;
/// How many of the original's files come along at most. Each is one more to download and to keep, and
/// a stranger can put thousands in a message.
const MOST_FILES: usize = 300;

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
    let mut pictures: Vec<Holds> = quoted
        .parts
        .iter()
        .map(|part| match listed.iter().find(|a| a.part == *part) {
            // What the server took for an attachment is a picture in the text.
            Some(attachment) => Holds::Listed(attachment.clone()),
            None => Holds::Bytes(Vec::new()),
        })
        .collect();
    let parts: Vec<&str> = quoted.parts.iter().map(|part| &**part).collect();
    posthouse_mime::each_part(raw, &parts, |at, part| {
        if let Holds::Bytes(bytes) = &mut pictures[at] {
            *bytes = part.body;
        }
    });
    let (mut files, mut left_out) = (Vec::new(), Vec::new());
    if is_forward {
        let own = listed.iter().filter(|a| !quoted.parts.contains(&a.part));
        let own: Vec<&Attachment> = own.collect();
        let numbers: Vec<&str> = own.iter().map(|attachment| &*attachment.part).collect();
        let types = posthouse_mime::full_types(raw, &numbers);
        let own = own.into_iter().zip(types);
        let own = own.map(|(attachment, kind)| (attachment.clone(), file_of(attachment, kind)));
        let draft = Draft {
            // It can be of any length.
            subject: posthouse_mime::forward_subject(&parsed.subject),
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
        let left = room.checked_sub(needs);
        let why = match left {
            None => WhyLeftOut::TooLarge,
            Some(_) if taken.len() == MOST_FILES => WhyLeftOut::TooMany,
            Some(left) => {
                room = left;
                taken.push((attachment, file));
                continue;
            }
        };
        left_out.push(LeftOut {
            name: file.name,
            size: file.size,
            why,
        });
    }
    (taken, left_out)
}

pub(crate) fn size_of(attachment: &Attachment) -> u64 {
    u64::try_from(attachment.size).unwrap_or(0)
}

/// The attachment as a draft's own file, given its type with all that says.
fn file_of(attachment: &Attachment, content_type: Option<String>) -> DraftFile {
    let mut name = settled_name(attachment.filename.as_deref().unwrap_or_default());
    // Mail allows no base64 round a message, so its type goes, and only its name says what it is.
    if attachment.content_type == "message/rfc822" && !name.to_lowercase().ends_with(".eml") {
        name.push_str(".eml");
    }
    DraftFile {
        name,
        content_type: content_type.unwrap_or_else(|| attachment.content_type.clone()),
        size: size_of(attachment),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn files(sizes: &[u64]) -> Vec<(Attachment, DraftFile)> {
        let file = |(at, size): (usize, &u64)| {
            let attachment = Attachment {
                part: format!("{}", at + 2),
                filename: Some(format!("{at}.pdf")),
                content_type: "application/pdf".into(),
                size: i64::try_from(*size).unwrap(),
            };
            let file = file_of(&attachment, None);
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
        let many = files(&[100; 300]);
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
            let rest = files(&[100; 300]).split_off(1);
            that_fit(room, rest.into_iter()).1.len()
        };
        assert_eq!((left_out(room), left_out(room - 1)), (0, 1));
    }

    #[test]
    fn no_more_files_come_along_than_there_is_any_use_for() {
        let mut sizes = vec![100; 302];
        (sizes[1], sizes[301]) = (9_000_000, 9_000_000);
        let (taken, left_out) = that_fit(1_000_000, files(&sizes).into_iter());
        assert_eq!(taken.len(), 300);
        assert_eq!(taken[299].1.name, "300.pdf");
        let why = |sizes: &[u64]| {
            let (_, left_out) = that_fit(1_000_000, files(sizes).into_iter());
            left_out.iter().map(|file| file.why).collect::<Vec<_>>()
        };
        let large = WhyLeftOut::TooLarge;
        assert_eq!(why(&sizes), [large, large]);
        assert_eq!(left_out.len(), 2);
        assert_eq!(why(&[100; 302]), [WhyLeftOut::TooMany; 2]);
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
            file_of(&attachment, None).name
        };
        assert_eq!(of(None), "Attachment.eml");
        assert_eq!(of(Some("Re: Lunch")), "Re: Lunch.eml");
        assert_eq!(of(Some("a.EML")), "a.EML");
    }

    /// A message with this HTML, and these parts beside it or attached: each a Content-ID or a
    /// name, and what it holds in base64.
    fn message(body: &str, pictures: &[(String, String)], files: &[(String, String)]) -> Vec<u8> {
        let mut raw = format!(
            "From: Grace <grace@example.org>\r\nSubject: Plans\r\n\
             Content-Type: multipart/mixed; boundary=m\r\n\r\n\
             --m\r\nContent-Type: multipart/related; boundary=r\r\n\r\n\
             --r\r\nContent-Type: text/html\r\n\r\n{body}\r\n"
        );
        for (id, holds) in pictures {
            raw.push_str(&format!(
                "--r\r\nContent-Type: image/png\r\nContent-ID: <{id}>\r\n\
                 Content-Transfer-Encoding: base64\r\n\r\n{holds}\r\n"
            ));
        }
        raw.push_str("--r--\r\n");
        for (name, holds) in files {
            raw.push_str(&format!(
                "--m\r\nContent-Type: application/pdf\r\n\
                 Content-Disposition: attachment; filename=\"{name}\"\r\n\
                 Content-Transfer-Encoding: base64\r\n\r\n{holds}\r\n"
            ));
        }
        (raw + "--m--\r\n").into_bytes()
    }

    fn each(count: usize, name: &str, len: usize) -> Vec<(String, String)> {
        let holds = "A".repeat(len.div_ceil(3) * 4);
        (0..count)
            .map(|at| (format!("{name}{at}"), holds.clone()))
            .collect()
    }

    /// Plans a forward of it, without what its attachments hold, and checks that it can be sent,
    /// that nothing attached to it is lost without a word, and that another Device can open it.
    fn forwarded(raw: &[u8], most: u64) -> Planned {
        let parsed = posthouse_mime::parse(raw);
        let kept = posthouse_mime::without_attachments(&parsed.attachment_spans, raw.len() as u64);
        let mut without = Vec::new();
        for range in kept.unwrap() {
            without.extend_from_slice(&raw[range.start as usize..range.end as usize]);
        }
        let listed = &parsed.attachments;
        let answered = Answered {
            own: Default::default(),
            received_at: "2026-12-28T10:04:00Z".into(),
        };
        let id = Uuid::from_u128(1);
        let began = Instant::now();
        let planned = plan(id, &without, listed, &answered, Answering::Forward, 0);
        let took = began.elapsed();
        println!("{} bytes took {took:?}", raw.len());
        // Unoptimised, so these are far from what the app takes.
        assert!(took < Duration::from_secs(most), "it took {took:?}");

        let begun = &planned.begun;
        let shown = planned.pictures.iter();
        let shown = shown.filter(|picture| matches!(picture, Holds::Listed(_)));
        assert_eq!(
            shown.count() + planned.files.len() + begun.left_out.len(),
            listed.len()
        );
        let draft = Draft {
            message_id: format!("{id}@example.com"),
            from: "joel@example.com".into(),
            to: "cat@example.org".into(),
            subject: posthouse_mime::forward_subject(&begun.subject),
            quote: Some(begun.quote.clone()),
            ..Draft::default()
        };
        let own: Vec<DraftFile> = planned.files.iter().map(|(_, file)| file.clone()).collect();
        let pictures = planned.pictures.iter().map(|picture| match picture {
            Holds::Bytes(bytes) => bytes.len() as u64,
            Holds::Listed(attachment) => size_of(attachment),
        });
        let sizes: Vec<u64> = pictures.chain(own.iter().map(|file| file.size)).collect();
        let frame = frame_draft(&draft, &own);
        let length = frame.bytes.len() as u64 + sizes.iter().copied().map(encoded_len).sum::<u64>();
        assert!(length <= MAX_RAW_BYTES as u64, "{length}");
        // Nothing stays behind for its size that there was room for.
        let room = MAX_RAW_BYTES as u64 - length;
        for file in &begun.left_out {
            let is_large = file.why == WhyLeftOut::TooLarge;
            assert!(
                !is_large || encoded_len(file.size) + 1000 + SPARE > room,
                "{file:?}"
            );
        }
        let (read, _) = posthouse_mime::read_draft_and_files(&frame.bytes).unwrap();
        assert_eq!(read.quote, draft.quote);
        planned
    }

    #[test]
    fn a_huge_original_leaves_what_room_it_has_to_its_files() {
        // Its layout doesn't fit, and then not all of its text does.
        let body = "<p>Hello there</p>\r\n".repeat(1_700_000);
        let planned = forwarded(&message(&body, &[], &each(5, "f", 4_500_000)), 120);
        assert!(planned.begun.is_shortened);
        assert!(!planned.begun.quote.html.contains("<p"));
        assert_eq!(planned.files.len(), 2);
        // All of this fits, and hardly anything beside it.
        let word = format!("<b style=\"color:red\">{}</b> ", "Word ".repeat(15)).repeat(133_000);
        let raw = message(
            &word,
            &[],
            &[each(1, "a", 1_500_000), each(3, "b", 200_000)].concat(),
        );
        let planned = forwarded(&raw, 120);
        assert!(!planned.begun.is_shortened && planned.begun.quote.html.contains("<b"));
        let names = planned.files.iter().map(|(_, file)| &*file.name);
        assert_eq!(names.collect::<Vec<_>>(), ["b0", "b1", "b2"]);
    }

    #[test]
    fn many_pictures_and_files_are_told_apart() {
        let shows = |count: usize| -> String {
            (0..count)
                .map(|at| format!("<img src=\"cid:p{at}\">"))
                .collect()
        };
        let raw = message(&shows(4000), &each(4000, "p", 300), &each(4000, "f", 300));
        let planned = forwarded(&raw, 60);
        assert_eq!((planned.pictures.len(), planned.files.len()), (300, 300));
        assert!(planned.begun.is_shortened);
        assert_eq!(planned.begun.left_out.len(), 3700);
        // Those not shown are files.
        let raw = message(&shows(50), &each(80, "p", 300_000), &each(3, "f", 300_000));
        let planned = forwarded(&raw, 60);
        assert!(!planned.begun.is_shortened);
        assert_eq!(planned.pictures.len(), 50);
        assert_eq!(
            (planned.files.len(), planned.begun.left_out.len()),
            (13, 20)
        );
        let bytes = |picture: &Holds| matches!(picture, Holds::Bytes(b) if b.len() == 300_000);
        assert!(planned.pictures.iter().all(bytes));
    }

    #[test]
    fn a_crafted_original_keeps_its_files() {
        let rules: String = (0..5000)
            .map(|n| format!("p p:not(.a{n}){{color:red}}"))
            .collect();
        let slow = format!("<style>{rules}</style>{}", "<p>Hi</p>".repeat(20_000));
        let long = format!(
            "<style>p{{font-family:{}}}</style>{}",
            "x".repeat(500_000),
            "<p>Hi</p>".repeat(200)
        );
        let deep = format!("{}Hi", "<div>".repeat(500_000));
        for body in [slow, long, deep] {
            let planned = forwarded(&message(&body, &[], &each(4, "f", 5_000_000)), 60);
            assert!(planned.begun.quote.text.contains("Hi"));
            assert_eq!(planned.files.len(), 3);
        }
    }

    #[test]
    fn a_footer_after_the_html_is_quoted_and_is_no_file() {
        let raw = message("<p>Lunch?</p>", &[], &each(2, "f", 10));
        let raw = String::from_utf8(raw).unwrap();
        let footer = "--m\r\nContent-Type: text/plain\r\n\r\nThe lunch list\r\n--m--\r\n";
        let planned = forwarded(raw.replace("--m--\r\n", footer).as_bytes(), 60);
        let quote = &planned.begun.quote;
        assert!(quote.text.contains("Lunch?") && quote.text.contains("The lunch list"));
        assert!(quote.html.contains("<p>Lunch?</p>") && quote.html.contains("The lunch list"));
        assert_eq!(planned.files.len(), 2);
    }

    /// Whoever wrote it may have put anything in it.
    #[test]
    fn a_long_subject_and_many_people_count_too() {
        let raw = String::from_utf8(message("<p>Hi</p>", &[], &each(200, "f", 100_000))).unwrap();
        let people: String = (0..30_000)
            .map(|at| format!("p{at}@example.org,\r\n "))
            .collect();
        let raw = raw.replace(
            "Subject: Plans",
            &format!(
                "To: {people}last@example.org\r\nSubject: {}",
                "\u{e9} and so on ".repeat(60_000)
            ),
        );
        let planned = forwarded(raw.as_bytes(), 60);
        assert!(planned.files.len() > 150);
        assert!(planned.begun.quote.attribution.len() < 10_000);
    }
}

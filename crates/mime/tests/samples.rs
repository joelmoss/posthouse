//! The mime crate against sample messages modelled on real clients'.

use posthouse_mime::{Attachment, ParsedMessage, Person, decode_part, parse, subject_key};

const PLAIN: &[u8] = include_bytes!("samples/plain.eml");
const HTML_ONLY: &[u8] = include_bytes!("samples/html-only.eml");
const ALTERNATIVE: &[u8] = include_bytes!("samples/alternative.eml");
const ATTACHMENTS: &[u8] = include_bytes!("samples/attachments.eml");
const INLINE_IMAGES: &[u8] = include_bytes!("samples/inline-images.eml");
const ENCODED_HEADERS: &[u8] = include_bytes!("samples/encoded-headers.eml");
const ISO_2022_JP: &[u8] = include_bytes!("samples/iso-2022-jp.eml");
const MALFORMED: &[u8] = include_bytes!("samples/malformed.eml");

const AGENDA_PDF: &[u8] = include_bytes!("samples/agenda.pdf");
const LOGO_GIF: &[u8] = include_bytes!("samples/logo.gif");

const ALL: &[&[u8]] = &[
    PLAIN,
    HTML_ONLY,
    ALTERNATIVE,
    ATTACHMENTS,
    INLINE_IMAGES,
    ENCODED_HEADERS,
    ISO_2022_JP,
    MALFORMED,
];

fn person(name: Option<&str>, address: &str) -> Person {
    Person {
        name: name.map(str::to_owned),
        address: address.to_owned(),
    }
}

fn attachment(part: &str, filename: Option<&str>, content_type: &str, size: usize) -> Attachment {
    Attachment {
        part: part.to_owned(),
        filename: filename.map(str::to_owned),
        content_type: content_type.to_owned(),
        size: size as i64,
    }
}

#[test]
fn a_plain_text_reply() {
    assert_eq!(
        parse(PLAIN),
        ParsedMessage {
            date: Some("2026-12-01T08:14:07Z".into()),
            from: vec![person(Some("Ann Lee"), "ann@example.com")],
            to: vec![
                person(Some("Joel"), "joel@example.org"),
                person(None, "bob@example.net"),
            ],
            // Groups are flattened, and an empty group adds nobody.
            cc: vec![
                person(None, "carol@example.net"),
                person(Some("Dan, Jr."), "dan@example.net"),
            ],
            reply_to: vec![person(Some("Ann at home"), "ann.lee@example.net")],
            subject: "Re: Plans for Thursday".into(),
            message_id: Some("<CAF3x9@mail.example.com>".into()),
            in_reply_to: vec!["<0193a4@example.org>".into()],
            references: vec!["<first@example.org>".into(), "<0193a4@example.org>".into()],
            subject_key: "plans for thursday".into(),
            // The quote, and the attribution Gmail wraps over two lines, are left out.
            snippet: "Are we still on for Thursday? I've booked the room from two.".into(),
            attachments: vec![],
        }
    );
}

#[test]
fn html_only_leaves_out_the_quoted_message() {
    let message = parse(HTML_ONLY);

    assert_eq!(
        message.from,
        vec![person(Some("Lists"), "list@lists.example.com")]
    );
    assert_eq!(message.date.as_deref(), Some("2026-12-02T15:00:00Z"));
    assert_eq!(message.subject_key, "release notes");
    assert_eq!(message.snippet, "The notes & the changelog are ready.");
    assert_eq!(
        message.message_id.as_deref(),
        Some("<html1@lists.example.com>")
    );
    assert!(message.in_reply_to.is_empty());
    assert!(message.references.is_empty());
}

#[test]
fn multipart_alternative_takes_the_snippet_from_the_plain_part() {
    let message = parse(ALTERNATIVE);

    assert_eq!(
        message.from,
        vec![person(Some("Renée Dubois"), "renee@example.fr")]
    );
    assert_eq!(message.subject_key, "cafe menu");
    assert_eq!(message.snippet, "Voilà le menu du café pour vendredi.");
    assert!(message.attachments.is_empty());
}

#[test]
fn attachments_are_listed_with_imap_part_numbers() {
    let message = parse(ATTACHMENTS);

    assert_eq!(message.snippet, "Here is the agenda, with notes.");
    assert_eq!(
        message.attachments,
        vec![
            attachment("2", Some("agenda.pdf"), "application/pdf", AGENDA_PDF.len()),
            attachment("3", Some("notes.txt"), "text/plain", 38),
            // A forwarded message is one attachment; its own parts aren't listed.
            attachment("4", None, "message/rfc822", 327),
        ]
    );
}

#[test]
fn a_part_decoded_by_its_number_matches_the_attachment() {
    for sample in ALL {
        for listed in parse(sample).attachments {
            let part = decode_part(sample, &listed.part).expect("a listed part decodes");
            assert_eq!(part.body.len() as i64, listed.size, "part {}", listed.part);
            assert_eq!(part.content_type, listed.content_type);
            assert_eq!(part.filename, listed.filename);
        }
    }

    let pdf = decode_part(ATTACHMENTS, "2").unwrap();
    assert_eq!(pdf.body, AGENDA_PDF);
    assert_eq!(pdf.content_type, "application/pdf");
    assert_eq!(
        decode_part(ATTACHMENTS, "3").unwrap().body,
        b"Room 4, from two.\r\nBring the agenda.\r\n"
    );
}

#[test]
fn parts_inside_a_forwarded_message_are_numbered_under_it() {
    let body = decode_part(ATTACHMENTS, "4.1").unwrap();
    assert_eq!(body.body, b"Inner body.");
    let png = decode_part(ATTACHMENTS, "4.2").unwrap();
    assert_eq!(png.content_type, "image/png");
    assert_eq!(png.body, b"\x89PNG\r\n\x1a\n");
    assert_eq!(
        decode_part(ATTACHMENTS, "1.2").unwrap().content_type,
        "text/html"
    );
}

#[test]
fn a_single_part_message_has_one_part() {
    assert!(
        decode_part(PLAIN, "1")
            .unwrap()
            .body
            .starts_with(b"Are we still on")
    );
    assert_eq!(decode_part(PLAIN, "1.1"), None);
    assert_eq!(decode_part(PLAIN, "2"), None);
}

#[test]
fn unreadable_part_numbers_decode_nothing() {
    for number in [
        "",
        "0",
        "1..2",
        ".1",
        "1.",
        "a",
        "-1",
        "99",
        "18446744073709551616",
        "2.0",
    ] {
        assert_eq!(decode_part(ATTACHMENTS, number), None, "{number:?}");
    }
}

#[test]
fn inline_images_the_html_uses_are_left_out() {
    let message = parse(INLINE_IMAGES);

    // The logo is used by cid:, in another case; the spare image isn't used;
    // the text file has a name but isn't marked as an attachment.
    assert_eq!(
        message.attachments,
        vec![attachment(
            "1.3",
            Some("spare.gif"),
            "image/gif",
            LOGO_GIF.len()
        )]
    );
    assert_eq!(decode_part(INLINE_IMAGES, "1.2").unwrap().body, LOGO_GIF);
    assert_eq!(message.snippet, "What do you think of the logo?");
}

#[test]
fn encoded_headers_and_an_8_bit_charset() {
    let message = parse(ENCODED_HEADERS);

    assert_eq!(
        message.from,
        vec![person(Some("Jörg Müller"), "joerg@example.de")]
    );
    assert_eq!(message.to, vec![person(Some("山田"), "yamada@example.jp")]);
    assert_eq!(message.subject, "Später 👋 am Freitag");
    assert_eq!(message.date.as_deref(), Some("2026-12-05T05:00:00Z"));
    assert_eq!(message.snippet, "Grüße aus Köln.");
}

#[test]
fn a_multi_byte_charset() {
    let message = parse(ISO_2022_JP);

    assert_eq!(message.from, vec![person(None, "yamada@example.jp")]);
    assert_eq!(message.subject, "会議");
    assert_eq!(message.snippet, "明日の会議について。");
}

#[test]
fn a_malformed_message_gives_what_can_be_read() {
    let message = parse(MALFORMED);

    assert_eq!(message.date, None);
    assert_eq!(message.message_id, None);
    assert_eq!(message.to, vec![person(None, "joel@example.org")]);
    assert!(message.subject.ends_with("half"), "{:?}", message.subject);
    assert!(
        message.snippet.ends_with("au lait"),
        "{:?}",
        message.snippet
    );
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].filename.as_deref(), Some("cut.zip"));
}

#[test]
fn bytes_that_are_not_a_message_give_empty_fields() {
    for raw in [&b""[..], b"hello world", b"\xff\xfe\x00"] {
        assert_eq!(parse(raw), ParsedMessage::default());
        assert_eq!(decode_part(raw, "1"), None);
    }
}

#[test]
fn every_cut_off_sample_parses() {
    for sample in ALL {
        for end in 0..=sample.len() {
            let raw = &sample[..end];
            for listed in parse(raw).attachments {
                decode_part(raw, &listed.part).expect("a listed part decodes");
            }
        }
    }
}

#[test]
fn the_subject_key_strips_reply_and_forward_prefixes_and_list_tags() {
    for subject in [
        "Plans for Thursday",
        "Re: Plans for Thursday",
        "RE: Plans for Thursday",
        "re: Plans for Thursday",
        "Fwd: Plans for Thursday",
        "FWD: Plans for Thursday",
        "Fw: Plans for Thursday",
        "Re: Re: Fwd: Plans for Thursday",
        "AW: Plans for Thursday",
        "SV: Plans for Thursday",
        "VS: Plans for Thursday",
        "RE : Plans for Thursday",
        "[list-tag] Plans for Thursday",
        "Re: [list-tag] Re: Plans for Thursday",
        "  re:  plans   FOR thursday ",
    ] {
        assert_eq!(subject_key(subject), "plans for thursday", "{subject:?}");
    }
    assert_eq!(subject_key(""), "");
}

#[test]
fn a_long_snippet_stops_near_200_characters_at_a_word() {
    let words = "word ".repeat(100);
    let raw = format!("Subject: Long\r\n\r\n{words}\r\n");
    let snippet = parse(raw.as_bytes()).snippet;

    assert!(
        (180..=200).contains(&snippet.chars().count()),
        "{snippet:?}"
    );
    assert!(snippet.ends_with("word"));
}

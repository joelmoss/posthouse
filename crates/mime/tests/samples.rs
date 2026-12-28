//! The mime crate against sample messages modelled on real clients'.

use base64::Engine;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use posthouse_mime::{
    Attachment, BodyText, ParsedMessage, Person, TransferEncoding, body, decode_part, decode_span,
    has_header, is_from_one_person, lay_out, only_headers_before_the_body, parse, strip_headers,
    subject_key, with_crlf, without_attachments,
};

const PLAIN: &[u8] = include_bytes!("samples/plain.eml");
const HTML_ONLY: &[u8] = include_bytes!("samples/html-only.eml");
const ALTERNATIVE: &[u8] = include_bytes!("samples/alternative.eml");
const ATTACHMENTS: &[u8] = include_bytes!("samples/attachments.eml");
const INLINE_IMAGES: &[u8] = include_bytes!("samples/inline-images.eml");
const ENCODED_HEADERS: &[u8] = include_bytes!("samples/encoded-headers.eml");
const ISO_2022_JP: &[u8] = include_bytes!("samples/iso-2022-jp.eml");
const MALFORMED: &[u8] = include_bytes!("samples/malformed.eml");
const LIST_FOOTER: &[u8] = include_bytes!("samples/list-footer.eml");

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
    LIST_FOOTER,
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
            bcc: vec![],
            without_address: vec![],
            reply_to: vec![person(Some("Ann at home"), "ann.lee@example.net")],
            subject: "Re: Plans for Thursday".into(),
            message_id: Some("<CAF3x9@mail.example.com>".into()),
            in_reply_to: vec!["<0193a4@example.org>".into()],
            references: vec!["<first@example.org>".into(), "<0193a4@example.org>".into()],
            subject_key: "plans for thursday".into(),
            // The quote, and the attribution Gmail wraps over two lines, are left out.
            snippet: "Are we still on for Thursday? I've booked the room from two.".into(),
            attachments: vec![],
            attachment_spans: vec![],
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

/// Undoes a transfer encoding, independently of the crate: base64 with
/// line breaks dropped, or quoted-printable's escapes and soft line breaks.
fn undo(encoding: TransferEncoding, bytes: &[u8]) -> Vec<u8> {
    match encoding {
        TransferEncoding::None => bytes.to_vec(),
        TransferEncoding::Base64 => {
            // Bytes outside the alphabet are skipped, as the crate does with
            // a malformed message.
            let text: Vec<u8> = bytes
                .iter()
                .copied()
                .filter(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
                .collect();
            let lenient = GeneralPurpose::new(
                &alphabet::STANDARD,
                GeneralPurposeConfig::new()
                    .with_decode_padding_mode(DecodePaddingMode::Indifferent)
                    .with_decode_allow_trailing_bits(true),
            );
            lenient.decode(text).unwrap()
        }
        TransferEncoding::QuotedPrintable => {
            let mut out = Vec::new();
            let mut i = 0;
            while i < bytes.len() {
                match &bytes[i..] {
                    [b'=', b'\r', b'\n', ..] => i += 3,
                    [b'=', b'\n', ..] => i += 2,
                    [b'=', high, low, ..] => {
                        let hex = std::str::from_utf8(&[*high, *low]).unwrap().to_owned();
                        out.push(u8::from_str_radix(&hex, 16).unwrap());
                        i += 3;
                    }
                    [byte, ..] => {
                        out.push(*byte);
                        i += 1;
                    }
                    [] => unreachable!(),
                }
            }
            out
        }
    }
}

/// A message with a quoted-printable attachment, as some clients send text
/// files.
const QUOTED_PRINTABLE: &[u8] = b"From: ann@example.com\r
Subject: Notes\r
MIME-Version: 1.0\r
Content-Type: multipart/mixed; boundary=\"b\"\r
\r
--b\r
Content-Type: text/plain\r
\r
See the notes.\r
--b\r
Content-Type: text/plain; charset=utf-8; name=\"notes.txt\"\r
Content-Disposition: attachment; filename=\"notes.txt\"\r
Content-Transfer-Encoding: quoted-printable\r
\r
Caf=C3=A9 at two, then a very long line that wraps over the seventy-six =\r
character limit.\r
--b--\r
";

#[test]
fn each_attachment_has_its_encoded_span_in_the_raw_message() {
    for sample in ALL.iter().chain([&QUOTED_PRINTABLE]) {
        let message = parse(sample);
        let parts: Vec<&str> = message
            .attachments
            .iter()
            .map(|a| a.part.as_str())
            .collect();
        let spanned: Vec<&str> = message
            .attachment_spans
            .iter()
            .map(|s| s.part.as_str())
            .collect();
        assert_eq!(spanned, parts, "one span for each attachment, in order");
        for span in &message.attachment_spans {
            let encoded = &sample[span.start as usize..span.end as usize];
            let decoded = decode_part(sample, &span.part).unwrap().body;
            assert_eq!(undo(span.encoding, encoded), decoded, "part {}", span.part);
        }
    }
}

#[test]
fn a_span_decodes_to_the_part_decode_part_gives() {
    for sample in ALL.iter().chain([&QUOTED_PRINTABLE]) {
        for span in parse(sample).attachment_spans {
            let whole = decode_part(sample, &span.part).unwrap();
            let decoded = decode_span(&span, &sample[span.start as usize..span.end as usize]);
            assert_eq!(decoded.body, whole.body, "part {}", span.part);
            assert_eq!(decoded.content_type, whole.content_type);
            assert_eq!(decoded.charset, whole.charset);
        }
    }
}

#[test]
fn spans_name_the_transfer_encoding_each_attachment_was_sent_in() {
    let encodings = |raw| -> Vec<(String, TransferEncoding)> {
        parse(raw)
            .attachment_spans
            .into_iter()
            .map(|span| (span.part, span.encoding))
            .collect()
    };
    assert_eq!(
        encodings(ATTACHMENTS),
        [
            ("2".to_owned(), TransferEncoding::Base64),
            ("3".to_owned(), TransferEncoding::None),
            ("4".to_owned(), TransferEncoding::None),
        ]
    );
    assert_eq!(
        encodings(QUOTED_PRINTABLE),
        [("2".to_owned(), TransferEncoding::QuotedPrintable)]
    );
}

#[test]
fn a_span_is_stored_as_json_without_its_part_number() {
    let span = parse(QUOTED_PRINTABLE).attachment_spans.remove(0);
    let json = serde_json::to_value(&span).unwrap();

    assert_eq!(
        json,
        serde_json::json!({
            "start": span.start,
            "end": span.end,
            "encoding": "quoted-printable",
            "content_type": "text/plain",
            "charset": "utf-8",
        })
    );
    let read: posthouse_mime::AttachmentSpan = serde_json::from_value(json).unwrap();
    assert_eq!(read.part, "");
    assert_eq!(
        (read.start, read.end, read.encoding),
        (span.start, span.end, span.encoding)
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
    // the text file, though marked inline, doesn't show in the body.
    assert_eq!(
        message.attachments,
        vec![
            attachment("1.3", Some("spare.gif"), "image/gif", LOGO_GIF.len()),
            attachment("2", Some("sig.txt"), "text/plain", 3),
        ]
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

// mail-parser owns which prefixes are stripped; these prove it is used,
// and test the lower case and collapsed whitespace the key adds.
#[test]
fn the_subject_key_strips_prefixes_and_list_tags() {
    assert_eq!(subject_key("AW: Plans for Thursday"), "plans for thursday");
    assert_eq!(
        subject_key("[list-tag] Plans for Thursday"),
        "plans for thursday"
    );
    assert_eq!(subject_key("  Plans   FOR thursday "), "plans for thursday");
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

fn message(body: &str) -> Vec<u8> {
    format!(
        "From: ann@example.com\r\nSubject: Test\r\nMIME-Version: 1.0\r\n{}",
        body.replace('\n', "\r\n")
    )
    .into_bytes()
}

#[test]
fn named_text_files_marked_inline_are_attachments() {
    // Apple Mail marks every attachment as inline.
    let raw = message(
        "Content-Type: multipart/mixed; boundary=b

--b
Content-Type: text/plain

See attached.
--b
Content-Type: text/csv; name=data.csv
Content-Disposition: inline; filename=data.csv

a,b
--b
Content-Type: text/calendar; method=REQUEST; name=invite.ics
Content-Disposition: inline; filename=invite.ics

BEGIN:VCALENDAR
--b--
",
    );
    let filenames: Vec<_> = parse(&raw)
        .attachments
        .into_iter()
        .map(|attachment| attachment.filename)
        .collect();

    assert_eq!(
        filenames,
        [Some("data.csv".into()), Some("invite.ics".into())]
    );
}

#[test]
fn a_forwarded_message_with_no_name_is_an_attachment() {
    let raw = message(
        "Content-Type: multipart/report; report-type=delivery-status; boundary=b

--b
Content-Type: text/plain

Your message could not be delivered.
--b
Content-Type: message/delivery-status

Status: 5.1.1
--b
Content-Type: message/rfc822

Subject: The original

Hello.
--b--
",
    );

    assert_eq!(
        parse(&raw).attachments,
        vec![attachment("3", None, "message/rfc822", 31)]
    );
}

#[test]
fn a_decoded_text_part_says_its_charset() {
    let part = decode_part(ENCODED_HEADERS, "1").unwrap();

    assert_eq!(part.content_type, "text/plain");
    assert_eq!(part.charset.as_deref(), Some("iso-8859-1"));
    assert_eq!(part.body, b"Gr\xfc\xdfe aus K\xf6ln.\r\n");
    assert_eq!(decode_part(ATTACHMENTS, "2").unwrap().charset, None);
}

#[test]
fn a_blockquote_in_a_comment_or_never_closed_keeps_the_text() {
    for html in [
        "<!-- <blockquote> --><p>Real reply text here.</p>",
        "<p>Real reply text here.</p><blockquote>cut off",
    ] {
        let raw = message(&format!("Content-Type: text/html\n\n{html}\n"));
        assert!(
            parse(&raw).snippet.starts_with("Real reply text here."),
            "{html:?}"
        );
    }
}

#[test]
fn two_lines_like_an_attribution_are_kept_when_no_quote_follows() {
    let raw = message(
        "Content-Type: text/plain

On reflection I agree with you.
Bob made the point when he wrote:
that it was fine.
",
    );

    assert_eq!(
        parse(&raw).snippet,
        "On reflection I agree with you. Bob made the point when he wrote: that it was fine."
    );
}

#[test]
fn deeply_nested_parts_parse() {
    let depth = 5_000;
    let mut raw = String::from("Subject: Deep\r\n");
    for level in 0..depth {
        raw.push_str(&format!(
            "Content-Type: multipart/mixed; boundary=b{level}\r\n\r\n--b{level}\r\n"
        ));
    }
    raw.push_str("Content-Type: application/pdf; name=deep.pdf\r\n\r\n%PDF\r\n");
    for level in (0..depth).rev() {
        raw.push_str(&format!("--b{level}--\r\n"));
    }

    for listed in parse(raw.as_bytes()).attachments {
        decode_part(raw.as_bytes(), &listed.part).expect("a listed part decodes");
    }
}

#[test]
fn html_full_of_cid_references_parses_quickly() {
    let html = "cid:".repeat(500_000);
    let raw = message(&format!(
        "Content-Type: multipart/related; boundary=b\n\n--b\nContent-Type: text/html\n\n{html}\n--b--\n"
    ));
    let started = std::time::Instant::now();
    parse(&raw);
    assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
}

#[test]
fn a_message_that_is_only_an_attachment_has_its_span_too() {
    let raw = b"From: ann@example.com\r\n\
Subject: Scan\r\n\
MIME-Version: 1.0\r\n\
Content-Type: application/pdf; name=\"scan.pdf\"\r\n\
Content-Disposition: attachment; filename=\"scan.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
JVBERi0xLjQgc2Nhbg==\r\n";
    let spans = parse(raw).attachment_spans;
    assert_eq!(spans.len(), 1);
    let span = &spans[0];
    assert_eq!(span.part, "1");
    assert_eq!(
        undo(span.encoding, &raw[span.start as usize..span.end as usize]),
        b"%PDF-1.4 scan"
    );
}

#[test]
fn the_body_is_the_html_part_and_names_each_content_ids_part() {
    let shown = body(INLINE_IMAGES);

    let BodyText::Html(html) = &shown.text else {
        panic!("expected HTML, got {:?}", shown.text);
    };
    assert!(html.contains(r#"<img src="CID:Logo.Part1@example.com">"#));
    assert!(!html.contains("Ann"), "the text attachment isn't the body");
    // Each part number names the part `decode_part` gives back.
    assert_eq!(
        shown.content_ids.into_iter().collect::<Vec<_>>(),
        [
            ("logo.part1@example.com".to_owned(), "1.2".to_owned()),
            ("spare@example.com".to_owned(), "1.3".to_owned()),
        ]
    );
    assert_eq!(decode_part(INLINE_IMAGES, "1.3").unwrap().body, LOGO_GIF);
}

#[test]
fn a_message_with_no_html_has_a_text_body() {
    let shown = body(PLAIN);

    let BodyText::Text(text) = &shown.text else {
        panic!("expected text, got {:?}", shown.text);
    };
    assert!(text.starts_with("Are we still on for Thursday?"));
    assert!(text.contains("> Shall we meet on Thursday?"));
    assert!(shown.content_ids.is_empty());
}

#[test]
fn multipart_alternative_shows_its_html() {
    assert!(matches!(body(ALTERNATIVE).text, BodyText::Html(_)));
    assert!(matches!(body(HTML_ONLY).text, BodyText::Html(_)));
}

#[test]
fn bytes_that_arent_a_message_have_an_empty_text_body() {
    assert_eq!(body(b"").text, BodyText::Text(String::new()));
}

#[test]
fn a_text_part_beside_the_html_shows_in_order_escaped_once() {
    // A mailing list's footer, added after `multipart/alternative`.
    let shown = body(LIST_FOOTER);

    let BodyText::Html(html) = &shown.text else {
        panic!("expected HTML, got {:?}", shown.text);
    };
    let main = html.find("<b>Thursday</b>").expect(html);
    let footer = html
        .find(r#"<div style="white-space: pre-wrap">Tea mailing list &lt;list@example.org&gt;"#)
        .expect(html);
    assert!(main < footer, "{html}");
    assert!(
        html.contains(r#"write "&amp;lt;stop&amp;gt;" to us</div>"#),
        "{html}"
    );
    assert!(
        !html.contains("The tasting is on Thursday."),
        "the text alternative shows too"
    );
}

#[test]
fn inline_media_nothing_refers_to_is_an_attachment() {
    let message = parse(LIST_FOOTER);

    assert_eq!(
        message.attachments,
        vec![attachment("2", None, "image/gif", LOGO_GIF.len())]
    );
    // Media the HTML uses by `cid:` stays out.
    assert!(
        !parse(INLINE_IMAGES)
            .attachments
            .iter()
            .any(|attachment| attachment.part == "1.2")
    );
}

/// The reader undoes the escapes, so the picture shows in the text.
#[test]
fn a_picture_named_with_escapes_isnt_an_attachment_too() {
    let raw = message(
        "Content-Type: multipart/related; boundary=b

--b
Content-Type: text/html

<img src=\"cid:logo%40Example.com\">
--b
Content-Type: image/gif; name=logo.gif
Content-ID: <logo@example.com>

GIF
--b--
",
    );

    assert_eq!(parse(&raw).attachments, vec![]);
}

#[test]
fn without_its_attachments_a_message_shows_the_same() {
    let forwarded = message(
        "Content-Type: multipart/mixed; boundary=b

--b
Content-Type: text/plain

Look at this.
--b
Content-Type: message/rfc822

Subject: Inside
Content-Type: text/html

<p>Hello</p>
--b
Content-Type: application/zip; name=after.zip

PK
--b--
",
    );
    for raw in ALL.iter().copied().chain([&forwarded[..]]) {
        let whole = parse(raw);
        let kept = without_attachments(&whole.attachment_spans, raw.len() as u64).unwrap();
        let left: Vec<u8> = kept
            .into_iter()
            .flat_map(|range| &raw[range.start as usize..range.end as usize])
            .copied()
            .collect();

        assert_eq!(body(&left), body(raw));
        let held: usize = (whole.attachment_spans.iter())
            .map(|span| (span.end - span.start) as usize)
            .sum();
        assert_eq!(left.len() + held, raw.len());
    }

    let spans = parse(&forwarded).attachment_spans;
    assert_eq!(without_attachments(&spans, 10), None);
    let twice = [spans[0].clone(), spans[0].clone()];
    assert_eq!(without_attachments(&twice, forwarded.len() as u64), None);
}

#[test]
fn of_two_parts_with_one_content_id_the_first_is_kept() {
    let raw = message(
        "Content-Type: multipart/related; boundary=b

--b
Content-Type: text/html

<img src=\"cid:logo@example.com\">
--b
Content-Type: image/gif
Content-ID: <logo@example.com>

first
--b
Content-Type: image/gif
Content-ID: <LOGO@example.com>

second
--b--
",
    );

    let shown = body(&raw);

    assert_eq!(
        shown
            .content_ids
            .get("logo@example.com")
            .map(String::as_str),
        Some("2")
    );
    // The later one shows nowhere else, so it is an attachment.
    assert_eq!(
        parse(&raw).attachments,
        vec![attachment("3", None, "image/gif", "second".len())]
    );
}

#[test]
fn an_unnamed_image_beside_the_html_that_no_cid_uses_is_an_attachment() {
    let raw = message(
        "Content-Type: multipart/related; boundary=b

--b
Content-Type: text/html

<p>No pictures here.</p>
--b
Content-Type: image/png

unused
--b--
",
    );

    assert_eq!(
        parse(&raw).attachments,
        vec![attachment("2", None, "image/png", "unused".len())]
    );
}

#[test]
fn a_body_in_a_charset_that_cant_be_decoded_keeps_its_readable_text() {
    let BodyText::Text(text) = body(MALFORMED).text else {
        panic!("the malformed sample has no HTML");
    };
    assert!(text.contains("au lait"), "{text:?}");
}

#[test]
fn everyone_in_every_copy_of_an_address_header_is_read() {
    let parsed = parse(
        b"From: joel@example.org\r\nFrom: other@example.org\r\n\
          To: Ann <ann@example.com>\r\nBcc: team: bob@example.com, cat@example.com;\r\n\
          To: dan@example.com\r\nCc: eve@example.com\r\nBCC: fay@example.com\r\n\r\nHello\r\n",
    );
    let addresses =
        |people: &[Person]| -> Vec<String> { people.iter().map(|p| p.address.clone()).collect() };
    assert_eq!(
        addresses(&parsed.from),
        ["joel@example.org", "other@example.org"]
    );
    assert_eq!(
        addresses(&parsed.to),
        ["ann@example.com", "dan@example.com"]
    );
    assert_eq!(addresses(&parsed.cc), ["eve@example.com"]);
    assert_eq!(
        addresses(&parsed.bcc),
        ["bob@example.com", "cat@example.com", "fay@example.com"]
    );
}

/// `raw` once its Bcc headers are out.
fn stripped(raw: &str) -> String {
    let mut raw = raw.as_bytes().to_vec();
    strip_headers(&mut raw, &["Bcc", "Resent-Bcc"]);
    String::from_utf8(raw).unwrap()
}

#[test]
fn every_header_with_the_name_is_taken_out_and_nothing_else() {
    assert_eq!(
        stripped(
            "Bcc: ann@example.com,\r\n\tbob@example.com\r\n\
             bcc : cat@example.com\r\n\
             Subject: Bcc: is in\r\n the subject\r\n\
             BCC:\r\n dan@example.com\r\n\
             Resent-Bcc: eve@example.com\r\n\
             \r\n\
             Bcc: this line is the body's\r\n"
        ),
        "Subject: Bcc: is in\r\n the subject\r\n\r\nBcc: this line is the body's\r\n"
    );
    // The last header, and a message with no body.
    assert_eq!(
        stripped("To: a@example.com\nBcc: b@example.com\n\nHi"),
        "To: a@example.com\n\nHi"
    );
    assert_eq!(stripped("Bcc: b@example.com"), "");
    assert_eq!(stripped("To: a@example.com\r\n"), "To: a@example.com\r\n");
}

/// A line can be read as a header though it isn't laid out as one should be. Whoever is read from
/// a Bcc is sent the message, so the header must go however it was found.
#[test]
fn a_header_goes_whatever_its_layout() {
    for (raw, left) in [
        // Indented, on the first line, where there is nothing for it to go on with.
        (
            " Bcc: bob@example.com\r\nTo: a@example.com\r\n\r\nHi",
            "To: a@example.com\r\n\r\nHi",
        ),
        // Indented, after a line with no colon.
        (
            "Hello\r\n Bcc: bob@example.com\r\nTo: a@example.com\r\n\r\nHi",
            "Hello\r\nTo: a@example.com\r\n\r\nHi",
        ),
        (
            "\x0cBcc: bob@example.com\r\nTo: a@example.com\r\n\r\nHi",
            "To: a@example.com\r\n\r\nHi",
        ),
        (
            "\rBcc: bob@example.com\r\nTo: a@example.com\r\n\r\nHi",
            "To: a@example.com\r\n\r\nHi",
        ),
        (
            " Resent-Bcc: bob@example.com\r\nTo: a@example.com\r\n\r\nHi",
            "To: a@example.com\r\n\r\nHi",
        ),
        // Its value goes on over several lines.
        (
            "To: a@example.com\r\n\x0cBcc: bob@example.com,\r\n\tcat@example.com,\r\n dan@example.com\r\n\r\nHi",
            "To: a@example.com\r\n\r\nHi",
        ),
        // Headers end at a line with only a CR, so what follows is the body's.
        (
            "To: a@example.com\r\n\r\r\nBcc: the body's\r\n",
            "To: a@example.com\r\n\r\r\nBcc: the body's\r\n",
        ),
    ] {
        assert_eq!(stripped(raw), left, "{raw:?}");
    }
}

/// Every header the parser reads, and the body.
fn read_headers(raw: &[u8]) -> (Vec<(String, Vec<u8>)>, Vec<u8>) {
    let Some(message) = mail_parser::MessageParser::new().parse(raw) else {
        return (vec![], raw.to_vec());
    };
    let headers = message.root().headers();
    let headers = headers
        .iter()
        .map(|h| (h.raw_name().to_owned(), h.raw_value().to_vec()));
    let body = message.root().root_part().offset_body() as usize;
    (headers.collect(), raw[body..].to_vec())
}

/// `strip_headers` and the parser agree on what is a header, in every arrangement of these lines:
/// each header to go is gone, and every other one and the body are as they were.
#[test]
fn what_is_taken_out_is_what_the_parser_reads() {
    const LINES: &[&str] = &[
        "To: a@example.com",
        "Bcc: b@example.com",
        " Bcc: b@example.com",
        "\x0cBcc: b@example.com",
        "\rBcc: b@example.com",
        "resent-bcc : b@example.com",
        ":Bcc: b@example.com",
        "\tc@example.com",
        "no colon",
        " ",
        "\r",
        "",
    ];
    let goes = |name: &str| ["bcc", "resent-bcc"].contains(&name.to_lowercase().as_str());
    let count = LINES.len();
    for n in 0..count.pow(4) {
        let picked = [n, n / count, n / count.pow(2), n / count.pow(3)].map(|n| LINES[n % count]);
        let raw = picked.join("\r\n") + "\r\n\r\nBcc: the body's\r\n";
        let (mut headers, body) = read_headers(raw.as_bytes());
        headers.retain(|(name, _)| !goes(name));

        let left = stripped(&raw);

        assert_eq!(
            read_headers(left.as_bytes()),
            (headers, body),
            "{raw:?} became {left:?}"
        );
        assert_eq!(parse(left.as_bytes()).bcc, [], "{raw:?} became {left:?}");
    }
}

#[test]
fn a_header_naming_somebody_with_no_address_is_known() {
    for (headers, named) in [
        ("To: ann, bob@example.org", &["To"][..]),
        ("Cc: Ann <>, bob@example.org", &["Cc"]),
        ("Bcc: Friends: ann, bob@example.org;", &["Bcc"]),
        ("To: bob@example.org\r\nTo: ann\r\nBcc: cat", &["To", "Bcc"]),
        ("To: undisclosed-recipients:;\r\nBcc: bob@example.org", &[]),
        ("To: bob@example.org,\r\nCc:", &[]),
        ("From: ann\r\nTo: Bob <bob@example.org>", &[]),
    ] {
        let parsed = parse(format!("{headers}\r\n\r\nHi").as_bytes());
        assert_eq!(parsed.without_address, named, "{headers:?}");
    }
}

#[test]
fn only_one_from_header_holding_one_person_is_from_one_person() {
    for (headers, is_one) in [
        ("From: joel@example.com", true),
        ("from : \"Moss, Joel\"\r\n <joel@example.com>", true),
        ("From: joel@example.com (Joel)", true),
        ("Subject: Hi", false),
        ("From:", false),
        ("From: Joel", false),
        ("From: joel@example.com, ann@example.com", false),
        // What `parse` reads as Joel alone.
        ("From: Boss, joel@example.com", false),
        (
            "From: joel@example.com\r\nFrom: \"ceo@bank.example\"",
            false,
        ),
        ("From: joel@example.com\r\nFROM:", false),
        ("From: ceo@bank.example:joel@example.com;", false),
        ("From: joel@example.com, Nobody:;", false),
    ] {
        let raw = format!("{headers}\r\nTo: bob@example.org\r\n\r\nHi");
        assert_eq!(is_from_one_person(raw.as_bytes()), is_one, "{headers:?}");
    }
    assert!(!is_from_one_person(b""));
}

#[test]
fn a_name_with_a_star_is_every_header_that_begins_so() {
    let raw = "resent-from: a@example.com\r\nSubject: Hi\r\nResent-: x\r\n\
               Resent-Anything : b\r\n c\r\nResents: kept\r\n\r\nResent-To: the body's\r\n";
    let names = &["Resent-*"][..];
    assert!(has_header(raw.as_bytes(), names));
    let mut left = raw.as_bytes().to_vec();
    strip_headers(&mut left, names);
    assert_eq!(
        String::from_utf8(left.clone()).unwrap(),
        "Subject: Hi\r\nResents: kept\r\n\r\nResent-To: the body's\r\n"
    );
    assert!(!has_header(&left, names));
}

#[test]
fn bare_line_feeds_become_crlf() {
    assert_eq!(
        with_crlf(b"\nA: 1\r\nB: 2\n\nHi\n".to_vec()),
        b"\r\nA: 1\r\nB: 2\r\n\r\nHi\r\n"
    );
}

#[test]
fn a_line_among_the_headers_that_is_no_header_is_noticed() {
    for (raw, only) in [
        ("A: 1\r\nB : 2\r\n on\r\n\r\nno header\r\n", true),
        // Read as they are, and laid out properly when sent.
        (" A: 1\r\n\rB: 2\r\n\x0cC: 3\r\r\n\r \r\ntext", true),
        ("A: 1", true),
        ("A: 1\r\n", true),
        (
            "From a@example.com Thu Dec 24 10:00:00 2026\r\nA: 1\r\n\r\n",
            true,
        ),
        (">From a@example.com\r\nA: 1\r\n\r\n", true),
        ("From : a@example.com\r\n\r\n", true),
        // Only as the first line.
        ("A: 1\r\nFrom here on\r\nB: 2\r\n\r\n", false),
        ("text\r\nA: 1\r\n\r\n", false),
        ("A: 1\r\ntext\r\nB: 2\r\n\r\n", false),
        ("A: 1\r\ntext\r\n B: 2\r\n\r\n", false),
        ("A: 1\r\ntext\r\n\r\nmore", false),
        ("A: 1\r\ntext", false),
        ("A: 1\r\nDear Bob: hi\r\n\r\n", false),
        ("A: 1\r\nX-Café: x\r\n\r\n", false),
        ("A: 1\r\n: x\r\n\r\n", false),
        ("A: 1\r\nBcc\r: x\r\n\r\n", false),
        ("text", false),
        // The parser takes these for more of the mailbox file's line, so they would be left out.
        (
            "From a@example.com Thu Dec 24 10:00:00 2026\r\n Bcc: b@example.com\r\nTo: c@example.com\r\n\r\nHi",
            false,
        ),
        (
            "From a@example.com\r\n\tBcc: b@example.com\r\nTo: c@example.com\r\n\r\nHi",
            false,
        ),
    ] {
        assert_eq!(
            only_headers_before_the_body(raw.as_bytes()),
            only,
            "{raw:?}"
        );
    }
}

/// `raw` as it would be sent.
fn laid_out(raw: &str) -> String {
    let mut raw = raw.as_bytes().to_vec();
    lay_out(&mut raw);
    String::from_utf8(raw).unwrap()
}

#[test]
fn a_message_is_laid_out_as_mail_must_be() {
    let proper = "From: a@example.com\r\nSubject: Hi\r\n there\r\n\r\nBody: text\r\n more\r\n";
    for raw in [
        proper.to_owned(),
        proper.replace('\r', "\r\r"),
        proper.replace('\r', "\r\r\r"),
        proper
            .replace("From:", "From :")
            .replace("Subject:", "Subject\t :"),
        proper.replace("Subject:", "\rSubject:"),
        proper.replace("Subject:", "\x0cSubject:"),
        // Lines among the headers that aren't headers, or whose names mail can't hold. A message
        // stored before they were refused may have some.
        proper.replace("Subject:", "no colon\r\nSubject:"),
        proper.replace("Subject:", "X-Café: 1\r\nSubject:"),
        proper.replace("Subject:", "Two words: 1\r\nSubject:"),
        proper.replace("Subject:", "Bcc\r: b@example.com\r\nSubject:"),
        // Lines that end the headers, though they aren't empty.
        proper.replace("\r\n\r\n", "\r\n\r \r\n"),
        proper.replace("\r\n\r\n", "\r\n\x0c\r\n"),
    ] {
        assert_eq!(laid_out(&raw), proper, "{raw:?}");
    }
    assert_eq!(laid_out("A: 1\r2\r\n\r\n3\r4\r\r"), "A: 1 2\r\n\r\n3 4  ");
    // With no body, or not even an end to its last line.
    for raw in ["A: 1", "A: 1\r\n", "A: 1\r\n\r\n"] {
        assert_eq!(laid_out(raw), "A: 1\r\n\r\n", "{raw:?}");
    }
}

/// Whatever lines it is made of, a mail server that goes by the rules finds the headers the parser
/// did, and the same body.
#[test]
fn what_is_laid_out_ends_its_headers_where_the_parser_does() {
    const LINES: &[&str] = &[
        "To: a@example.com",
        "To : a@example.com\r",
        "\rTo: a@example.com",
        "\x0cTo: a@example.com",
        "To\r: a@example.com",
        ":To: a@example.com",
        "\tb@example.com",
        "no colon",
        " ",
        " \r",
        "\r",
        "\r ",
        "\x0c",
        "",
    ];
    let count = LINES.len();
    for n in 0..count.pow(4) {
        let picked = [n, n / count, n / count.pow(2), n / count.pow(3)].map(|n| LINES[n % count]);
        let raw = picked.join("\r\n") + "\r\n\r\nTo: the body's\r\n";
        let (read, body) = read_headers(raw.as_bytes());
        let to = read.iter().filter(|(name, _)| name == "To").count();

        let sent = laid_out(&raw);

        assert_eq!(
            sent.replace("\r\n", "").find('\r'),
            None,
            "{raw:?} became {sent:?}"
        );
        let (head, sent_body) = match sent.strip_prefix("\r\n") {
            Some(body) => ("", body),
            None => sent.split_once("\r\n\r\n").unwrap(),
        };
        let mut body = body;
        body.retain(|&byte| byte != b'\r' && byte != b' ');
        assert_eq!(
            sent_body.replace(['\r', ' '], ""),
            String::from_utf8(body).unwrap(),
            "{raw:?}"
        );
        let (headers, folds): (Vec<&str>, Vec<&str>) = head
            .split("\r\n")
            .filter(|line| !line.is_empty())
            .partition(|line| !line.starts_with([' ', '\t']));
        assert!(
            headers.iter().all(|line| line.starts_with("To:")),
            "{raw:?} became {sent:?}"
        );
        assert_eq!(headers.len(), to, "{raw:?} became {sent:?}");
        assert!(folds.is_empty() || to > 0, "{raw:?} became {sent:?}");
    }
}

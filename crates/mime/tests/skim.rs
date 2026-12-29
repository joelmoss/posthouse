//! Finding and decoding a part without the whole message in memory (docs/engine.md, "Attachments of
//! a Message").

use posthouse_mime::{Skim, SpanDecoder, decode_part, encode_lines, parse};

/// The part, had a piece at a time.
fn had(raw: &[u8], part: &str, pieces: usize) -> Option<Vec<u8>> {
    let mut skim = Skim::default();
    raw.chunks(pieces).for_each(|piece| skim.push(piece));
    let span = skim.finish().spans().remove(part)?;
    let mut decoder = SpanDecoder::new(span.encoding);
    let mut had = Vec::new();
    for piece in raw[span.start as usize..span.end as usize].chunks(pieces) {
        had.extend(decoder.push(piece));
    }
    had.extend(decoder.finish());
    Some(had)
}

/// A body of this many bytes, encoded in one of the ways that mail is.
fn some_body(random: &mut fastrand::Rng) -> (String, Vec<u8>) {
    let len = [0, 10, 5_000, 65_536, 200_000, 400_000][random.usize(..6)];
    let bytes =
        |random: &mut fastrand::Rng| -> Vec<u8> { (0..len).map(|_| random.u8(..)).collect() };
    match random.usize(..5) {
        0 => {
            let mut encoded = Vec::new();
            encode_lines(&bytes(random), &mut encoded);
            ("base64".into(), encoded)
        }
        1 => {
            let line = "=E9t=E9 and so on =\r\nto the next   \r\n--not a boundary\r\n";
            let lines = line.repeat(len / line.len() + 1);
            ("quoted-printable".into(), lines.into_bytes())
        }
        2 => {
            // As a dump of a database is.
            let line = "-- a comment\r\n\r\nINSERT INTO a VALUES (1);\r\n";
            (
                "7bit".into(),
                line.repeat(len / line.len() + 1).into_bytes(),
            )
        }
        // All one line.
        3 => ("8bit".into(), vec![b'x'; len]),
        _ => ("7bit".into(), b"\r\n".repeat(len / 2)),
    }
}

fn some_part(random: &mut fastrand::Rng, depth: usize, raw: &mut Vec<u8>) {
    if depth < 3 && random.usize(..3) == 0 {
        let boundary = format!(
            "{}{}",
            ["b", "=_\"", "x y"][depth].replace('"', ""),
            random.u32(..)
        );
        let kind = ["mixed", "related", "alternative"][random.usize(..3)];
        let head = format!("Content-Type: multipart/{kind};\r\n boundary=\"{boundary}\"\r\n\r\n");
        raw.extend_from_slice(head.as_bytes());
        for _ in 0..random.usize(1..4) {
            raw.extend_from_slice(format!("\r\n--{boundary}\r\n").as_bytes());
            some_part(random, depth + 1, raw);
        }
        raw.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        return;
    }
    if random.usize(..6) == 0 {
        raw.extend_from_slice(b"Content-Type: message/rfc822\r\n\r\nSubject: inside\r\n");
        return some_part(random, depth, raw);
    }
    let (encoding, body) = some_body(random);
    let kind = ["text/plain", "application/pdf", "image/png"][random.usize(..3)];
    let head =
        format!("Content-Type: {kind}; name=a\r\nContent-Transfer-Encoding: {encoding}\r\n\r\n");
    raw.extend_from_slice(head.as_bytes());
    raw.extend_from_slice(&body);
}

#[test]
fn every_part_is_found_and_decoded_as_it_is_all_at_once() {
    let mut large = 0;
    for seed in 0..150 {
        let mut random = fastrand::Rng::with_seed(seed);
        let mut raw = b"Subject: Files\r\n".to_vec();
        some_part(&mut random, 0, &mut raw);
        let pieces = [1000, 4096, 65_536, usize::MAX][random.usize(..4)];
        for attachment in parse(&raw).attachments {
            let expected = decode_part(&raw, &attachment.part).unwrap().body;
            large += usize::from(expected.len() > 100_000);
            let had = had(&raw, &attachment.part, pieces).unwrap();
            assert!(had == expected, "seed {seed}, part {}", attachment.part);
        }
    }
    assert!(large > 50, "{large} were large");
}

#[test]
fn what_is_kept_is_small_however_long_the_parts_are() {
    let mut raw = b"Content-Type: multipart/mixed; boundary=b\r\n\r\n".to_vec();
    for body in [
        "QUJD\r\n".repeat(500_000),
        "x".repeat(3_000_000),
        "-- a\r\n\r\n".repeat(300_000),
    ] {
        raw.extend_from_slice(b"--b\r\nContent-Type: application/x-a\r\n\r\n");
        raw.extend_from_slice(body.as_bytes());
        raw.extend_from_slice(b"\r\n");
    }
    raw.extend_from_slice(b"--b--\r\n");
    let mut skim = Skim::default();
    raw.chunks(65_536).for_each(|piece| skim.push(piece));
    let skimmed = skim.finish();
    assert!(skimmed.kept_len() < 300_000, "{}", skimmed.kept_len());
    assert_eq!(skimmed.spans().len(), 3);
}

/// Each multipart parts its parts by another line, and some of those begin with others.
#[test]
fn many_parts_take_no_time() {
    let mut raw = b"Content-Type: multipart/mixed; boundary=outer\r\n\r\n".to_vec();
    let count = 100_000;
    for at in 0..count {
        let boundary = format!("{}x{at}", ["", "a", "ab"][at % 3]);
        let part = format!(
            "--outer\r\nContent-Type: multipart/mixed; boundary={boundary}\r\n\r\n\
             --{boundary}\r\nContent-Type: application/pdf\r\n\r\n{at}\r\n--{boundary}--\r\n"
        );
        raw.extend_from_slice(part.as_bytes());
    }
    raw.extend_from_slice(b"--outer--\r\n");
    let began = std::time::Instant::now();
    let mut skim = Skim::default();
    raw.chunks(65_536).for_each(|piece| skim.push(piece));
    let skimmed = skim.finish();
    // The parser stops at 10,000 parts.
    let spans = skimmed.spans();
    for at in 0..4989 {
        let number = format!("{}.1", at + 1);
        let span = spans
            .get(&number)
            .unwrap_or_else(|| panic!("no part {number}"));
        let holds = &raw[span.start as usize..span.end as usize];
        assert_eq!(holds, at.to_string().as_bytes());
    }
    let took = began.elapsed();
    assert!(took.as_secs() < 20, "it took {took:?}");
}

/// The lines that end headers, and the longest that part two parts, as the parser reads them.
#[test]
fn a_part_within_is_found_whatever_ends_its_headers_and_however_long_its_line_is() {
    let long = "z".repeat(5000);
    for (end, boundary) in [
        ("\r\n", "in"),
        ("\r\r\n", "in"),
        ("\x0c\r\n", "in"),
        ("\n", "in"),
        ("\r\n", &*long),
    ] {
        let raw = format!(
            "Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n{end}\
             --{boundary}\r\nContent-Type: text/plain\r\n\r\nThe text\r\n\
             --{boundary}{}\r\nContent-Type: application/pdf; name=a\r\n\r\n{}\r\n\
             --{boundary}--\r\n",
            " ".repeat(5000),
            "%PDF".repeat(100_000)
        );
        let raw = raw.as_bytes();
        for part in ["1", "2"] {
            let expected = decode_part(raw, part).unwrap().body;
            for pieces in [1000, 4096, usize::MAX] {
                assert!(
                    had(raw, part, pieces).as_ref() == Some(&expected),
                    "{end:?} {part}"
                );
            }
        }
    }
}

//! Building a draft's raw message and reading it back (docs/engine.md, "Drafts").

use posthouse_mime::{
    BodyText, Draft, DraftFile, LINE_BYTES, LINE_LEN, Person, body, build_draft, decode_part,
    encode_lines, encoded_len, frame_draft, is_from_one_person, largest_file, lay_out, list_people,
    parse, read_draft, read_draft_and_files, strip_headers, with_crlf,
};

fn draft() -> Draft {
    Draft {
        from: "joel@example.com".into(),
        to: "Ada Lovelace <ada@example.org>".into(),
        cc: String::new(),
        bcc: String::new(),
        subject: "Lunch".into(),
        text: "Are we still on?".into(),
        date: 1_798_000_000,
        message_id: "1f0c@example.com".into(),
        ..Draft::default()
    }
}

fn text(raw: &[u8]) -> &str {
    std::str::from_utf8(raw).unwrap()
}

/// What no mail server on the way has a reason to change.
fn assert_travels_unchanged(raw: &[u8]) {
    let message = text(raw);
    assert!(message.is_ascii());
    assert!(message.ends_with("\r\n"));
    for line in message.strip_suffix("\r\n").unwrap().split("\r\n") {
        // A type longer than that can't be parted.
        let is_long = line.starts_with("Content-Type: application/vnd.");
        let most = if is_long { 998 } else { 78 };
        assert!(line.len() <= most, "{} characters: {line}", line.len());
        assert!(!line.contains(['\r', '\n', '\0']), "{line:?}");
        assert!(!line.ends_with([' ', '\t']), "{line:?}");
        assert!(
            !line.starts_with("From ") && !line.starts_with('.'),
            "{line:?}"
        );
        assert!(line.bytes().all(|b| b == b'\t' || (32..127).contains(&b)));
    }
    // What the server does to a message before it signs it.
    let mut laid_out = with_crlf(raw.to_vec());
    lay_out(&mut laid_out);
    assert_eq!(text(&laid_out), message);
}

fn assert_comes_back(draft: &Draft) {
    let raw = build_draft(draft);
    assert_travels_unchanged(&raw);
    assert_eq!(read_draft(&raw).as_ref(), Some(draft), "{}", text(&raw));
}

#[test]
fn a_plain_message_is_readable_as_it_is() {
    let expected = "Date: Wed, 23 Dec 2026 04:26:40 +0000\r\n\
        From: joel@example.com\r\n\
        To: Ada Lovelace <ada@example.org>\r\n\
        Subject: Lunch\r\n\
        Message-ID: <1f0c@example.com>\r\n\
        MIME-Version: 1.0\r\n\
        Content-Type: text/plain; charset=utf-8\r\n\
        Content-Transfer-Encoding: 7bit\r\n\r\n\
        Are we still on?\r\n";
    assert_eq!(text(&build_draft(&draft())), expected);
    assert_comes_back(&draft());
}

/// Whatever the name, it is one person's, at the address it was given with.
#[test]
fn a_sender_with_any_name_is_one_person_who_comes_back_the_same() {
    let long = "長".repeat(64);
    let faces = "👩‍🚀".repeat(21);
    for name in [
        "Zoë \"Zed\" O'Neil, Ltd",
        "山田 太郎",
        "زوي",
        "Joel Moss",
        "Smith, John",
        "Dr. A (B) [C]; D: E",
        "a\\b\"c",
        "\"Zed\"",
        "'Zed'",
        "<Zed>",
        "=?utf-8?B?eA==?=",
        "undisclosed: ;",
        "🦊",
        &"\"".repeat(30),
        &"x".repeat(64),
        &long,
        &faces,
    ] {
        let person = Person {
            name: Some(name.to_owned()),
            address: "joel@example.com".into(),
        };
        let from = list_people(std::slice::from_ref(&person));
        let draft = Draft { from, ..draft() };
        assert_comes_back(&draft);
        let raw = build_draft(&draft);
        assert!(is_from_one_person(&raw), "{}", text(&raw));
        assert_eq!(parse(&raw).from, [person], "{}", text(&raw));
    }
}

#[test]
fn any_text_travels_unchanged_and_comes_back_the_same() {
    let long = "word ".repeat(400);
    let texts = [
        "",
        "\n",
        "one\n\n\nfour\n",
        "Trailing spaces   \nand a tab\t\n ",
        "From here on\n.\n..\n.hidden\nFrom ",
        "1 + 1 = 2, =3D, =?utf-8?B?eA==?=",
        "Café, naïve, Zoë — “quoted” 🎉",
        "日本語の本文です。長い文章も、途中で文字が壊れないこと。",
        &"日本語の長い一行".repeat(60),
        &"👩‍👩‍👧‍👦é".repeat(90),
        &long,
        &"x".repeat(5000),
        &". From ".repeat(200),
        &"é".repeat(77),
        "form\u{c}feed and \u{7f}",
    ];
    for text in texts {
        assert_comes_back(&Draft {
            text: text.into(),
            ..draft()
        });
        let subject = text.replace(|c: char| c.is_control(), " ");
        let subject = subject.trim();
        assert_comes_back(&Draft {
            subject: subject.into(),
            ..draft()
        });
    }
}

#[test]
fn spaces_in_a_subject_are_kept() {
    for subject in [
        "a  b",
        "Re: [list]   three",
        &format!("{} end", "ab ".repeat(60)),
    ] {
        assert_comes_back(&Draft {
            subject: subject.into(),
            ..draft()
        });
    }
}

#[test]
fn every_line_ending_typed_or_pasted_is_one() {
    let raw = build_draft(&Draft {
        text: "a\r\nb\rc\u{2028}d\u{2029}e\0".into(),
        ..draft()
    });
    assert_travels_unchanged(&raw);
    assert_eq!(read_draft(&raw).unwrap().text, "a\nb\nc\nd\ne");
}

#[test]
fn recipients_come_back_finished_or_not() {
    let to = "ada@example.org, Zoë Ångström <zoe@example.org>, \"Moss, Joel\" <joel@example.com>, \
              \"a \\\"b\\\" c\" <q@example.org>, ann, half@, 日本 太郎 <taro@example.jp>, \
              jörg@example.org, Ann <ann";
    let many: Vec<String> = (0..300).map(|n| format!("person{n}@example.org")).collect();
    assert_comes_back(&Draft {
        to: to.into(),
        cc: many.join(", "),
        bcc: "Secret Person <secret@example.org>, bob".into(),
        ..draft()
    });
    let raw = build_draft(&Draft {
        to: to.into(),
        ..draft()
    });
    let addresses: Vec<String> = parse(&raw).to.into_iter().map(|p| p.address).collect();
    let finished = [
        "ada@example.org",
        "zoe@example.org",
        "joel@example.com",
        "q@example.org",
    ];
    assert_eq!(addresses[..4], finished);
    assert_eq!(addresses[4..], ["taro@example.jp"], "and nobody else");
}

#[test]
fn commas_semicolons_and_line_breaks_part_recipients() {
    let raw = build_draft(&Draft {
        to: "a@example.org;b@example.org\nc@example.org,, ; \"open d@example.org, e@example.org"
            .into(),
        ..draft()
    });
    assert_eq!(
        read_draft(&raw).unwrap().to,
        "a@example.org, b@example.org, c@example.org, \"open d@example.org, e@example.org"
    );
}

#[test]
fn nothing_pasted_makes_a_new_header() {
    let evil = "x\r\nBcc: spy@example.org\r\n\r\nbody";
    for end in ["\r\n", "\n", "\r", "\u{2028}", "\u{85}", "\0"] {
        let evil = evil.replace("\r\n", end);
        let raw = build_draft(&Draft {
            from: format!("joel@example.com{evil}"),
            to: format!("Ada{evil} <ada@example.org>"),
            cc: format!("\"Ada{evil}\" <ada@example.org{evil}>"),
            bcc: String::new(),
            subject: evil.clone(),
            message_id: format!("id{evil}@example.com"),
            ..draft()
        });
        assert_travels_unchanged(&raw);
        let message = text(&raw);
        let (head, body) = message.split_once("\r\n\r\n").unwrap();
        assert_eq!(body, "Are we still on?\r\n");
        for line in head.split("\r\n") {
            assert!(!line.to_lowercase().starts_with("bcc"), "{end:?}: {head}");
        }
        assert!(parse(&raw).bcc.is_empty());
    }
}

#[test]
fn the_same_draft_gives_the_same_bytes_and_bcc_can_be_taken_out() {
    let draft = Draft {
        bcc: "secret@example.org".into(),
        ..draft()
    };
    let mut raw = build_draft(&draft);
    assert_eq!(raw, build_draft(&draft.clone()));
    strip_headers(&mut raw, &["Bcc"]);
    assert!(!text(&raw).contains("secret"));
    assert_travels_unchanged(&raw);
}

fn file(name: &str, content_type: &str, holds: &[u8]) -> DraftFile {
    DraftFile {
        name: name.into(),
        content_type: content_type.into(),
        size: holds.len() as u64,
    }
}

/// The raw message, once it has been seen to travel unchanged and to come back as it was.
fn build_with(draft: &Draft, files: &[(&str, &str, &[u8])]) -> Vec<u8> {
    let named: Vec<DraftFile> = files
        .iter()
        .map(|(n, t, holds)| file(n, t, holds))
        .collect();
    let holds: Vec<&[u8]> = files.iter().map(|(.., holds)| *holds).collect();
    let frame = frame_draft(draft, &named);
    let raw = frame.fill(&holds);
    assert_travels_unchanged(&raw);
    let encoded: u64 = named.iter().map(|file| encoded_len(file.size)).sum();
    assert_eq!(raw.len() as u64, frame.bytes.len() as u64 + encoded);

    let (read, found) = read_draft_and_files(&raw).unwrap();
    assert_eq!(read, *draft);
    let back: Vec<DraftFile> = found.iter().map(|found| found.file.clone()).collect();
    assert_eq!(back, named);
    for (found, holds) in found.iter().zip(&holds) {
        assert!(found.decode(&raw) == **holds, "{:?}", found.file);
    }
    // The same draft gives the same bytes, once it has been read too.
    assert!(frame_draft(&read, &back) == frame);

    // The frame says all but the sizes.
    let (whole, alone) = (parse(&raw), parse(&frame.bytes));
    assert_eq!(
        whole.attachments.len(),
        files.len(),
        "{}",
        text(&frame.bytes)
    );
    for (at, (whole, alone)) in whole.attachments.iter().zip(&alone.attachments).enumerate() {
        assert_eq!(whole.part, (at + 2).to_string());
        assert_eq!(whole.filename.as_deref(), Some(files[at].0));
        assert_eq!(whole.size, files[at].2.len() as i64);
        assert_eq!(
            (&whole.part, &whole.content_type),
            (&alone.part, &alone.content_type)
        );
        assert_eq!(whole.filename, alone.filename);
        let part = decode_part(&raw, &whole.part).unwrap();
        assert!(part.body == files[at].2);
    }
    assert_eq!(
        (&whole.subject, &whole.snippet),
        (&alone.subject, &alone.snippet)
    );
    assert_eq!(read_draft_and_files(&frame.bytes).unwrap().0, *draft);
    raw
}

#[test]
fn files_go_after_the_text_and_come_back() {
    let raw = build_with(&draft(), &[("Notes.txt", "text/plain", b"Hello\nthere\n")]);
    let expected = "Date: Wed, 23 Dec 2026 04:26:40 +0000\r\n\
        From: joel@example.com\r\n\
        To: Ada Lovelace <ada@example.org>\r\n\
        Subject: Lunch\r\n\
        Message-ID: <1f0c@example.com>\r\n\
        MIME-Version: 1.0\r\n\
        Content-Type: multipart/mixed; boundary=\"=_1f0cexamplecom\"\r\n\r\n\
        --=_1f0cexamplecom\r\n\
        Content-Type: text/plain; charset=utf-8\r\n\
        Content-Transfer-Encoding: 7bit\r\n\r\n\
        Are we still on?\r\n\r\n\
        --=_1f0cexamplecom\r\n\
        Content-Type: text/plain\r\n\
        Content-Transfer-Encoding: base64\r\n\
        Content-Disposition: attachment; filename=\"Notes.txt\"\r\n\r\n\
        SGVsbG8KdGhlcmUK\r\n\r\n\
        --=_1f0cexamplecom--\r\n";
    assert_eq!(text(&raw), expected);
    // What reads it as mail shows only what was typed.
    let BodyText::Text(shown) = body(&raw).text else {
        panic!("it has HTML");
    };
    assert_eq!(shown.trim_end(), "Are we still on?");
}

#[test]
fn a_draft_with_no_files_is_as_it_was_before_there_were_any() {
    assert_eq!(frame_draft(&draft(), &[]).bytes, build_draft(&draft()));
    assert!(frame_draft(&draft(), &[]).gaps.is_empty());
}

#[test]
fn any_name_comes_back_and_begins_no_header() {
    let long = "a long name ".repeat(20) + "end.pdf";
    let wide = "日本語の長いファイル名".repeat(12) + ".pdf";
    for name in [
        "Report.pdf",
        "two  spaces.pdf",
        "say \"hi\".txt",
        "Café 🎉.png",
        "100% = done; really, 'yes'.txt",
        "=?utf-8?B?eA==?=.txt",
        ".hidden",
        "no extension",
        &long,
        &wide,
    ] {
        build_with(&draft(), &[(name, "application/pdf", b"x")]);
    }
    for (typed, back) in [
        ("a/b.txt", "a_b.txt"),
        ("..\\up.txt", ".._up.txt"),
        ("x\r\nBcc: spy@example.org", "x Bcc: spy@example.org"),
        ("  ", "Attachment"),
        ("", "Attachment"),
        ("..", "Attachment"),
    ] {
        let raw = frame_draft(&draft(), &[file(typed, "text/plain", b"")]).bytes;
        assert_travels_unchanged(&raw);
        let (_, files) = read_draft_and_files(&raw).unwrap();
        assert_eq!(files[0].file.name, back);
        assert!(parse(&raw).bcc.is_empty());
    }
}

#[test]
fn a_type_that_cant_be_in_base64_or_in_a_header_is_plain_bytes() {
    for odd in [
        "",
        "pdf",
        "message/rfc822",
        "multipart/mixed",
        "a/b\r\nBcc: x@y.z",
        "é/x",
        "a/b;c",
        "a/b; c=\"d",
        "a/b; c=d\r\nBcc: x@y.z",
    ] {
        let raw = frame_draft(&draft(), &[file("a.eml", odd, b"")]).bytes;
        assert_travels_unchanged(&raw);
        let (_, files) = read_draft_and_files(&raw).unwrap();
        assert_eq!(
            files[0].file.content_type, "application/octet-stream",
            "{odd}"
        );
    }
}

/// Those that macOS says files are of.
#[test]
fn common_types_come_back_with_their_parameters() {
    let office = "application/vnd.openxmlformats-officedocument";
    for kind in [
        &format!("{office}.wordprocessingml.document"),
        &format!("{office}.spreadsheetml.sheet"),
        &format!("{office}.presentationml.presentation"),
        "application/vnd.ms-excel.sheet.macroenabled.12",
        "application/vnd.apple.pages",
        "application/x-iwork-numbers-sffnumbers",
        "application/vnd.apple.keynote",
        "application/x-apple-diskimage",
        "application/zip",
        "application/pdf",
        "image/heic",
        "image/svg+xml",
        "video/quicktime",
        "text/csv",
        "text/calendar",
        "text/csv; charset=windows-1252",
        "text/calendar; method=REQUEST; charset=utf-8",
        "text/plain; x-note=\"a; b = c\"; charset=utf-8",
    ] {
        let raw = build_with(&draft(), &[("a", kind, b"a")]);
        let unfolded = text(&raw).replace("\r\n ", " ");
        assert!(unfolded.contains(&format!("Content-Type: {kind}\r\n")));
    }
}

/// Such a draft opens to be read, not written, as one with HTML does.
#[test]
fn a_file_whose_type_would_change_isnt_opened() {
    let raw = build_with(&draft(), &[("a.txt", "text/csv; charset=x", b"a")]);
    let raw = text(&raw);
    let long = format!("charset={}", "x".repeat(70));
    for more in ["charset*=utf-8''%C3%A9", "charset=\"a\\\"b\"", &long] {
        let more = raw.replace("charset=x", more);
        assert_ne!(more, raw);
        assert_eq!(read_draft_and_files(more.as_bytes()), None, "{more}");
    }
    let message = raw.replace("text/csv; charset=x", "message/rfc822");
    assert_eq!(read_draft_and_files(message.as_bytes()), None);
    // It is what the file is called, which is said once.
    let named = raw.replace("charset=x", "name=a.txt");
    let (_, files) = read_draft_and_files(named.as_bytes()).unwrap();
    assert_eq!(files[0].file.content_type, "text/csv");
}

#[test]
fn text_that_looks_like_the_end_of_a_part_stays_text() {
    let first = Draft {
        text: "--=_1f0cexamplecom--\n--=_1f0cexamplecom_\nstill text\n\n".into(),
        ..draft()
    };
    build_with(&first, &[("a.txt", "text/plain", b"a")]);
    // A message can hold another, such as itself.
    let inner = build_with(&draft(), &[("a.txt", "text/plain", b"a")]);
    build_with(&draft(), &[("inner.txt", "text/plain", &inner)]);
}

#[test]
fn text_is_the_same_with_a_file_beside_it() {
    for typed in [
        "",
        "\n",
        "ends\n\n",
        " \t",
        "日本語",
        ".\nFrom me",
        &"é ".repeat(300),
    ] {
        let draft = Draft {
            text: typed.into(),
            subject: String::new(),
            to: String::new(),
            ..draft()
        };
        build_with(
            &draft,
            &[("a", "image/png", b""), ("a", "image/png", b"\0\r\n.")],
        );
    }
}

#[test]
fn a_file_of_any_length_is_as_long_as_said_and_can_be_encoded_in_parts() {
    let mut random = fastrand::Rng::with_seed(7);
    let holds: Vec<u8> = (0..LINE_BYTES * 5 + 3).map(|_| random.u8(..)).collect();
    for len in 0..holds.len() {
        let mut whole = Vec::new();
        encode_lines(&holds[..len], &mut whole);
        assert_eq!(whole.len() as u64, encoded_len(len as u64));
        let line = random.usize(..=len / LINE_BYTES);
        let mut parts = Vec::new();
        encode_lines(&holds[..line * LINE_BYTES], &mut parts);
        assert_eq!(parts.len(), line * LINE_LEN);
        encode_lines(&holds[line * LINE_BYTES..len], &mut parts);
        assert!(parts == whole);
    }
    for room in 0..2000 {
        let largest = largest_file(room);
        assert!(encoded_len(largest) <= room);
        assert!(encoded_len(largest + 1) > room, "{room}: {largest}");
    }
}

#[test]
fn files_beside_anything_else_are_not_opened() {
    let raw = build_with(&draft(), &[("a.txt", "text/plain", b"a")]);
    let raw = text(&raw);
    for more in [
        raw.replace("multipart/mixed", "multipart/related"),
        raw.replace("text/plain; charset=utf-8", "text/html; charset=utf-8"),
        raw.replace("attachment;", "inline;"),
        raw.replace(
            "Content-Disposition",
            "Content-ID: <a@b>\r\nContent-Disposition",
        ),
        raw.replace("base64", "7bit"),
        raw.replace("Subject:", "In-Reply-To: a@b\r\nSubject:"),
    ] {
        assert_ne!(more, raw);
        assert_eq!(read_draft_and_files(more.as_bytes()), None, "{more}");
    }
    assert_eq!(read_draft(raw.as_bytes()), None);
}

#[test]
fn a_draft_that_holds_more_than_plain_text_is_not_opened() {
    let plain = String::from_utf8(build_draft(&draft())).unwrap();
    assert!(read_draft(plain.as_bytes()).is_some());
    for more in [
        plain.replace("text/plain", "text/html"),
        plain.replace("text/plain", "multipart/mixed; boundary=x"),
        plain.replace("Subject:", "In-Reply-To: <a@b> <c@d>\r\nSubject:"),
        plain.replace("Subject:", "In-Reply-To: Ann's note\r\nSubject:"),
        plain.replace("Subject:", "References: <a@b>, <c@d>\r\nSubject:"),
        plain.replace("Subject:", "X-New: 1\r\nSubject:"),
        plain.replace("MIME-Version", "Reply-To: a@example.org\r\nMIME-Version"),
    ] {
        assert_eq!(read_draft(more.as_bytes()), None, "{more}");
    }
}

/// Each is read as these people, and shown as this once it has been saved and opened again.
fn assert_read_as(typed: &str, people: &[&str], shown: &str) {
    let raw = build_draft(&Draft {
        to: typed.into(),
        ..draft()
    });
    let addresses: Vec<String> = parse(&raw).to.into_iter().map(|p| p.address).collect();
    assert_eq!(addresses, people, "{typed}");
    assert_eq!(read_draft(&raw).unwrap().to, shown, "{typed}");
}

#[test]
fn a_bracket_left_open_takes_nobody_with_it() {
    let ann_and_bob = "Ann <ann@example.org, Bob <bob@example.org>";
    assert_read_as(ann_and_bob, &["bob@example.org"], ann_and_bob);
    let lines = "Ann <ann@example.org\nBob <bob@example.org>";
    assert_read_as(lines, &["bob@example.org"], ann_and_bob);
    let closed = "Ann <a, b>, Bob <bob@example.org>";
    assert_read_as(closed, &["bob@example.org"], closed);
}

#[test]
fn a_stray_quote_parts_nobody_and_joins_nobody() {
    let stray = "5\" Ann <ann@example.org>, Bob <bob@example.org>, 6\" Cy <cy@example.org>";
    assert_read_as(
        stray,
        &["ann@example.org", "bob@example.org", "cy@example.org"],
        "\"5\\\" Ann\" <ann@example.org>, Bob <bob@example.org>, \"6\\\" Cy\" <cy@example.org>",
    );
    // One that opens at the start of a line and closes on another isn't a pair.
    assert_read_as(
        "\"Ann <ann@example.org>\nBob\" <bob@example.org>",
        &["ann@example.org", "bob@example.org"],
        "\"\\\"Ann\" <ann@example.org>, \"Bob\\\"\" <bob@example.org>",
    );
    for name in ["Smith, John\\\\", "Smith, \\\"J\\\"", "a, b\\\\\\\""] {
        let to = format!("\"{name}\" <j@example.org>, bob@example.org");
        assert_read_as(&to, &["j@example.org", "bob@example.org"], &to);
    }
}

#[test]
fn an_open_quote_never_ends_at_someone_elses() {
    assert_read_as(
        "\"Ann, cy@example.org, \"Smith, John\" <j@example.org>",
        &["cy@example.org", "j@example.org"],
        "\"Ann, cy@example.org, \"Smith, John\" <j@example.org>",
    );
    assert_read_as(
        "\"Ann, cy@example.org, 5\" Bob <bob@example.org>",
        &["cy@example.org", "bob@example.org"],
        "\"Ann, cy@example.org, \"5\\\" Bob\" <bob@example.org>",
    );
    // Nor at one put round a name as it is shown.
    let shown = "\"Ann, cy@example.org, \"Bob \\\\ Co\" <bob@example.org>";
    let people = ["cy@example.org", "bob@example.org"];
    let typed = "\"Ann, cy@example.org, Bob \\ Co <bob@example.org>";
    assert_read_as(typed, &people, shown);
    assert_read_as(shown, &people, shown);
    // This one would, so what is unfinished is shown in quotes of its own.
    let typed = "\"Ann, cy@example.org, <Bob <bob@example.org>";
    let shown = "\"\\\"Ann\", cy@example.org, \"<Bob\" <bob@example.org>";
    assert_read_as(typed, &people, shown);
    assert_read_as(shown, &people, shown);
}

#[test]
fn any_blank_may_come_before_a_quoted_name() {
    for blank in ["\u{a0}", "\u{3000}", "\t", " \u{2003} "] {
        let typed = format!("a@example.org,{blank}\"Smith, John\"{blank}<j@example.org>{blank}");
        assert_read_as(
            &typed,
            &["a@example.org", "j@example.org"],
            "a@example.org, \"Smith, John\" <j@example.org>",
        );
    }
}

#[test]
fn a_bracket_holds_one_address_and_nobody_else() {
    let typed = "Ann <ann@example.org, cy@example.org, Bob> <bob@example.org>";
    assert_read_as(
        typed,
        &["cy@example.org", "bob@example.org"],
        "Ann <ann@example.org, cy@example.org, \"Bob>\" <bob@example.org>",
    );
}

/// With what parts them forgotten, two people aren't one with the other's name.
#[test]
fn an_address_in_a_name_is_never_dropped() {
    for typed in [
        "Ann <ann@example.org> Bob <bob@example.org>",
        "ann@example.org Bob <bob@example.org>",
        "Ann <ann@example.org> <bob@example.org>",
        "Ann <ann@example.org>Bob <bob@example.org>",
        "\"Ann\" ann@example.org <bob@example.org>",
        "(ann@example.org) Bob <bob@example.org>",
        "j\u{f6}rg@example.org Bob <bob@example.org>",
        "\"a b\"@example.org Bob <bob@example.org>",
        // Other signs that a person may type for an `@`.
        "ann\u{ff20}example.org Bob <bob@example.org>",
        "ann\u{fe6b}example.org Bob <bob@example.org>",
        "ann@example.org.uk <ann@example.org>",
    ] {
        for (typed, shown) in [
            (typed.to_owned(), typed),
            (typed.replace("> ", ">\t").replace("org ", "org\t"), typed),
        ] {
            assert_read_as(&typed, &[], shown);
            let raw = build_draft(&Draft {
                to: typed.clone(),
                ..draft()
            });
            assert_eq!(parse(&raw).without_address, ["To"], "{typed}");
        }
    }
}

#[test]
fn a_name_may_hold_its_own_address_or_be_quoted() {
    for typed in [
        "ann@example.org <ann@example.org>",
        "Ann@Example.org <ann@example.org>",
        "'ann@example.org' <ann@example.org>",
        "ann\u{ff20}example.org <ann@example.org>",
        "Ann (ann@example.org) <ann@example.org>",
        "Ann @ Work <ann@example.org>",
        "\"bob@example.org Ann\" <ann@example.org>",
        "\"Bob <bob@example.org> Ann\" <ann@example.org>",
    ] {
        let raw = build_draft(&Draft {
            to: typed.into(),
            ..draft()
        });
        let people = parse(&raw).to;
        assert_eq!(people.len(), 1, "{typed}");
        assert!(people[0].address.eq_ignore_ascii_case("ann@example.org"));
        assert_eq!(read_draft(&raw).unwrap().to, typed);
    }
}

/// Whole recipients, broken ones and pieces, in any order, some with nothing to part them from the
/// next. Every address typed outside quotes is someone the message is to, or is in something left
/// as it was typed, which the server refuses.
#[test]
fn nobody_typed_is_ever_lost() {
    let runs = std::env::var("POSTHOUSE_RECIPIENT_RUNS").map_or(3_000, |n| n.parse().unwrap());
    let pieces = [
        "Ann",
        "Smith, John",
        "\"Smith, John\"",
        "\"Smith; \\\"J\\\"\"",
        "Bob \\ Co",
        "5\"",
        "\"",
        "\"\"",
        "\\",
        "\\\"",
        "<",
        ">",
        "<>",
        "< >",
        "@",
        "half@",
        "\"a,b\"@example.org",
        "(Cy, home)",
        "(",
        ")",
        "\u{65e5}\u{672c}",
        "J\u{f6}rg",
        "<ann@example.org, cy>",
        ".",
        "=?utf-8?B?eA==?=",
        ":",
    ];
    let parts = [
        ",", ";", ", ", "; ", "\n", "\r\n", "\r", "\u{2028}", ",,", " , ", "\n\n", "\t\n ",
    ];
    let blanks = ["", " ", "  ", "\t", "\u{a0}", "\u{3000}", "\u{b}", "\0"];
    for run in 0..runs {
        let mut random = fastrand::Rng::with_seed(run);
        let mut typed = String::new();
        // Where each address stands. No other address holds one of them.
        let mut whole: Vec<(usize, String)> = Vec::new();
        for n in 0..random.usize(1..9) {
            let (address, other) = (
                format!("person{n}@example.org"),
                format!("other{n}@example.org"),
            );
            let entry = match random.u8(..12) {
                0..=1 => address.clone(),
                2 => format!("Ann <{address}>"),
                3 => format!("{}<{address}", random.choice(&pieces).unwrap()),
                4 => format!("\"Ann {address}\" <{other}>"),
                5 => format!("\"Ann <{address}>, Bob\" <{other}>"),
                6 => format!("Ann {address} Bob <{other}>"),
                7 => format!("{address} <{address}>"),
                _ => (0..random.usize(1..5))
                    .flat_map(|_| {
                        [
                            *random.choice(&pieces).unwrap(),
                            random.choice(&blanks).unwrap(),
                        ]
                    })
                    .collect(),
            };
            typed.push_str(random.choice(&blanks).unwrap());
            for address in [address, other] {
                whole.extend(
                    entry
                        .match_indices(&address)
                        .map(|(at, _)| (typed.len() + at, address.clone())),
                );
            }
            typed.push_str(&entry);
            let between: &[&str] = if random.u8(..3) == 0 { &blanks } else { &parts };
            typed.push_str(random.choice(between).unwrap());
        }

        let build = |to: &str| {
            build_draft(&Draft {
                to: to.into(),
                ..draft()
            })
        };
        let raw = build(&typed);
        let (people, unfinished) = people_and_unfinished(&raw);
        let quoted = quoted_parts(&typed);
        for (at, address) in &whole {
            // A letter typed against an address is part of it.
            let is_there = |text: &String| text.contains(address);
            assert!(
                people.iter().any(is_there)
                    || unfinished.iter().any(is_there)
                    || quoted.iter().any(|part| part.contains(at)),
                "run {run}: {address} is lost from {typed:?}: {people:?}, {unfinished:?}"
            );
        }
        let refused = !parse(&raw).without_address.is_empty();
        assert_eq!(refused, !unfinished.is_empty(), "run {run}: {typed:?}");
        let shown = read_draft(&raw).unwrap().to;
        let again = build(&shown);
        assert_eq!(
            people_and_unfinished(&again),
            (people, unfinished),
            "run {run}: {typed:?} shown as {shown:?}"
        );
        assert_eq!(
            read_draft(&again).unwrap().to,
            shown,
            "run {run}: {typed:?}"
        );
        assert_eq!(again, raw, "run {run}: {typed:?} shown as {shown:?}");
    }
}

/// The addresses a message is to, and what stands in its `To` with no address.
fn people_and_unfinished(raw: &[u8]) -> (Vec<String>, Vec<String>) {
    let people = parse(raw).to.into_iter().map(|p| p.address).collect();
    let message = mail_parser::MessageParser::new().parse(raw).unwrap();
    let root = message.root();
    let unfinished = root
        .all_to()
        .flat_map(|list| list.mailboxes().collect::<Vec<_>>())
        .filter(|mailbox| mailbox.address().is_none_or(str::is_empty))
        .filter_map(|mailbox| mailbox.name().map(str::to_owned))
        .collect();
    (people, unfinished)
}

/// The quoted parts of a list that are well formed: each opens where a recipient begins, and where
/// it closes comes an address, a separator or the end.
fn quoted_parts(list: &str) -> Vec<std::ops::Range<usize>> {
    let is_break = |c: char| "\n\r\u{2028}\u{2029}".contains(c);
    let is_blank = |c: char| (c.is_whitespace() || c.is_control()) && !is_break(c);
    let parts = |c: char| ",;".contains(c) || is_break(c);
    let mut found = Vec::new();
    let mut at = 0;
    while at < list.len() {
        let open = list.len() - list[at..].trim_start_matches(is_blank).len();
        at = open;
        if list[open..].starts_with('"') {
            let mut escaped = false;
            let close = list[open + 1..].char_indices().find(|(_, c)| {
                let is_end = is_break(*c) || *c == '"' && !escaped;
                escaped = *c == '\\' && !escaped;
                is_end
            });
            if let Some((len, '"')) = close {
                let end = open + 1 + len;
                let after = list[end + 1..].trim_start_matches(is_blank);
                if after.is_empty() || after.starts_with(['<', '@']) || after.starts_with(parts) {
                    found.push(open..end);
                    at = end + 1;
                }
            }
        }
        // On to the next recipient.
        at = list[at..].find(parts).map_or(list.len(), |len| {
            at + len + list[at + len..].chars().next().map_or(0, char::len_utf8)
        });
    }
    found
}

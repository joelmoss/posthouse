//! Building a draft's raw message and reading it back (docs/engine.md, "Drafts").

use posthouse_mime::{Draft, build_draft, lay_out, parse, read_draft, strip_headers, with_crlf};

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
        assert!(line.len() <= 78, "{} characters: {line}", line.len());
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

#[test]
fn a_draft_that_holds_more_than_plain_text_is_not_opened() {
    let plain = String::from_utf8(build_draft(&draft())).unwrap();
    assert!(read_draft(plain.as_bytes()).is_some());
    for more in [
        plain.replace("text/plain", "text/html"),
        plain.replace("text/plain", "multipart/mixed; boundary=x"),
        plain.replace("Subject:", "In-Reply-To: <a@b>\r\nSubject:"),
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

/// Whole recipients, broken ones and pieces, in any order.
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
        ",", ";", ", ", "; ", "\n", "\r\n", "\r", "\u{2028}", ",,", " , ",
    ];
    let blanks = ["", " ", "  ", "\t", "\u{a0}", "\u{3000}", "\u{b}", "\0"];
    for run in 0..runs {
        let mut random = fastrand::Rng::with_seed(run);
        let mut typed = String::new();
        // Where each address stands complete, or in brackets, between two separators.
        let mut whole: Vec<(usize, String)> = Vec::new();
        for n in 0..random.usize(1..9) {
            let address = format!("person{n}@example.org");
            match random.u8(..7) {
                0..=1 => {
                    whole.push((typed.len(), address.clone()));
                    typed.push_str(&address);
                }
                2 => {
                    typed.push_str(random.choice(&blanks).unwrap());
                    whole.push((typed.len(), address.clone()));
                    typed.push_str(&format!("Ann <{address}>"));
                }
                3 => typed.push_str(&format!("{}<{address}", random.choice(&pieces).unwrap())),
                _ => {
                    for _ in 0..random.usize(1..5) {
                        typed.push_str(random.choice(&pieces).unwrap());
                        typed.push_str(random.choice(&blanks).unwrap());
                    }
                }
            }
            typed.push_str(random.choice(&parts).unwrap());
        }

        let build = |to: &str| {
            build_draft(&Draft {
                to: to.into(),
                ..draft()
            })
        };
        let addresses =
            |raw: &[u8]| -> Vec<String> { parse(raw).to.into_iter().map(|p| p.address).collect() };
        let raw = build(&typed);
        let people = addresses(&raw);
        for (at, address) in &whole {
            assert!(
                people.contains(address) || is_quoted(&typed, *at),
                "run {run}: {address} is lost from {typed:?}: {people:?}"
            );
        }
        let shown = read_draft(&raw).unwrap().to;
        let again = build(&shown);
        assert_eq!(
            addresses(&again),
            people,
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

/// Whether this place in the list is in a quoted part that is well formed: it opens where a
/// recipient begins, and where it closes comes an address, a separator or the end.
fn is_quoted(list: &str, at: usize) -> bool {
    let is_break = |c: char| "\n\r\u{2028}\u{2029}".contains(c);
    let is_blank = |c: char| (c.is_whitespace() || c.is_control()) && !is_break(c);
    let parts = |c: char| ",;".contains(c) || is_break(c);
    list[..at].match_indices('"').any(|(open, _)| {
        let begins = list[..open].trim_end_matches(is_blank);
        if !(begins.is_empty() || begins.ends_with(parts)) {
            return false;
        }
        let mut escaped = false;
        let close = list[open + 1..].char_indices().find(|(_, c)| {
            let is_end = is_break(*c) || *c == '"' && !escaped;
            escaped = *c == '\\' && !escaped;
            is_end
        });
        close.filter(|(_, c)| *c == '"').is_some_and(|(len, _)| {
            let end = open + 1 + len;
            let after = list[end + 1..].trim_start_matches(is_blank);
            end > at
                && (after.is_empty() || after.starts_with(['<', '@']) || after.starts_with(parts))
        })
    })
}

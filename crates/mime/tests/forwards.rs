//! Building a forward, with the original quoted and its files, and reading it back (docs/engine.md,
//! "Forwarding"). What it has in common with a reply is tested in `replies.rs`.

use posthouse_mime::{
    BodyText, Draft, DraftFile, ParsedMessage, Picture, Quote, body, build_draft, decode_part,
    forward_subject, forwarded_from, frame_draft, parse, read_draft, read_draft_and_files,
    subject_key,
};
use posthouse_protocol::Person;

const HEADER: &str = "---------- Forwarded message ----------\n\
    From: Grace Hopper <grace@example.org>\n\
    Date: 28 Dec 2026 at 10:04\n\
    Subject: Lunch\n\
    To: Joel <joel@example.com>, ada@example.org\n\
    Cc: Bob <bob@example.org>";

fn quote() -> Quote {
    Quote::forward(
        HEADER,
        "Lunch on Friday?\n\n> Any day will do.",
        "<p style=\"color:red\">Lunch on Friday?</p>",
        Vec::new(),
    )
}

fn forward() -> Draft {
    Draft {
        from: "joel@example.com".into(),
        to: "cat@example.org".into(),
        subject: "Fwd: Lunch".into(),
        text: "What do you think?".into(),
        date: 1_798_000_000,
        message_id: "1f0c@example.com".into(),
        quote: Some(quote()),
        ..Draft::default()
    }
}

fn typing(text: &str) -> Draft {
    Draft {
        text: text.into(),
        ..forward()
    }
}

fn person(name: &str, address: &str) -> Person {
    Person {
        name: (!name.is_empty()).then(|| name.into()),
        address: address.into(),
    }
}

fn original() -> ParsedMessage {
    ParsedMessage {
        from: vec![person("Grace Hopper", "grace@example.org")],
        subject: "Lunch".into(),
        to: vec![
            person("Joel", "joel@example.com"),
            person("", "ada@example.org"),
        ],
        cc: vec![person("Bob", "bob@example.org")],
        bcc: vec![person("", "secret@example.org")],
        ..ParsedMessage::default()
    }
}

fn assert_comes_back(draft: &Draft) {
    let raw = build_draft(draft);
    let message = std::str::from_utf8(&raw).unwrap();
    let lines = message.strip_suffix("\r\n").unwrap().split("\r\n");
    for line in lines {
        assert!(line.is_ascii() && line.len() <= 78, "{line}");
        assert!(!line.ends_with(' ') && !line.starts_with("From "), "{line}");
    }
    assert!(raw == build_draft(&draft.clone()));
    assert_eq!(read_draft(&raw).as_ref(), Some(draft), "{message}");
}

#[test]
fn a_forward_says_who_sent_the_original_to_whom_and_when() {
    let at = "2026-12-28T10:04:59Z";
    assert_eq!(forwarded_from(&original(), at, 0), HEADER);
    let elsewhere = forwarded_from(&original(), at, -11 * 3600);
    assert!(elsewhere.contains("\nDate: 27 Dec 2026 at 23:04\n"));

    // Nothing is said of what the original doesn't say.
    let bare = ParsedMessage {
        from: original().from,
        ..ParsedMessage::default()
    };
    let lines = "---------- Forwarded message ----------\n\
        From: Grace Hopper <grace@example.org>\nDate: 28 Dec 2026 at 10:04";
    assert_eq!(forwarded_from(&bare, at, 0), lines);

    // No name or subject makes a line of its own, or turns one round.
    let hostile = ParsedMessage {
        from: vec![person("A\r\nBcc: b\u{202e}", "a@example.org")],
        subject: "Hi\nTo: x\u{2066}".into(),
        ..ParsedMessage::default()
    };
    let header = forwarded_from(&hostile, at, 0);
    assert!(header.contains("\nFrom: A Bcc: b <a@example.org>\nDate: "));
    assert!(header.ends_with("\nSubject: Hi To: x"));
}

#[test]
fn it_names_as_many_as_a_line_holds_and_says_how_many_more() {
    let mut to_many = original();
    to_many.to = (0..5000)
        .map(|n| person("Someone", &format!("person{n}@example.org")))
        .collect();
    to_many.subject = "word ".repeat(5000);
    let header = forwarded_from(&to_many, "2026-12-28T10:04:59Z", 0);
    let line = |name| header.lines().find(|line| line.starts_with(name)).unwrap();
    let to = line("To: ");
    let named = to.matches('@').count();
    assert!(named > 20 && to.len() < 2100, "{to}");
    assert!(
        to.ends_with(&format!(" and {} others", 5000 - named)),
        "{to}"
    );
    assert!(line("Subject: ").ends_with("word…"));
    // The original is still what a list shows of it.
    let raw = build_draft(&Draft {
        quote: Some(Quote::forward(&header, "Lunch?", "Lunch?", Vec::new())),
        ..typing("")
    });
    assert_eq!(parse(&raw).snippet, "Lunch?");
}

#[test]
fn a_forward_reads_well_as_text_and_as_html_and_answers_nothing() {
    let raw = build_draft(&forward());
    let message = std::str::from_utf8(&raw).unwrap();
    assert!(!message.contains("In-Reply-To") && !message.contains("References"));
    let text = String::from_utf8(decode_part(&raw, "1").unwrap().body).unwrap();
    let expected =
        format!("What do you think?\n\n{HEADER}\n\nLunch on Friday?\n\n> Any day will do.\n");
    assert_eq!(text, expected.replace('\n', "\r\n"));
    let BodyText::Html(html) = body(&raw).text else {
        panic!("it has no HTML");
    };
    assert!(html.contains(">What do you think?</div>"));
    assert!(
        html.contains(
            "message ----------<br>From: Grace Hopper &lt;grace@example.org&gt;<br>Date: "
        )
    );
    assert!(html.contains("<p style=\"color:red\">Lunch on Friday?</p>"));
    // A mail app may fold a quote away.
    assert!(!html.contains("<blockquote"));
    assert!(!message.to_lowercase().contains("posthouse"));
    assert_comes_back(&forward());
}

#[test]
fn its_snippet_is_what_was_typed_or_what_the_original_says() {
    let html_alone = |draft: &Draft| {
        let raw = String::from_utf8(build_draft(draft)).unwrap();
        let (_, html) = raw.split_once("Content-Type: text/html").unwrap();
        let (html, _) = html.split_once("\r\n--=t_").unwrap();
        format!("Subject: Lunch\r\nContent-Type: text/html{html}")
    };
    for (typed, snippet) in [
        ("What do you think?", "What do you think?"),
        ("", "Lunch on Friday?"),
        (" \n\n", "Lunch on Friday?"),
    ] {
        let draft = typing(typed);
        assert_eq!(parse(&build_draft(&draft)).snippet, snippet);
        assert_eq!(parse(html_alone(&draft).as_bytes()).snippet, snippet);
    }
    // One forwarded twice, with nothing said either time.
    let twice = Draft {
        quote: Some(Quote::forward(
            HEADER,
            &format!("{HEADER}\n\nLunch?"),
            "",
            Vec::new(),
        )),
        ..typing("")
    };
    assert_eq!(parse(&build_draft(&twice)).snippet, "Lunch?");
    // Gmail's, which has fewer dashes at the end. What only looks like one is text.
    let text = |text: &str| parse(format!("Subject: a\r\n\r\n{text}").as_bytes()).snippet;
    let gmail =
        "---------- Forwarded message ---------\r\nFrom: Ann <a@b.c>\r\nDate: x\r\n\r\n\r\nHi";
    assert_eq!(text(gmail), "Hi");
    assert_eq!(text(&format!("See this\r\n\r\n{gmail}")), "See this");
    let other = "----- Forwarded message -----\r\nit said";
    assert_eq!(text(other), "----- Forwarded message ----- it said");
}

#[test]
fn whatever_is_typed_and_forwarded_comes_back_the_same() {
    let pieces = [
        " ",
        "  ",
        "\n",
        "\n\n",
        "\t",
        "<",
        ">",
        "&",
        "&nbsp;",
        "<br>",
        "</div>",
        "</div>\n<br>\n",
        "é",
        "\u{a0}",
        "a",
        "> ",
        HEADER,
        "From: a",
        ".",
        "From ",
        "=",
        "--",
        "\u{feff}",
        "\r",
        "\0",
        "<div style=\"overflow-y: clip\">\n",
        "\n</div>\n</body></html>",
        "On 1 Jan, a wrote:",
        "<blockquote type=\"cite\">",
    ];
    for seed in 0..1500 {
        let mut random = fastrand::Rng::with_seed(seed);
        let mut some = || -> String {
            let count = random.usize(..20);
            (0..count)
                .map(|_| pieces[random.usize(..pieces.len())])
                .collect()
        };
        assert_comes_back(&Draft {
            text: some().replace(['\r', '\0'], ""),
            quote: Some(Quote::forward(&some(), &some(), &some(), Vec::new())),
            ..forward()
        });
    }
}

#[test]
fn it_comes_back_with_its_pictures_and_its_files() {
    let picture = Picture {
        content_id: "7@example.com".into(),
        content_type: "image/png".into(),
    };
    let html = "<img src=\"cid:7@example.com\">";
    let draft = Draft {
        quote: Some(Quote::forward(HEADER, "", html, vec![picture])),
        ..forward()
    };
    let file = |name: &str, content_type: &str, size| DraftFile {
        name: name.into(),
        content_type: content_type.into(),
        size,
    };
    let files = [
        file("Menü.csv", "text/csv; charset=windows-1252", 4),
        file("a.pdf", "application/pdf", 3),
    ];
    let raw = frame_draft(&draft, &files).fill(&[b"picture", b"menu", b"pdf"]);
    let (read, found) = read_draft_and_files(&raw).unwrap();
    assert_eq!(read, draft);
    let found: Vec<DraftFile> = found.into_iter().map(|found| found.file).collect();
    assert_eq!(found[1..], files);
    let listed: Vec<String> = parse(&raw)
        .attachments
        .into_iter()
        .filter_map(|a| a.filename)
        .collect();
    assert_eq!(listed, ["Menü.csv", "a.pdf"]);
}

#[test]
fn a_forward_that_holds_anything_else_is_not_opened() {
    let raw = String::from_utf8(build_draft(&forward())).unwrap();
    for more in [
        raw.replacen("What do you", "Why do you", 1),
        raw.replacen("\r\n\r\nLunch on", "\r\n\r\n\r\nLunch on", 1),
        raw.replacen("\r\nCc: Bob", "\r\n\r\nCc: Bob", 1),
        raw.replacen("Subject: Lunch\r\n", "Subject: Dinner\r\n", 1),
        raw.replace("</body>", "<p>More</p></body>"),
        raw.replace("overflow-y: clip", "overflow-y: auto"),
    ] {
        assert_ne!(more, raw);
        assert_eq!(read_draft(more.as_bytes()), None, "{more}");
    }
}

#[test]
fn a_subject_says_fwd_once() {
    for (subject, expected) in [
        ("Lunch", "Fwd: Lunch"),
        ("  Lunch ", "Fwd: Lunch"),
        ("Fwd: Lunch", "Fwd: Lunch"),
        ("FW:Lunch", "FW:Lunch"),
        ("WG: Lunch", "WG: Lunch"),
        ("Tr : Lunch", "Tr : Lunch"),
        ("转发: Lunch", "转发: Lunch"),
        ("PODAJ DALEJ: Lunch", "PODAJ DALEJ: Lunch"),
        ("Fwd[2]: Lunch", "Fwd[2]: Lunch"),
        ("Re: Lunch", "Fwd: Re: Lunch"),
        ("Re: Fwd: Lunch", "Fwd: Re: Fwd: Lunch"),
        ("I think: yes", "Fwd: I think: yes"),
        ("Note: Lunch", "Fwd: Note: Lunch"),
        ("a\r\nBcc: b@example.org", "Fwd: a Bcc: b@example.org"),
        ("", "Fwd:"),
    ] {
        assert_eq!(forward_subject(subject), expected);
        assert_eq!(forward_subject(expected), expected);
    }
    assert_eq!(subject_key(&forward_subject("Lunch")), "lunch");
}

#[test]
fn one_that_says_nobody_wrote_it_still_shows_what_it_says_in_a_list() {
    let original = ParsedMessage {
        subject: "Lunch".into(),
        ..ParsedMessage::default()
    };
    let header = posthouse_mime::forwarded_from(&original, "2026-12-28T10:04:00Z", 0);
    assert!(!header.contains("From:"), "{header}");
    let draft = Draft {
        quote: Some(Quote::forward(
            &header,
            "On Friday?",
            "On Friday?",
            Vec::new(),
        )),
        ..Draft::default()
    };
    assert_eq!(
        posthouse_mime::parse(&build_draft(&draft)).snippet,
        "On Friday?"
    );
}

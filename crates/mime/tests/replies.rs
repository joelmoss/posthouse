//! Building a reply with the original quoted, and reading it back (docs/engine.md, "Replies").

use posthouse_mime::{
    BodyText, Draft, DraftFile, ParsedMessage, Picture, Quote, attribution, body, build_draft,
    decode_part, frame_draft, lay_out, list_people, named_in, parse, quotable_text, read_draft,
    read_draft_and_files, reply_references, reply_subject, subject_key, text_as_html, with_crlf,
};
use posthouse_protocol::Person;

const LINE: &str = "On 28 Dec 2026 at 10:04, Grace Hopper <grace@example.org> wrote:";

fn quote() -> Quote {
    Quote::new(
        LINE,
        "Lunch on Friday?\n\n> Any day will do.",
        "<p style=\"color:red\">Lunch on Friday?</p>",
        Vec::new(),
    )
}

fn reply() -> Draft {
    Draft {
        from: "joel@example.com".into(),
        to: "Grace Hopper <grace@example.org>".into(),
        subject: "Re: Lunch".into(),
        text: "Yes.\nSee you there.".into(),
        date: 1_798_000_000,
        message_id: "1f0c@example.com".into(),
        in_reply_to: "b@example.org".into(),
        references: vec!["a@example.org".into(), "b@example.org".into()],
        quote: Some(quote()),
        ..Draft::default()
    }
}

fn person(name: &str, address: &str) -> Person {
    Person {
        name: (!name.is_empty()).then(|| name.into()),
        address: address.into(),
    }
}

/// What no mail server on the way has a reason to change.
fn assert_travels_unchanged(raw: &[u8]) {
    let message = std::str::from_utf8(raw).unwrap();
    assert!(message.is_ascii());
    for line in message.strip_suffix("\r\n").unwrap().split("\r\n") {
        assert!(line.len() <= 78, "{} characters: {line}", line.len());
        assert!(!line.contains(['\r', '\n', '\0']), "{line:?}");
        assert!(!line.ends_with([' ', '\t']), "{line:?}");
        assert!(
            !line.starts_with("From ") && !line.starts_with('.'),
            "{line:?}"
        );
    }
    let mut laid_out = with_crlf(raw.to_vec());
    lay_out(&mut laid_out);
    assert!(laid_out == raw);
}

fn assert_comes_back(draft: &Draft) {
    let raw = build_draft(draft);
    assert_travels_unchanged(&raw);
    assert!(raw == build_draft(&draft.clone()));
    let read = read_draft(&raw);
    assert_eq!(
        read.as_ref(),
        Some(draft),
        "{}",
        String::from_utf8_lossy(&raw)
    );
}

#[test]
fn a_reply_has_the_original_as_text_and_as_html() {
    let raw = build_draft(&reply());
    let message = std::str::from_utf8(&raw).unwrap();
    assert!(message.contains(
        "In-Reply-To: <b@example.org>\r\n\
         References: <a@example.org> <b@example.org>\r\n"
    ));
    assert!(
        message.contains("Content-Type: multipart/alternative; boundary=\"=t_1f0cexamplecom\"")
    );
    let text = decode_part(&raw, "1").unwrap();
    assert_eq!(text.content_type, "text/plain");
    assert_eq!(
        String::from_utf8(text.body).unwrap(),
        format!(
            "Yes.\r\nSee you there.\r\n\r\n{LINE}\r\n\
             > Lunch on Friday?\r\n>\r\n> > Any day will do.\r\n"
        )
    );
    let BodyText::Html(html) = body(&raw).text else {
        panic!("it has no HTML");
    };
    assert!(html.contains(">Yes.<br>See you there.</div>"));
    assert!(html.contains("10:04, Grace Hopper &lt;grace@example.org&gt; wrote:</div>"));
    let (_, quoted) = html.split_once("<blockquote type=\"cite\"").unwrap();
    assert!(quoted.contains("<p style=\"color:red\">Lunch on Friday?</p>"));
    // Nothing says what built it.
    assert!(!message.to_lowercase().contains("posthouse"));
    assert!(!html.contains("class=") && !html.contains("id="));
    assert_comes_back(&reply());
}

#[test]
fn its_snippet_is_what_was_typed() {
    assert_eq!(parse(&build_draft(&reply())).snippet, "Yes. See you there.");
    let mut long = reply();
    long.quote.as_mut().unwrap().attribution =
        format!("On 1 Jan 2026 at 09:00, {} wrote:", "Long ".repeat(40));
    assert_eq!(parse(&build_draft(&long)).snippet, "Yes. See you there.");
    let untouched = Draft {
        text: String::new(),
        ..reply()
    };
    assert_eq!(parse(&build_draft(&untouched)).snippet, "");
    // A mail app that shows only HTML.
    let raw = String::from_utf8(build_draft(&reply())).unwrap();
    let (_, html) = raw.split_once("Content-Type: text/html").unwrap();
    let (html, _) = html.split_once("\r\n--=t_").unwrap();
    let html = format!("Subject: Re: Lunch\r\nContent-Type: text/html{html}");
    assert_eq!(parse(html.as_bytes()).snippet, "Yes. See you there.");
}

#[test]
fn whatever_is_typed_comes_back_the_same() {
    let texts = [
        "",
        "\n",
        " two  three   spaces \n  and\u{a0}a hard\u{a0} \u{a0}one\t\ttabs",
        "&nbsp; &amp; <br> <b>bold</b> </div> 1 < 2 > 0 &lt;",
        "</div>\n<br>\n<div dir=\"auto\">",
        &format!("As I said:\n\n{LINE}\n> Lunch on Friday?"),
        "> quoted\n>\n>> twice",
        "Trailing spaces   \n\n\n",
        "Café, 日本語 🎉 👩‍👩‍👧‍👦",
        "\u{feff}after a mark",
        "form\u{c}feed and \u{7f}\u{1b}",
        "From here on\n.\n..\n--=t_1f0cexamplecom\n--=_1f0cexamplecom--",
        &"x".repeat(5000),
    ];
    for text in texts {
        assert_comes_back(&Draft {
            text: text.into(),
            ..reply()
        });
    }
}

#[test]
fn whatever_is_quoted_comes_back_the_same() {
    let texts = [
        "",
        "\n\n",
        "\r\n a \r\n\r\nb\u{2028}c\0 ",
        "> a\n>b",
        "日本語",
        "--=t_1f0cexamplecom",
    ];
    let htmls = [
        "",
        "</blockquote>\n</body></html>",
        "<blockquote type=\"cite\">\r\na\rb\n</blockquote>",
        "<div>caf&eacute; é\u{feff}</div>\n\n",
        "<meta charset=\"latin1\">é",
    ];
    for text in texts {
        for html in htmls {
            assert_comes_back(&Draft {
                quote: Some(Quote::new(LINE, text, html, Vec::new())),
                ..reply()
            });
        }
    }
    let odd = Quote::new("On 1 Jan, <b>\n\"A  B\" & co wrote:", "a", "a", Vec::new());
    assert_eq!(odd.attribution, "On 1 Jan, <b> \"A B\" & co wrote:");
    assert_comes_back(&Draft {
        quote: Some(odd),
        ..reply()
    });
}

#[test]
fn random_text_comes_back_the_same() {
    let pieces = [
        " ",
        "  ",
        "\n",
        "\t",
        "<",
        ">",
        "&",
        "&nbsp;",
        "<br>",
        "</div>",
        "é",
        "\u{a0}",
        "a",
        "> ",
        "On 1 Jan wrote:",
        ".",
        "From ",
        "=",
        "--",
        "\u{feff}",
    ];
    for seed in 0..500 {
        let mut random = fastrand::Rng::with_seed(seed);
        let mut some = || -> String {
            let count = random.usize(..30);
            (0..count)
                .map(|_| pieces[random.usize(..pieces.len())])
                .collect()
        };
        assert_comes_back(&Draft {
            text: some(),
            quote: Some(Quote::new(&some(), &some(), &some(), Vec::new())),
            ..reply()
        });
    }
}

fn with_picture() -> Draft {
    let mut quote = quote();
    quote.html = "<img src=\"cid:7@example.com\">".into();
    quote.pictures = vec![Picture {
        content_id: "7@example.com".into(),
        content_type: "image/png".into(),
    }];
    Draft {
        quote: Some(quote),
        ..reply()
    }
}

#[test]
fn a_quote_keeps_its_pictures_and_they_are_no_attachments() {
    let file = DraftFile {
        name: "a.txt".into(),
        content_type: "text/plain".into(),
        size: 4,
    };
    let picture = b"a picture".repeat(40);
    for files in [vec![], vec![file]] {
        let frame = frame_draft(&with_picture(), &files);
        let holds: Vec<&[u8]> = [&picture[..], b"file"][..=files.len()].to_vec();
        let raw = frame.fill(&holds);
        assert_travels_unchanged(&raw);
        let (read, found) = read_draft_and_files(&raw).unwrap();
        assert_eq!(read, with_picture());
        assert_eq!(found.len(), holds.len());
        for (found, holds) in found.iter().zip(&holds) {
            assert_eq!(found.decode(&raw), *holds);
            assert_eq!(found.file.size, holds.len() as u64);
        }
        let found: Vec<DraftFile> = found.into_iter().map(|found| found.file).collect();
        assert_eq!(found[1..], files);
        assert!(frame_draft(&read, &found[1..]) == frame);
        // Without what they hold it is read as the same draft.
        assert_eq!(read_draft_and_files(&frame.bytes).unwrap().0, read);

        let names: Vec<Option<String>> = parse(&raw)
            .attachments
            .into_iter()
            .map(|attachment| attachment.filename)
            .collect();
        let attached: Vec<Option<String>> = files.iter().map(|f| Some(f.name.clone())).collect();
        assert_eq!(names, attached);
        let part = &body(&raw).content_ids["7@example.com"];
        assert_eq!(decode_part(&raw, part).unwrap().body, picture);
    }
}

#[test]
fn a_reply_that_holds_anything_else_is_not_opened() {
    let raw = String::from_utf8(build_draft(&reply())).unwrap();
    assert!(read_draft(raw.as_bytes()).is_some());
    let raws = [
        // The two say something else.
        raw.replacen("See you there.", "See you never.", 1),
        // No reply is laid out so.
        raw.replace("\r\n> >", "\r\n>>"),
        raw.replace("\r\n>\r\n", "\r\nAnd one more thing\r\n"),
        raw.replace("type=3D\"cite\"", "type=3D\"site\""),
        raw.replace("</body>", "<p>More</p></body>"),
        raw.replace("multipart/alternative", "multipart/related"),
        raw.replace("text/html", "text/plain"),
        raw.replace(
            "Content-Type: text/html",
            "Content-ID: <a@b>\r\nContent-Type: text/html",
        ),
        raw.replace("References:", "X-References:"),
    ];
    for more in raws {
        assert_ne!(more, raw);
        assert_eq!(read_draft(more.as_bytes()), None, "{more}");
    }
    let raw = String::from_utf8(frame_draft(&with_picture(), &[]).bytes).unwrap();
    assert!(read_draft_and_files(raw.as_bytes()).is_some());
    for more in [
        raw.replace(
            "Content-Disposition: inline",
            "Content-Disposition: attachment",
        ),
        raw.replace("inline", "inline; filename=a.png"),
        raw.replace("Content-ID: <7@example.com>\r\n", ""),
    ] {
        assert_ne!(more, raw);
        assert_eq!(read_draft_and_files(more.as_bytes()), None, "{more}");
    }
}

/// Whoever wrote the original may have said one thing in its text and another in its HTML.
#[test]
fn a_reply_to_one_whose_text_isnt_its_html_opens_as_it_was() {
    let raw = String::from_utf8(build_draft(&reply())).unwrap();
    let other = raw.replace("> Lunch on Friday?", "> Lunch on Monday?");
    assert_ne!(other, raw);
    let read = read_draft(other.as_bytes()).unwrap();
    let quote = read.quote.clone().unwrap();
    assert_eq!(quote.text, "Lunch on Monday?\n\n> Any day will do.");
    assert!(quote.html.contains("Lunch on Friday?"));
    assert_eq!(build_draft(&read), other.as_bytes());
}

#[test]
fn a_subject_says_re_once_and_keeps_its_thread() {
    for (subject, expected) in [
        ("Lunch", "Re: Lunch"),
        ("  Lunch ", "Re: Lunch"),
        ("Re: Lunch", "Re: Lunch"),
        ("RE:Lunch", "RE:Lunch"),
        ("AW: Lunch", "AW: Lunch"),
        ("Réf : Lunch", "Réf : Lunch"),
        ("回复: Lunch", "回复: Lunch"),
        ("Re[2]: Lunch", "Re[2]: Lunch"),
        ("Fwd: Lunch", "Re: Fwd: Lunch"),
        ("WG: Lunch", "Re: WG: Lunch"),
        ("[list] Re: Lunch", "Re: [list] Re: Lunch"),
        ("Note: Lunch", "Re: Note: Lunch"),
        ("Regarding: Lunch", "Re: Regarding: Lunch"),
        ("a\r\nBcc: b@example.org", "Re: a Bcc: b@example.org"),
        ("", "Re:"),
    ] {
        assert_eq!(reply_subject(subject), expected);
        assert_eq!(subject_key(expected), subject_key(subject), "{subject}");
    }
    let pieces = [
        "Re", "Fwd", ":", "[", "]", " ", "a", "(fwd)", "返信", "http://", "2",
    ];
    for seed in 0..2000 {
        let mut random = fastrand::Rng::with_seed(seed);
        let subject: String = (0..random.usize(..8))
            .map(|_| pieces[random.usize(..pieces.len())])
            .collect();
        let reply = reply_subject(&subject);
        assert_eq!(subject_key(&reply), subject_key(&subject), "{subject:?}");
        assert_eq!(reply_subject(&reply), reply);
    }
}

#[test]
fn references_are_those_of_the_original_and_then_itself() {
    let original = |id: Option<&str>, references: &[&str], in_reply_to: &[&str]| ParsedMessage {
        message_id: id.map(Into::into),
        references: references.iter().map(|id| (*id).into()).collect(),
        in_reply_to: in_reply_to.iter().map(|id| (*id).into()).collect(),
        ..ParsedMessage::default()
    };
    let of = |original| {
        let (id, references) = reply_references(&original);
        (id, references.join(" "))
    };
    let both = |id: &str, references: &str| (id.to_owned(), references.to_owned());
    let threaded = original(Some("<c>"), &["<a>", "<b>"], &["<b>"]);
    assert_eq!(of(threaded), both("c", "a b c"));
    assert_eq!(of(original(Some("<c>"), &[], &["<b>"])), both("c", "b c"));
    assert_eq!(
        of(original(Some("<c>"), &[], &["<a>", "<b>"])),
        both("c", "c")
    );
    assert_eq!(of(original(None, &["<a>"], &["<a>"])), both("", ""));
    assert_eq!(of(original(Some("<a b>"), &["<a>"], &[])), both("", ""));
    let odd = original(
        Some("<c>"),
        &["<a>", "<é>", "<a>", "<c>", "<b\r\nBcc:x>"],
        &[],
    );
    assert_eq!(of(odd), both("c", "a c"));

    for length in [5, 60, 880] {
        let many: Vec<String> = (0..10_000).map(|n| format!("<{n:0>length$}>")).collect();
        let mut huge = original(Some("<last>"), &[], &[]);
        huge.references = many;
        let (_, references) = reply_references(&huge);
        assert_eq!(references[0].trim_start_matches('0'), "");
        assert_eq!(references.last().unwrap(), "last");
        assert!(references[references.len() - 2].ends_with("9999"));
        assert!(references.len() <= 100);
        assert!(references.iter().map(|id| id.len() + 3).sum::<usize>() < 10_000);
        let raw = build_draft(&Draft {
            references: references.clone(),
            ..reply()
        });
        assert_eq!(read_draft(&raw).unwrap().references, references);
    }
}

#[test]
fn the_line_above_a_quote_says_who_and_when_on_the_macs_clock() {
    let grace = person("Grace Hopper", "grace@example.org");
    let at = "2026-12-28T10:04:59Z";
    assert_eq!(attribution(at, 0, Some(&grace)), LINE);
    for (offset, when) in [
        (5 * 3600 + 1800, "28 Dec 2026 at 15:34"),
        (-11 * 3600, "27 Dec 2026 at 23:04"),
        (i32::MAX, "29 Dec 2026 at 10:04"),
    ] {
        let line = attribution(at, offset, Some(&grace));
        assert!(line.starts_with(&format!("On {when}, ")), "{line}");
    }
    let who = |name, address| attribution(at, 0, Some(&person(name, address)));
    assert!(who("", "a@example.org").ends_with(", a@example.org wrote:"));
    assert!(who("a@example.org", "a@example.org").ends_with(", a@example.org wrote:"));
    assert!(who("A\r\nB\u{202e}", "a@example.org").ends_with(", A B <a@example.org> wrote:"));
    assert!(who(&"x".repeat(9000), "a@example.org").len() < 300);
    assert!(attribution(at, 0, None).ends_with(", someone wrote:"));
    attribution("1969-12-31T00:00:00Z", -3600, None);
    attribution("nonsense", 0, None);
}

#[test]
fn people_are_listed_as_they_would_be_typed() {
    let people = [
        person("Ann", "ann@example.org"),
        person("Lee, Bob", "bob@example.org"),
        person("", "cat@example.org"),
        person("dan@example.org", "dan@example.org"),
        person("eve@example.net", "eve@example.org"),
    ];
    let listed = list_people(&people);
    let named: Vec<String> = named_in(&listed).into_iter().map(Result::unwrap).collect();
    let addresses: Vec<&str> = people.iter().map(|p| &p.address[..]).collect();
    assert_eq!(named, addresses, "{listed}");
    assert!(listed.starts_with("Ann <ann@example.org>, \"Lee, Bob\" <bob@example.org>, cat@"));

    // Nobody gets in by what someone else is called, or by an address that isn't one.
    for odd in [
        person("Ann\n, x@example.net", "ann@example.org"),
        person("x@example.net\u{2028}y@example.net;", "ann@example.org"),
        person("\"", "ann@example.org"),
        person("Ann", "ann@example.org, x@example.net"),
        person("Ann", "\"a, x@example.net\"@example.org"),
        person("", "né@example.org"),
    ] {
        let listed = list_people(&[odd.clone(), person("", "bob@example.org")]);
        let named = named_in(&listed);
        assert_eq!(named.len(), 2, "{listed}");
        assert_eq!(named[1], Ok("bob@example.org".into()), "{listed}");
        if odd.address == "ann@example.org" {
            assert_eq!(named[0], Ok(odd.address), "{listed}");
        } else {
            assert!(named[0].is_err(), "{listed}");
        }
    }
}

#[test]
fn a_text_to_quote_is_that_of_the_original_whatever_its_charset() {
    let original = |charset: &str, body: &[u8]| {
        let head = format!("Content-Type: text/plain; charset={charset}\r\n\r\n");
        quotable_text(&[head.as_bytes(), body].concat())
    };
    assert_eq!(original("iso-8859-1", b"caf\xe9"), Some("café".into()));
    assert_eq!(
        original("x-nobody-knows", "café".as_bytes()),
        Some("café".into())
    );
    assert_eq!(original("utf-8", b"  \r\n"), None);
    // A mailing list's footer comes after what it is the footer of.
    let html = "--b\r\nContent-Type: text/html\r\n\r\n<p>Lunch <b>on</b> Friday?</p>\r\n";
    let footer = "--b\r\nContent-Type: text/plain\r\n\r\nThe lunch list\r\n--b--\r\n";
    let listed = format!("Content-Type: multipart/mixed; boundary=b\r\n\r\n{html}{footer}");
    let text = quotable_text(listed.as_bytes()).unwrap();
    let words: Vec<&str> = text.split_whitespace().collect();
    assert_eq!(words.join(" "), "Lunch on Friday? The lunch list");
    // Of two that say the same, it is the plain one.
    let plain = "--c\r\nContent-Type: text/plain\r\n\r\nPlain\r\n";
    let both = format!(
        "Content-Type: multipart/alternative; boundary=c\r\n\r\n{plain}{}--c--\r\n",
        html.replace("--b", "--c")
    );
    assert_eq!(quotable_text(both.as_bytes()).unwrap().trim(), "Plain");
    assert_eq!(quotable_text(b"Content-Type: text/html\r\n\r\n<p>a"), None);
    // A mail app makes one space of a tab, so each goes as far as the next stop.
    let stops = |text: &str| text_as_html(text).replace("&nbsp;", " ");
    assert_eq!(
        stops("a\tb\n\tc\n12345678\td"),
        "a       b<br>        c<br>12345678        d"
    );
    assert!(!text_as_html("a\tb").contains("  "));
    assert_eq!(
        text_as_html(" a  <b>\r\n&"),
        "&nbsp;a &nbsp;&lt;b&gt;<br>&amp;"
    );
}

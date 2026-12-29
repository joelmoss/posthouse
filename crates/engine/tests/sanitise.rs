//! The HTML sanitiser, through its public API.

use std::collections::HashMap;

use posthouse_engine::sanitise::{Options, sanitise_html, sanitise_text};
use uuid::Uuid;

const MESSAGE: Uuid = Uuid::from_u128(0x0193_8f2a_7c41_7d10_9a5e_2b3c_4d5e_6f70);
const CSP: &str = "default-src 'none'; img-src posthouse-part: data:; style-src 'unsafe-inline'";
const CSP_REMOTE: &str = "default-src 'none'; img-src posthouse-part: data: https:; \
     style-src 'unsafe-inline' https:; font-src https:";
const DNS_PREFETCH_OFF: &str = r#"<meta http-equiv="x-dns-prefetch-control" content="off">"#;

fn options() -> Options {
    Options {
        message_id: MESSAGE,
        content_ids: HashMap::new(),
        allow_remote: false,
        for_quote: false,
    }
}

/// Without it, what is for paper or for a phone would be for every screen.
#[test]
fn a_stylesheet_keeps_what_it_is_for() {
    let html = clean("<style media=\"print\">p{color:red}</style>");
    assert!(html.contains("<style media=\"print\">"), "{html}");
    let html = clean("<style media=\"a>b\">p{color:red}</style>");
    assert!(
        html.contains("<style media=\"not all\">p{color:red}</style>"),
        "{html}"
    );
}

fn clean(body: &str) -> String {
    sanitise_html(body, &options()).html
}

/// What the document holds between `<body …>` and `</body>`.
fn body_of(html: &str) -> &str {
    let tag = html.find("<body").expect("a body");
    let start = tag + html[tag..].find('>').expect("a body tag") + 1;
    let end = html.rfind("</body>").expect("a closed body");
    &html[start..end]
}

fn csp_meta(policy: &str) -> String {
    format!(r#"<meta http-equiv="Content-Security-Policy" content="{policy}">"#)
}

// The acceptance criteria.

#[test]
fn removes_scripts_event_handlers_forms_and_javascript_links() {
    let html = clean(
        r#"<p onclick="steal()">Hello</p>
        <img src="cid:none" onload="steal()">
        <script>steal()</script>
        <form action="https://evil.example/login"><input name="password"><button>Sign in</button></form>
        <a href="javascript:steal()">Click</a>"#,
    );
    let body = body_of(&html);

    assert!(body.contains("Hello"));
    for gone in [
        "<script",
        "steal",
        "onclick",
        "onload",
        "<form",
        "<input",
        "Sign in",
        "javascript",
    ] {
        assert!(!body.contains(gone), "{gone:?} is still in {body}");
    }
    assert!(
        body.contains("<a"),
        "the link's text and element stay: {body}"
    );
}

#[test]
fn blocks_remote_images_by_default_and_says_there_were_some() {
    let result = sanitise_html(
        r#"<img src="https://tracker.example/pixel.gif">"#,
        &options(),
    );

    assert!(result.has_remote_content);
    assert!(result.html.contains(&csp_meta(CSP)));
    assert!(!result.html.contains("https:;"));
}

#[test]
fn lets_remote_images_load_when_allowed() {
    let result = sanitise_html(
        r#"<img src="https://example.com/logo.png">"#,
        &Options {
            allow_remote: true,
            ..options()
        },
    );

    assert!(result.has_remote_content);
    assert!(result.html.contains(&csp_meta(CSP_REMOTE)));
    assert!(
        body_of(&result.html).contains(r#"src="https://example.com/logo.png""#),
        "{}",
        result.html
    );
}

#[test]
fn turns_a_cid_image_into_a_posthouse_part_url() {
    let result = sanitise_html(
        r#"<img src="cid:logo@example.com"><img src="cid:other@example.com">"#,
        &Options {
            content_ids: HashMap::from([
                ("<logo@example.com>".to_owned(), "2".to_owned()),
                ("<other@example.com>".to_owned(), "1.3".to_owned()),
            ]),
            ..options()
        },
    );
    let body = body_of(&result.html);

    assert!(
        body.contains(&format!(r#"src="posthouse-part://{MESSAGE}/2""#)),
        "{body}"
    );
    assert!(
        body.contains(&format!(r#"src="posthouse-part://{MESSAGE}/1.3""#)),
        "{body}"
    );
    assert!(!result.has_remote_content);
}

#[test]
fn escapes_a_plain_text_body_and_links_its_urls() {
    let result = sanitise_text("<b>Hi</b> & see https://example.com/a?b=1&c=2 now");
    let body = body_of(&result.html);

    assert!(body.contains("&lt;b&gt;Hi&lt;/b&gt; &amp; see "), "{body}");
    assert!(
        body.contains(
            r#"<a href="https://example.com/a?b=1&amp;c=2" rel="noopener noreferrer">https://example.com/a?b=1&amp;c=2</a> now"#
        ),
        "{body}"
    );
    assert!(!body.contains("<b>"));
    assert!(!result.has_remote_content);
}

#[test]
fn the_csp_comes_first_in_head() {
    for body in [
        "Just text",
        "<p>No head</p>",
        r#"<html><head><meta charset="iso-8859-1"><meta http-equiv="Content-Security-Policy" content="default-src *"><title>T</title></head><body>Hi</body></html>"#,
    ] {
        let html = clean(body);
        let prefix = format!(
            "<!DOCTYPE html><html><head>{}{DNS_PREFETCH_OFF}",
            csp_meta(CSP)
        );

        assert!(html.starts_with(&prefix), "{html}");
        assert_eq!(html.matches("Content-Security-Policy").count(), 1, "{html}");
        assert!(!html.contains("default-src *"));
        assert!(!html.contains("iso-8859-1"));
    }
}

#[test]
fn a_plain_text_body_gets_the_same_csp_first() {
    let html = sanitise_text("Hello").html;

    assert!(html.starts_with(&format!("<!DOCTYPE html><html><head>{}", csp_meta(CSP))));
}

#[test]
fn allowing_remote_content_lets_https_images_styles_and_fonts_load() {
    let allowed = sanitise_html(
        "<p>Hi</p>",
        &Options {
            allow_remote: true,
            ..options()
        },
    );

    assert!(
        allowed.html.contains(&csp_meta(CSP_REMOTE)),
        "{}",
        allowed.html
    );
    assert!(clean("<p>Hi</p>").contains(&csp_meta(CSP)));
}

// The source body's own attributes.

#[test]
fn keeps_the_source_body_attributes_on_the_output_body() {
    let html = clean(
        r##"<html><head></head><body bgcolor="#eeeeee" style="margin:0;background:#123" onload="steal()"><p>Hi</p></body></html>"##,
    );

    assert!(
        html.contains(r##"<body bgcolor="#eeeeee" style="margin:0;background:#123">"##),
        "{html}"
    );
}

#[test]
fn a_remote_body_background_is_remote_content() {
    let result = sanitise_html(
        r#"<body background="http://example.com/bg.png"><p>Hi</p></body>"#,
        &Options {
            allow_remote: true,
            ..options()
        },
    );

    assert!(result.has_remote_content);
    assert!(
        result
            .html
            .contains(r#"<body background="https://example.com/bg.png">"#),
        "{}",
        result.html
    );
}

#[test]
fn a_body_tag_inside_a_style_element_is_not_read() {
    let html = clean(r#"<style>/* <body bgcolor="red"> */</style><p>Hi</p>"#);

    assert!(html.contains("<body>"), "{html}");
}

// The allow-list.

#[test]
fn elements_dropped_with_their_content_leave_nothing_behind() {
    let body = body_of(&clean(
        r#"<html><head><title>Newsletter</title></head><body><noscript><img src="https://example.com/a.png"></noscript><iframe src="https://example.com">fallback</iframe><p>Hi</p></body></html>"#,
    ))
    .to_owned();

    assert_eq!(body, "<p>Hi</p>");
}

#[test]
fn keeps_what_email_layout_needs() {
    let body = body_of(&clean(
        r##"<style>.x { color: red }</style>
        <table width="600" cellpadding="0" cellspacing="0" border="0" bgcolor="#ffffff" align="center">
        <tr><td class="x" style="padding: 4px" valign="top"><font color="#333" face="Arial" size="2">Hi</font></td></tr>
        </table>"##,
    ))
    .to_owned();

    for kept in [
        "<style>.x { color: red }</style>",
        r#"width="600""#,
        r#"cellpadding="0""#,
        r##"bgcolor="#ffffff""##,
        r#"class="x""#,
        r#"style="padding: 4px""#,
        r#"valign="top""#,
        r#"face="Arial""#,
    ] {
        assert!(body.contains(kept), "{kept:?} is missing from {body}");
    }
}

#[test]
fn keeps_a_style_element_from_the_input_head() {
    let body = body_of(&clean(
        "<html><head><style>p { margin: 0 }</style></head><body><p>Hi</p></body></html>",
    ))
    .to_owned();

    assert!(body.contains("<style>p { margin: 0 }</style>"), "{body}");
}

// Links.

#[test]
fn links_keep_their_targets() {
    let body = body_of(&clean(
        r##"<a href="https://example.com/x?a=1">web</a>
        <a href="mailto:joel@example.com">mail</a>
        <a href="tel:+441234567890">call</a>
        <a href="#top">top</a>
        <a name="top">here</a>"##,
    ))
    .to_owned();

    for href in [
        r#"href="https://example.com/x?a=1""#,
        r#"href="mailto:joel@example.com""#,
        r#"href="tel:+441234567890""#,
        r##"href="#top""##,
        r#"name="top""#,
    ] {
        assert!(body.contains(href), "{href} is missing from {body}");
    }
    assert!(body.contains(r#"rel="noopener noreferrer""#));
}

#[test]
fn links_lose_unsafe_and_image_only_schemes() {
    let body = body_of(&clean(
        r#"<a href="data:text/html,<script>x()</script>">a</a>
        <a href="cid:logo@example.com">b</a>
        <a href="posthouse-part://other/2">c</a>
        <a href="JaVa&#09;ScRiPt:x()">d</a>
        <a href="/relative/path">e</a>
        <a href="vbscript:x()">f</a>"#,
    ))
    .to_owned();

    assert!(!body.contains("href"), "{body}");
}

#[test]
fn links_never_count_as_remote_content() {
    assert!(
        !sanitise_html(r#"<a href="https://example.com">x</a>"#, &options()).has_remote_content
    );
}

// Images.

#[test]
fn a_cid_matches_whatever_its_case_brackets_or_encoding() {
    let result = sanitise_html(
        r#"<img src="CID:Logo%40Example.com"><img src="cid:<logo@example.com>">"#,
        &Options {
            content_ids: HashMap::from([(" <logo@EXAMPLE.com> ".to_owned(), "2".to_owned())]),
            ..options()
        },
    );

    assert_eq!(
        body_of(&result.html)
            .matches(&format!(r#"src="posthouse-part://{MESSAGE}/2""#))
            .count(),
        2,
        "{}",
        result.html
    );
}

#[test]
fn a_cid_with_no_part_is_dropped() {
    let result = sanitise_html(
        r#"<img alt="logo" src="cid:missing@example.com">"#,
        &Options {
            content_ids: HashMap::from([("logo@example.com".to_owned(), "2".to_owned())]),
            ..options()
        },
    );
    let body = body_of(&result.html);

    assert!(body.contains(r#"<img alt="logo">"#), "{body}");
}

#[test]
fn a_cid_escape_must_be_two_hex_digits() {
    let result = sanitise_html(
        r#"<img src="cid:a%+1">"#,
        &Options {
            content_ids: HashMap::from([("a\u{1}".to_owned(), "2".to_owned())]),
            ..options()
        },
    );

    assert!(
        !result.html.contains("posthouse-part://"),
        "{}",
        result.html
    );
}

#[test]
fn a_cid_naming_a_malformed_part_is_dropped() {
    let result = sanitise_html(
        r#"<img src="cid:logo">"#,
        &Options {
            content_ids: HashMap::from([("logo".to_owned(), "2/../../other".to_owned())]),
            ..options()
        },
    );

    assert!(
        !result.html.contains("posthouse-part://"),
        "{}",
        result.html
    );
}

#[test]
fn images_keep_data_urls_and_lose_other_schemes() {
    let body = body_of(&clean(
        r#"<img alt="a" src="data:image/png;base64,iVBORw0KGgo=">
        <img alt="b" src="data:text/html,hi">
        <img alt="c" src="posthouse-part://0193/2">
        <img alt="d" src="javascript:x()">
        <img alt="e" src="file:///etc/passwd">
        <img alt="f" src="images/logo.png">"#,
    ))
    .to_owned();

    assert!(
        body.contains(r#"src="data:image/png;base64,iVBORw0KGgo=""#),
        "{body}"
    );
    assert_eq!(body.matches("src=").count(), 1, "{body}");
}

#[test]
fn finds_remote_content_wherever_an_image_can_come_from() {
    for body in [
        r#"<img src="http://example.com/a.png">"#,
        r#"<img src="//example.com/a.png">"#,
        r#"<img srcset="https://example.com/a.png 1x, https://example.com/b.png 2x">"#,
        r#"<table background="https://example.com/bg.png"><tr><td>x</td></tr></table>"#,
        r#"<p style="background-image: url('https://example.com/bg.png')">x</p>"#,
        r#"<div style="background: URL(//example.com/bg.png)">x</div>"#,
        r#"<style>.x { background: url("https://example.com/bg.png") }</style>"#,
        r#"<style>@import url(https://example.com/more.css);</style>"#,
        r#"<p style='background-image: image-set("https://example.com/a.png" 1x)'>x</p>"#,
        r#"<p style='background-image: -webkit-image-set("//example.com/a.png" 1x)'>x</p>"#,
        r#"<p style='background: url(/* x */ "//example.com/a.png")'>x</p>"#,
        r#"<p style="background: url(\68ttps://example.com/a.png)">x</p>"#,
        r#"<p style="background: url(\2f\2f example.com/a.png)">x</p>"#,
        r#"<p style="background: url(https:example.com/a.png)">x</p>"#,
    ] {
        assert!(sanitise_html(body, &options()).has_remote_content, "{body}");
    }
}

#[test]
fn removed_elements_never_count_as_remote_content() {
    for body in [
        r#"<link rel="stylesheet" href="https://example.com/a.css">"#,
        r#"<iframe src="https://example.com/"></iframe>"#,
        r#"<script src="https://example.com/a.js"></script>"#,
        r#"<video poster="https://example.com/a.png"></video>"#,
        r#"<form style="background: url(https://example.com/a.png)"></form>"#,
        r#"<p title="url(https://example.com/a.png)">x</p>"#,
        r#"<p>&lt;style&gt;url(https://example.com/a.png)&lt;/style&gt;</p>"#,
        r#"<img src="cid:x" srcset="data:image/png;base64,AA== 2x">"#,
        r#"<p style='content: "\201C"'>x</p>"#,
        r#"<p title="<style>url(https://example.com/a.png)</style>">x</p>"#,
    ] {
        let result = sanitise_html(body, &options());
        assert!(!result.has_remote_content, "{body} gave {}", result.html);
    }
}

#[test]
fn protocol_relative_and_http_images_become_https() {
    let body = body_of(&clean(
        r#"<img src="//example.com/a.png"><img src="HTTP://example.com/b.png">"#,
    ))
    .to_owned();

    assert!(
        body.contains(r#"src="https://example.com/a.png""#),
        "{body}"
    );
    assert!(
        body.contains(r#"src="https://example.com/b.png""#),
        "{body}"
    );
}

#[test]
fn srcset_keeps_only_the_candidates_it_can_show() {
    let srcset = r#"<img srcset="cid:logo 1x, http://example.com/b.png 3x">"#;
    let with = |allow_remote| {
        sanitise_html(
            srcset,
            &Options {
                content_ids: HashMap::from([("logo".to_owned(), "2".to_owned())]),
                allow_remote,
                ..options()
            },
        )
    };

    let allowed = with(true);
    assert!(
        allowed.html.contains(&format!(
            r#"srcset="posthouse-part://{MESSAGE}/2 1x, https://example.com/b.png 3x""#
        )),
        "{}",
        allowed.html
    );

    let blocked = with(false);
    assert!(blocked.has_remote_content);
    assert!(
        blocked
            .html
            .contains(&format!(r#"srcset="posthouse-part://{MESSAGE}/2 1x""#)),
        "{}",
        blocked.html
    );
}

#[test]
fn srcset_is_dropped_when_only_remote_candidates_are_blocked() {
    let result = sanitise_html(
        r#"<img alt="a" srcset="https://example.com/a.png 2x">"#,
        &options(),
    );

    assert!(result.has_remote_content);
    assert!(
        body_of(&result.html).contains(r#"<img alt="a">"#),
        "{}",
        result.html
    );
}

#[test]
fn srcset_splits_only_on_html_whitespace() {
    let result = sanitise_html(
        "<img srcset=\"https://example.com/a\u{a0}b.png 2x\">",
        &Options {
            allow_remote: true,
            ..options()
        },
    );

    assert!(
        result
            .html
            .contains(r#"srcset="https://example.com/a&nbsp;b.png 2x""#),
        "{}",
        result.html
    );
}

// cid: in CSS.

#[test]
fn rewrites_cid_urls_in_css() {
    let result = sanitise_html(
        r#"<style>.x { background: URL( 'CID:bg@example.com' ) } .y { background: url(cid:gone) }</style>
        <p style="background-image: url(&quot;cid:bg@example.com&quot;)">x</p>"#,
        &Options {
            content_ids: HashMap::from([("<bg@example.com>".to_owned(), "1.2".to_owned())]),
            ..options()
        },
    );
    let body = body_of(&result.html);
    let part = format!("posthouse-part://{MESSAGE}/1.2");

    assert!(
        body.contains(&format!(r#".x {{ background: url("{part}") }}"#)),
        "{body}"
    );
    assert!(body.contains(".y { background: url() }"), "{body}");
    assert!(
        body.contains(&format!(
            r#"style="background-image: url(&quot;{part}&quot;)""#
        )),
        "{body}"
    );
    assert!(!body.contains("cid:"), "{body}");
    assert!(!result.has_remote_content);
}

#[test]
fn css_in_an_attribute_value_is_not_rewritten() {
    let title = "<style>url(cid:logo) onmouseover=steal() </style>";
    let result = sanitise_html(
        &format!(r#"<p title="{title}">x</p>"#),
        &Options {
            content_ids: HashMap::from([("logo".to_owned(), "2".to_owned())]),
            ..options()
        },
    );

    assert!(
        body_of(&result.html)
            .contains(r#"title="&lt;style&gt;url(cid:logo) onmouseover=steal() &lt;/style&gt;""#),
        "{}",
        result.html
    );
}

// Plain text.

#[test]
fn plain_text_keeps_its_line_breaks() {
    let html = sanitise_text("one\ntwo\n\nthree").html;

    assert!(html.contains("white-space: pre-wrap"), "{html}");
    assert!(body_of(&html).contains("one\ntwo\n\nthree"));
}

#[test]
fn plain_text_links_email_addresses_and_only_web_urls() {
    let body =
        body_of(&sanitise_text("Mail joel@example.com, or ftp://example.com/c").html).to_owned();

    assert!(
        body.contains(
            r#"<a href="mailto:joel@example.com" rel="noopener noreferrer">joel@example.com</a>,"#
        ),
        "{body}"
    );
    assert!(body.contains("ftp://example.com/c"));
    assert!(!body.contains(r#"href="ftp"#), "{body}");
}

#[test]
fn plain_text_never_links_a_script_url() {
    let body = body_of(&sanitise_text("javascript://%0aalert(1)").html).to_owned();

    assert!(!body.contains("<a"), "{body}");
}

#[test]
fn a_style_of_endless_unclosed_urls_is_read_in_linear_time() {
    // Read again from each `url(`, this text takes minutes.
    for open in ["url(", "url(\"", "url( x "] {
        let style = open.repeat(50_000);
        let started = std::time::Instant::now();
        sanitise_html(&format!("<div style='{style}'>x</div>"), &options());
        sanitise_html(&format!("<style>{style}</style>"), &options());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{open:?} took {:?}",
            started.elapsed()
        );
    }
}

#[test]
fn many_body_tags_are_read_in_linear_time() {
    // Checked against every attribute seen so far, these take minutes.
    let body: String = (0..100_000).map(|n| format!("<body x{n:06}>")).collect();
    let started = std::time::Instant::now();
    sanitise_html(&body, &options());
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
}

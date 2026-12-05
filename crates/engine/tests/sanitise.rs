//! The HTML sanitiser, through its public API.

use std::collections::HashMap;

use posthouse_engine::sanitise::{Options, sanitise_html, sanitise_text};
use uuid::Uuid;

const MESSAGE: Uuid = Uuid::from_u128(0x0193_8f2a_7c41_7d10_9a5e_2b3c_4d5e_6f70);
const CSP: &str = "default-src 'none'; img-src posthouse-part: data:; style-src 'unsafe-inline'";
const CSP_REMOTE: &str =
    "default-src 'none'; img-src posthouse-part: data: https:; style-src 'unsafe-inline'";

fn options() -> Options {
    Options {
        message_id: MESSAGE,
        content_ids: HashMap::new(),
        allow_remote: false,
    }
}

fn clean(body: &str) -> String {
    sanitise_html(body, &options()).html
}

/// What the document holds between `<body>` and `</body>`.
fn body_of(html: &str) -> &str {
    let start = html.find("<body>").expect("a body") + "<body>".len();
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
        let prefix = format!("<!DOCTYPE html><html><head>{}", csp_meta(CSP));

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

// The allow-list.

#[test]
fn removes_embedded_documents_base_and_meta() {
    let body = body_of(&clean(
        r#"<base href="https://evil.example/"><meta http-equiv="refresh" content="0;url=https://evil.example">
        <iframe src="https://evil.example">fallback</iframe>
        <object data="https://evil.example/x.swf">object text</object>
        <embed src="https://evil.example/x.swf">
        <p>Kept</p>"#,
    ))
    .to_owned();

    for gone in [
        "<base",
        "<meta",
        "<iframe",
        "<object",
        "<embed",
        "evil",
        "fallback",
        "object text",
    ] {
        assert!(!body.contains(gone), "{gone:?} is still in {body}");
    }
    assert!(body.contains("<p>Kept</p>"));
}

#[test]
fn a_removed_title_does_not_leak_into_the_body() {
    let body = body_of(&clean(
        "<html><head><title>Newsletter</title></head><body>Hi</body></html>",
    ))
    .to_owned();

    assert!(!body.contains("Newsletter"), "{body}");
}

#[test]
fn noscript_markup_does_not_leak_into_the_body_as_text() {
    let body = body_of(&clean(
        r#"<noscript><img src="https://example.com/a.png"></noscript><p>Hi</p>"#,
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
        <a href="#top">top</a>"##,
    ))
    .to_owned();

    for href in [
        r#"href="https://example.com/x?a=1""#,
        r#"href="mailto:joel@example.com""#,
        r#"href="tel:+441234567890""#,
        r##"href="#top""##,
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
    ] {
        let result = sanitise_html(body, &options());
        assert!(!result.has_remote_content, "{body} gave {}", result.html);
    }
}

#[test]
fn a_link_element_is_removed() {
    let html = clean(r#"<link rel="stylesheet" href="https://example.com/a.css"><p>x</p>"#);

    assert!(!html.contains("<link"), "{html}");
}

#[test]
fn a_protocol_relative_image_becomes_https() {
    let body = body_of(&clean(r#"<img src="//example.com/a.png">"#)).to_owned();

    assert!(
        body.contains(r#"src="https://example.com/a.png""#),
        "{body}"
    );
}

#[test]
fn srcset_keeps_only_the_candidates_it_can_show() {
    let result = sanitise_html(
        r#"<img srcset="cid:logo 1x, javascript:x() 2x, https://example.com/b.png 3x">"#,
        &Options {
            content_ids: HashMap::from([("logo".to_owned(), "2".to_owned())]),
            ..options()
        },
    );
    let body = body_of(&result.html);

    assert!(
        body.contains(&format!(
            r#"srcset="posthouse-part://{MESSAGE}/2 1x, https://example.com/b.png 3x""#
        )),
        "{body}"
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
fn plain_text_links_addresses_and_stops_urls_at_punctuation() {
    let body = body_of(&sanitise_text(
        "Mail joel@example.com, or see <https://example.com/a>. (https://example.com/b), ftp://example.com/c",
    )
    .html)
    .to_owned();

    assert!(
        body.contains(
            r#"<a href="mailto:joel@example.com" rel="noopener noreferrer">joel@example.com</a>,"#
        ),
        "{body}"
    );
    assert!(body.contains(r#"&lt;<a href="https://example.com/a" rel="noopener noreferrer">https://example.com/a</a>&gt;."#), "{body}");
    assert!(body.contains(r#"(<a href="https://example.com/b" rel="noopener noreferrer">https://example.com/b</a>),"#), "{body}");
    assert!(body.contains("ftp://example.com/c"));
    assert!(!body.contains(r#"href="ftp"#), "{body}");
}

#[test]
fn plain_text_never_links_a_script_url() {
    let body = body_of(&sanitise_text("javascript://%0aalert(1)").html).to_owned();

    assert!(!body.contains("<a"), "{body}");
}

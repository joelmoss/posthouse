//! Turns the message a reply answers into what is quoted under it (docs/engine.md, "Replies").
//! Pure, with no I/O.
//!
//! The original is a stranger's. Its HTML goes to others with the person's own words above it, so
//! none of its CSS may reach those: its stylesheets are inlined on its elements, and only what
//! can't leave the quote is kept of its styles.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use ammonia::Url;
use css_inline::{CssInliner, KeepUninlinedCss, TagHandling};
use cssparser::{Delimiter, ParseError, Parser, ToCss, Token};
use posthouse_mime::{
    BodyText, Draft, Picture, Quote, decode_part, encoded_len, frame_draft, html_to_text,
    quotable_text, text_as_html,
};
use posthouse_protocol::MAX_RAW_BYTES;
use uuid::Uuid;

use crate::sanitise::{
    Options, PART_SCHEME, Sanitised, clean_body_attributes, is_safe_link, mail_builder,
    sanitise_html,
};

/// How much of the largest message a quote leaves for what is typed above it, in bytes.
const SPARE: u64 = 1024 * 1024;
/// How much is quoted of an original that is longer than that by itself, in bytes of its text.
const TEXT_KEPT: usize = 4 * 1024 * 1024;
/// How many selectors times how many elements are matched with each other. Past this the original is
/// quoted without its stylesheets, or a crafted one could take minutes.
const MOST_MATCHED: usize = 20_000_000;

/// How many elements can be in one another. Taking an original apart takes four times as long for
/// each twice as many: a third of a second for a thread of 5,000 quotes in quotes, and minutes for
/// a crafted one. Past this only its text is quoted.
const DEEPEST: usize = 10_000;

/// CSS properties kept in a quote. None can move anything out of it, or paint outside it.
const PROPERTIES: &[&str] = &[
    "align-content",
    "align-items",
    "align-self",
    "background",
    "background-color",
    "background-image",
    "background-position",
    "background-repeat",
    "background-size",
    "border",
    "border-bottom",
    "border-bottom-color",
    "border-bottom-left-radius",
    "border-bottom-right-radius",
    "border-bottom-style",
    "border-bottom-width",
    "border-collapse",
    "border-color",
    "border-left",
    "border-left-color",
    "border-left-style",
    "border-left-width",
    "border-radius",
    "border-right",
    "border-right-color",
    "border-right-style",
    "border-right-width",
    "border-spacing",
    "border-style",
    "border-top",
    "border-top-color",
    "border-top-left-radius",
    "border-top-right-radius",
    "border-top-style",
    "border-top-width",
    "border-width",
    "box-sizing",
    "caption-side",
    "clear",
    "color",
    "direction",
    "display",
    "empty-cells",
    "flex",
    "flex-basis",
    "flex-direction",
    "flex-flow",
    "flex-grow",
    "flex-shrink",
    "flex-wrap",
    "float",
    "font",
    "font-family",
    "font-size",
    "font-stretch",
    "font-style",
    "font-variant",
    "font-weight",
    "gap",
    "height",
    "hyphens",
    "justify-content",
    "letter-spacing",
    "line-height",
    "list-style",
    "list-style-position",
    "list-style-type",
    "margin",
    "margin-bottom",
    "margin-left",
    "margin-right",
    "margin-top",
    "max-height",
    "max-width",
    "min-height",
    "min-width",
    "mso-hide",
    "mso-line-height-rule",
    "mso-padding-alt",
    "mso-table-lspace",
    "mso-table-rspace",
    "object-fit",
    "opacity",
    "overflow",
    "overflow-wrap",
    "overflow-x",
    "overflow-y",
    "padding",
    "padding-bottom",
    "padding-left",
    "padding-right",
    "padding-top",
    "table-layout",
    "text-align",
    "text-decoration",
    "text-decoration-color",
    "text-decoration-line",
    "text-decoration-style",
    "text-indent",
    "text-overflow",
    "text-transform",
    "unicode-bidi",
    "vertical-align",
    "visibility",
    "white-space",
    "width",
    "word-break",
    "word-spacing",
    "word-wrap",
];

/// CSS functions kept in their values, besides `url()`.
const FUNCTIONS: &[&str] = &[
    "calc",
    "hsl",
    "hsla",
    "linear-gradient",
    "radial-gradient",
    "rgb",
    "rgba",
];

/// The original as a reply quotes it.
#[derive(Debug)]
pub(crate) struct Quoted {
    pub(crate) quote: Quote,
    /// Which part of the original each of the quote's pictures is, in order.
    pub(crate) parts: Vec<String>,
    /// Whether anything it showed was left out, since the reply would be too large with it.
    pub(crate) is_shortened: bool,
}

/// What each picture shown is called in the reply, by its part in the original.
type Shown = HashMap<String, String>;

/// Quotes the original, whose Message this is. Its pictures are called something at `domain`.
///
/// If it is so large that the reply couldn't be sent, its largest pictures stay behind, then its
/// layout, then the end of its text.
pub(crate) fn quote(message_id: Uuid, raw: &[u8], attribution: &str, domain: &str) -> Quoted {
    let body = posthouse_mime::body(raw);
    let own_text = quotable_text(raw);
    let html = match body.text {
        BodyText::Html(html) => html,
        BodyText::Text(text) => {
            return without_layout(attribution, &own_text.unwrap_or(text));
        }
    };
    if depth(&html) > DEEPEST {
        return without_layout(
            attribution,
            &own_text.unwrap_or_else(|| html_to_text(&html)),
        );
    }
    let options = Options {
        message_id,
        content_ids: body.content_ids.clone().into_iter().collect(),
        allow_remote: false,
        for_quote: true,
    };
    let inlined = inline_css(&sanitise_html(&html, &options).html);
    let mut pictures: Vec<(String, Picture, u64)> = parts_shown(&inlined, message_id)
        .into_iter()
        .filter_map(|part| {
            let decoded = decode_part(raw, part).filter(|d| is_picture(&d.content_type))?;
            let picture = Picture {
                content_id: format!("{}@{domain}", Uuid::new_v4()),
                content_type: decoded.content_type,
            };
            // Its size is all that is needed from here on.
            Some((part.to_owned(), picture, decoded.body.len() as u64))
        })
        .collect();
    let mut is_shortened = false;
    loop {
        let shown = pictures
            .iter()
            .map(|(part, picture, _)| (part.clone(), picture.content_id.clone()))
            .collect();
        let html = contain(&inlined, message_id, shown);
        // One can be named only by a style that wasn't kept.
        pictures.retain(|(_, picture, _)| html.contains(&format!("cid:{}", picture.content_id)));
        let text = own_text.clone().unwrap_or_else(|| html_to_text(&html));
        let named = pictures.iter().map(|(_, picture, _)| picture.clone());
        let quote = Quote::new(attribution, &text, &html, named.collect());
        let sizes = pictures.iter().map(|(_, _, size)| *size);
        if fits(&quote, sizes) {
            let parts = pictures.into_iter().map(|(part, ..)| part).collect();
            return Quoted {
                quote,
                parts,
                is_shortened,
            };
        }
        is_shortened = true;
        let largest = (0..pictures.len()).max_by_key(|&at| pictures[at].2);
        match largest {
            Some(at) => drop(pictures.remove(at)),
            None => {
                return Quoted {
                    is_shortened,
                    ..without_layout(attribution, &text)
                };
            }
        }
    }
}

/// About how many elements of the HTML are in one another. Those that end by themselves when another
/// begins aren't counted, since much mail never ends them.
fn depth(html: &str) -> usize {
    const END_THEMSELVES: &[&str] = &[
        "area", "base", "br", "col", "dd", "dt", "embed", "hr", "img", "input", "li", "link",
        "meta", "option", "p", "param", "source", "tbody", "td", "th", "thead", "tr", "wbr",
    ];
    let (mut depth, mut deepest) = (0_usize, 0);
    for tag in html.split('<').skip(1) {
        let (is_end, name) = match tag.strip_prefix('/') {
            Some(name) => (true, name),
            None => (false, tag),
        };
        let end = name.find(|c: char| !c.is_ascii_alphanumeric());
        let name = &name[..end.unwrap_or(name.len())];
        if name.is_empty()
            || END_THEMSELVES
                .iter()
                .any(|own| own.eq_ignore_ascii_case(name))
        {
            continue;
        }
        depth = if is_end {
            depth.saturating_sub(1)
        } else {
            depth + 1
        };
        deepest = deepest.max(depth);
    }
    deepest
}

/// A quote of the text alone, or of as much as fits.
fn without_layout(attribution: &str, text: &str) -> Quoted {
    let text = text.trim_end();
    let of = |text| Quote::new(attribution, text, &text_as_html(text), Vec::new());
    let mut quote = of(text);
    let is_shortened = !fits(&quote, std::iter::empty());
    if is_shortened {
        quote = of(&text[..text.floor_char_boundary(TEXT_KEPT)]);
    }
    Quoted {
        quote,
        parts: Vec::new(),
        is_shortened,
    }
}

/// Whether a reply with this quote, and pictures of these sizes, can be sent.
fn fits(quote: &Quote, pictures: impl Iterator<Item = u64>) -> bool {
    let draft = Draft {
        quote: Some(quote.clone()),
        ..Draft::default()
    };
    let round_them = frame_draft(&draft, &[]).bytes.len() as u64;
    round_them + pictures.map(encoded_len).sum::<u64>() <= MAX_RAW_BYTES as u64 - SPARE
}

/// The parts of the Message that the sanitised HTML shows, each once, in order.
fn parts_shown(html: &str, message_id: Uuid) -> Vec<&str> {
    let own = format!("{PART_SCHEME}://{message_id}/");
    let mut seen = HashSet::new();
    html.match_indices(&own)
        .map(|(at, _)| {
            let part = &html[at + own.len()..];
            let end = part.find(|c: char| c != '.' && !c.is_ascii_digit());
            &part[..end.unwrap_or(part.len())]
        })
        .filter(|part| seen.insert(*part))
        .collect()
}

/// Some mail apps say of every part that it is just bytes.
fn is_picture(content_type: &str) -> bool {
    content_type.starts_with("image/") || content_type == "application/octet-stream"
}

/// What a reply quotes, made safe again to be shown under what is typed. Each picture is a part of
/// the draft that the app calls `draft`, numbered from 1.
pub(crate) fn show(quote: &Quote, draft: Uuid) -> Sanitised {
    let pictures = (1..).zip(&quote.pictures);
    sanitise_html(
        &quote.html,
        &Options {
            message_id: draft,
            content_ids: pictures
                .map(|(number, picture)| (picture.content_id.clone(), i32::to_string(&number)))
                .collect(),
            allow_remote: false,
            for_quote: false,
        },
    )
}

/// The document with the CSS of its `<style>` elements on the elements it is for, and with neither
/// those nor any class or ID. It loads no other stylesheet: `<link>` has gone, and the crate is built
/// with nothing that could.
fn inline_css(html: &str) -> String {
    let sheets = html.split("<style").skip(1);
    let selectors: usize = sheets
        .filter_map(|rest| rest.split("</style").next())
        .map(|css| css.matches(['{', ',']).count())
        .sum();
    let elements = html.matches('<').count();
    let options = CssInliner::options()
        .link_tags(TagHandling::Remove)
        .keep_uninlined_css(KeepUninlinedCss::None)
        .keep_classes(false)
        .keep_ids(false)
        .keep_important(false)
        .resolve_css_variables(true);
    if selectors.saturating_mul(elements) > MOST_MATCHED {
        return html.to_owned();
    }
    let inlined = options.build().inline(html);
    inlined.unwrap_or_else(|_| {
        // It says so only of a stylesheet to be loaded, and none is.
        tracing::error!("couldn't inline the CSS of a message");
        html.to_owned()
    })
}

/// The body of the document, with nothing in it that can show outside it.
fn contain(html: &str, message_id: Uuid, shown: Shown) -> String {
    let own = format!("{PART_SCHEME}://{message_id}/");
    let url = move |url: &str| -> Option<String> {
        if let Some(part) = url.strip_prefix(&own) {
            return shown.get(part).map(|id| format!("cid:{id}"));
        }
        let is_data = url
            .get(..11)
            .is_some_and(|s| s.eq_ignore_ascii_case("data:image/"));
        let is_remote =
            || Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
        (is_data || is_remote()).then(|| url.to_owned())
    };
    let mut builder = mail_builder();
    builder
        .add_url_schemes(&[PART_SCHEME])
        .rm_tags(&["style"])
        .add_clean_content_tags(&["style"])
        .attribute_filter(
            move |element, attribute, value| match (element, attribute) {
                (_, "class" | "id" | "cite" | "srcset") => None,
                ("a", "href") => is_safe_link(value).then(|| value.into()),
                ("img", "src") | (_, "background") => url(value).map(Cow::Owned),
                (_, "style") => {
                    let css = contained_css(value, &url);
                    (!css.is_empty()).then_some(Cow::Owned(css))
                }
                _ => Some(value.into()),
            },
        );
    let body = builder.clean(html).to_string();
    let attributes = clean_body_attributes(&builder, html);
    if attributes.is_empty() {
        body
    } else {
        format!("<div{attributes}>{body}</div>")
    }
}

/// The declarations of a `style` attribute that can't reach out of the element's own quote.
fn contained_css(css: &str, url: &impl Fn(&str) -> Option<String>) -> String {
    let mut parser = Parser::new(css);
    let mut kept = String::with_capacity(css.len());
    while !parser.is_exhausted() {
        let one = parser.parse_until_after(Delimiter::Semicolon, |input| declaration(input, url));
        if let Ok(one) = one {
            if !kept.is_empty() {
                kept.push(';');
            }
            kept.push_str(&one);
        }
    }
    kept
}

fn declaration(
    input: &mut Parser<'_>,
    url: &impl Fn(&str) -> Option<String>,
) -> Result<String, ParseError<()>> {
    let name = input.expect_ident()?.to_ascii_lowercase();
    if !PROPERTIES.contains(&&*name) {
        return Err(ParseError::unexpected_token());
    }
    input.expect_colon()?;
    input.skip_whitespace();
    let mut declaration = format!("{name}:");
    // One below nought would draw what it is on up and over what is above.
    let is_margin = name.starts_with("margin");
    value(input, is_margin, url, &mut declaration)?;
    Ok(declaration.trim_end().to_owned())
}

/// Copies the tokens of a value, or fails at the first that isn't kept in one.
fn value(
    input: &mut Parser<'_>,
    is_margin: bool,
    url: &impl Fn(&str) -> Option<String>,
    onto: &mut String,
) -> Result<(), ParseError<()>> {
    let refused = || Err(ParseError::unexpected_token());
    // With no quotes, so that a `cid:` is found where it is looked for in HTML too.
    let push_url = |named: &str, onto: &mut String| match url(named) {
        Some(url) if url.starts_with("cid:") => {
            onto.push_str(&format!("url({url})"));
            Ok(())
        }
        Some(url) => {
            Token::Function("url".into())
                .to_css(onto)
                .and_then(|()| Token::QuotedString(url.into()).to_css(onto))
                .map_err(|_| ParseError::unexpected_token())?;
            onto.push(')');
            Ok(())
        }
        None => refused(),
    };
    while let Ok(token) = input.next_including_whitespace() {
        let token = token.clone();
        match &token {
            Token::WhiteSpace(_) => onto.push(' '),
            Token::UnquotedUrl(named) => push_url(named, onto)?,
            Token::Function(name) if name.eq_ignore_ascii_case("url") => {
                let named = input.parse_nested_block(|input| {
                    let named = input.expect_string_cloned()?;
                    input.expect_exhausted()?;
                    Ok::<_, ParseError<()>>(named)
                })?;
                push_url(&named, onto)?;
            }
            Token::Function(name)
                if !is_margin && FUNCTIONS.contains(&&*name.to_ascii_lowercase()) =>
            {
                push_token(&token, onto)?;
                input.parse_nested_block(|input| value(input, false, url, onto))?;
                onto.push(')');
            }
            Token::ParenthesisBlock if !is_margin => {
                push_token(&token, onto)?;
                input.parse_nested_block(|input| value(input, false, url, onto))?;
                onto.push(')');
            }
            Token::Number { value, .. } | Token::Dimension { value, .. }
                if is_margin && *value < 0.0 =>
            {
                return refused();
            }
            Token::Percentage { unit_value, .. } if is_margin && *unit_value < 0.0 => {
                return refused();
            }
            Token::Ident(_)
            | Token::Hash(_)
            | Token::IDHash(_)
            | Token::QuotedString(_)
            | Token::Number { .. }
            | Token::Percentage { .. }
            | Token::Dimension { .. }
            | Token::Delim(_)
            | Token::Comma => push_token(&token, onto)?,
            _ => return refused(),
        }
    }
    Ok(())
}

fn push_token(token: &Token<'_>, onto: &mut String) -> Result<(), ParseError<()>> {
    let pushed = token.to_css(onto);
    pushed.map_err(|_| ParseError::unexpected_token())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const LINE: &str = "On 28 Dec 2026 at 10:04, Grace wrote:";
    const PNG: &str = "iVBORw0KGgo=";

    fn quoted(raw: &str) -> Quoted {
        quote(Uuid::nil(), raw.as_bytes(), LINE, "example.com")
    }

    fn html(body: &str) -> String {
        quoted(&format!("Content-Type: text/html\r\n\r\n{body}"))
            .quote
            .html
    }

    fn with_parts(body: &str, parts: &[(&str, &str, &str)]) -> String {
        let mut raw = format!(
            "Content-Type: multipart/related; boundary=b\r\n\r\n\
             --b\r\nContent-Type: text/html\r\n\r\n{body}\r\n"
        );
        for (id, kind, holds) in parts {
            raw.push_str(&format!(
                "--b\r\nContent-Type: {kind}\r\nContent-ID: <{id}>\r\n\
                 Content-Transfer-Encoding: base64\r\n\r\n{holds}\r\n"
            ));
        }
        raw + "--b--\r\n"
    }

    #[test]
    fn its_stylesheets_are_on_its_elements_and_nowhere_else() {
        let html = html(
            "<html><head><style>
               @import url(https://example.net/a.css);
               @font-face { font-family: x; src: url(https://example.net/x.woff) }
               @media (max-width: 600px) { p { color: green } }
               * { font-size: 15px } p.note { color: red !important } p { color: blue }
               body { background-color: #eee } p:hover { color: pink } p::before { content: 'x' }
             </style></head><body bgcolor=\"#ffffff\">
             <p class=\"note\" id=\"a\" style=\"font-weight: bold\">Hello</p></body></html>",
        );
        assert!(html.starts_with("<div "), "{html}");
        for kept in [
            "color:red",
            "font-size:15px",
            "font-weight:bold",
            "background-color:#eee",
            "bgcolor=\"#ffffff\"",
        ] {
            assert!(html.contains(kept), "{kept}: {html}");
        }
        for gone in [
            "<style",
            "class",
            "id=",
            "@",
            "green",
            "pink",
            "blue",
            "example.net",
            "important",
        ] {
            assert!(!html.contains(gone), "{gone}: {html}");
        }
    }

    #[test]
    fn no_css_moves_anything_out_of_the_quote() {
        for hostile in [
            "position:fixed;top:0",
            "position : absolute",
            "p\\6fsition:fixed",
            "margin-top:-500px",
            "margin:0 0 0 -1em",
            "margin:calc(0px - 50px)",
            "margin:var(--up)",
            "--up:-9px",
            "transform:translateY(-99px)",
            "translate:0 -99px",
            "inset:0",
            "z-index:9",
            "text-shadow:0 -99px red",
            "box-shadow:0 0 0 999px red",
            "outline:999px solid red",
            "filter:drop-shadow(0 -99px red)",
            "offset-path:path('M0 0L0 -99')",
            "border-image:url(https://example.net/a) 1/1/99px",
            "content:url(https://example.net/a)",
            "background:image-set('https://example.net/a' 1x)",
            "background:url(file:///etc/passwd)",
            "background:url(//example.net/a)",
            "background:url(posthouse-part://x/1)",
            "behavior:url(#x)",
            "color:expression(alert(1))",
            "color:red}body{color:red",
            "animation:x 1s",
        ] {
            let in_element = html(&format!("<p style=\"{hostile}\">Hi</p>"));
            assert_eq!(in_element, "<p>Hi</p>", "{hostile}");
            if !hostile.contains('}') {
                let in_sheet = html(&format!("<style>p{{{hostile}}}</style><p>Hi</p>"));
                assert_eq!(in_sheet, "<p>Hi</p>", "{hostile}");
            }
        }
        let kept =
            html("<p style=\"/**/ position:fixed; COLOR : Red ;;margin:1px auto 2%\">Hi</p>");
        assert_eq!(kept, "<p style=\"color:Red;margin:1px auto 2%\">Hi</p>");
    }

    #[test]
    fn no_markup_gets_out_of_the_quote() {
        for hostile in [
            "</blockquote></div></body></html><p>Mine",
            "<table></blockquote><td></blockquote>x",
            "<!--</blockquote>--><style></style></blockquote></style>",
            "<svg><style><!--</style><img src=x onerror=alert(1)>--></style></svg>",
            "<math><mtext><table><mglyph><style><!--</style><img title=\"--></blockquote>\">",
            "<plaintext></blockquote>",
            "<textarea></blockquote></textarea><form action=x><input>",
            "<a href=\"javascript:alert(1)\" onclick=x>a</a><base href=https://example.net>",
            "<iframe srcdoc=\"</blockquote>\"></iframe><script>x</script>",
            "<link rel=stylesheet href=https://example.net/a.css><meta http-equiv=refresh content=0>",
            "<blockquote type=\"cite\">",
        ] {
            let html = html(hostile);
            let opened = html.matches("<blockquote").count();
            assert_eq!(html.matches("</blockquote").count(), opened, "{html}");
            for gone in [
                "<script",
                "onerror=",
                "onclick",
                "javascript",
                "example.net",
                "<style",
            ] {
                assert!(!html.contains(gone), "{gone}: {html}");
            }
        }
    }

    #[test]
    fn its_own_pictures_come_along_if_it_shows_them() {
        let body = "<style>.b{background:url('cid:back')}</style>
             <img src=\"cid:Logo@x\"><img src=\"cid:logo@X\"><p class=\"b\">Hi</p>
             <img src=\"cid:notes\"><img src=\"cid:nothing\">
             <img src=\"http://example.net/a.png\" srcset=\"https://example.net/b.png 2x\">
             <img src=\"data:image/png;base64,AAAA\">";
        let raw = with_parts(
            body,
            &[
                ("logo@x", "image/png", PNG),
                ("unshown", "image/png", PNG),
                ("back", "application/octet-stream", PNG),
                ("notes", "text/plain", "aGk="),
            ],
        );
        let Quoted {
            quote,
            parts,
            is_shortened,
        } = quoted(&raw);
        assert_eq!(parts, ["2", "4"].map(String::from));
        // One that nothing shows is left out of any quote.
        assert!(!is_shortened);
        let [logo, back] = &quote.pictures[..] else {
            panic!("{quote:?}");
        };
        assert_eq!(
            quote
                .html
                .matches(&format!("\"cid:{}\"", logo.content_id))
                .count(),
            2
        );
        assert!(
            quote
                .html
                .contains(&format!("url(cid:{})", back.content_id))
        );
        assert!(quote.html.contains("src=\"http://example.net/a.png\""));
        assert!(quote.html.contains("src=\"data:image/png;base64,AAAA\""));
        for gone in ["posthouse", "srcset", "cid:notes", "nothing", "Logo"] {
            assert!(!quote.html.contains(gone), "{gone}: {}", quote.html);
        }

        // Shown again it names the draft's own parts, and loads nothing.
        let draft = Uuid::from_u128(7);
        let shown = show(&quote, draft);
        assert!(shown.has_remote_content);
        assert!(
            shown
                .html
                .contains(&format!("src=\"posthouse-part://{draft}/1\""))
        );
        assert!(shown.html.contains(&format!("posthouse-part://{draft}/2")));
        assert!(shown.html.contains("img-src posthouse-part: data:;"));

        // In the message none of them is an attachment.
        let draft = Draft {
            quote: Some(quote),
            ..Draft::default()
        };
        let raw = frame_draft(&draft, &[]).fill(&[b"a", b"b"]);
        assert_eq!(posthouse_mime::parse(&raw).attachments, []);
    }

    #[test]
    fn an_original_with_no_html_is_quoted_as_text() {
        let raw = "Content-Type: text/plain; charset=iso-8859-1\r\n\r\n1 < 2\r\n  two";
        let Quoted { quote, .. } = quoted(raw);
        assert_eq!(quote.text, "1 < 2\n  two");
        assert_eq!(quote.html, "1 &lt; 2<br>&nbsp;&nbsp;two");
        assert_eq!(quoted("Subject: Hi\r\n\r\n").quote.html, "");
        let charset = "Content-Type: text/html; charset=x-unknown\r\n\r\n<p>Caf\u{e9}</p>";
        assert_eq!(quoted(charset).quote.html, "<p>Caf\u{e9}</p>");
        assert_eq!(quoted(charset).quote.text, "Caf\u{e9}");
    }

    #[test]
    fn what_makes_it_too_large_stays_behind() {
        let large = "A".repeat(4 * 1024 * 1024 * 5);
        let raw = with_parts(
            "<img src=\"cid:small\"><img src=\"cid:large\"><p>Hi</p>",
            &[
                ("large", "image/png", &large),
                ("small", "image/png", PNG),
                ("other", "image/png", PNG),
            ],
        );
        let Quoted {
            quote,
            parts,
            is_shortened,
        } = quoted(&raw);
        assert_eq!(parts.len(), 2, "20 MB in base64 fits");
        assert!(!is_shortened);
        assert!(quote.html.contains("<p>Hi</p>"));

        let larger = with_parts(
            "<img src=\"cid:small\"><img src=\"cid:large\"><p>Hi</p>",
            &[
                ("large", "image/png", &"A".repeat(4 * 1024 * 1024 * 7)),
                ("small", "image/png", PNG),
            ],
        );
        let Quoted {
            quote,
            parts,
            is_shortened,
        } = quoted(&larger);
        assert_eq!(parts, ["3"]);
        assert!(is_shortened);
        assert_eq!(quote.pictures.len(), 1);
        assert!(quote.html.contains("<p>Hi</p>"));

        // Only its layout is too much, then its text too.
        let layout = format!("<p style=\"color:#{}\">Hi</p>", "0".repeat(27_000_000));
        let layout = quoted(&format!("Content-Type: text/html\r\n\r\n{layout}"));
        assert_eq!((&*layout.quote.html, layout.is_shortened), ("Hi", true));
        let text = quoted(&"\r\nword".repeat(3_000_000));
        assert!(text.is_shortened);
        assert!((1..=TEXT_KEPT).contains(&text.quote.text.len()));
    }

    /// Unoptimised, so these are far from what the app takes.
    fn assert_takes(most: u64, raw: &str) -> Quoted {
        let began = Instant::now();
        let quoted = quoted(raw);
        let took = began.elapsed();
        assert!(took < Duration::from_secs(most), "it took {took:?}");
        quoted
    }

    #[test]
    fn a_long_thread_of_quotes_in_quotes_is_quoted() {
        let deep = 5000;
        let body = format!(
            "{}Hi{}",
            "<blockquote type=\"cite\"><div>".repeat(deep),
            "</div></blockquote>".repeat(deep)
        );
        let quoted = assert_takes(20, &format!("Content-Type: text/html\r\n\r\n{body}"));
        assert!(quoted.quote.html.contains("Hi"));
        assert!(quoted.quote.html.matches("<blockquote").count() == deep);
        let shown = show(&quoted.quote, Uuid::nil());
        assert!(shown.html.contains("Hi"));

        // Far more than any thread has, and only its text comes along.
        let body = format!("{}Hi", "<div>".repeat(500_000));
        let quoted = assert_takes(20, &format!("Content-Type: text/html\r\n\r\n{body}"));
        assert_eq!(quoted.quote.html, "Hi");
        assert_eq!(quoted.quote.text, "Hi");
        // Elements that nobody ended aren't in one another.
        let body = "<p>a<br><img src=x><li>b".repeat(20_000);
        assert_eq!(depth(&body), 0);
    }

    #[test]
    fn a_crafted_stylesheet_takes_no_time() {
        let rules: String = (0..5000)
            .map(|n| format!("p p:not(.a{n}){{color:red}}"))
            .collect();
        let body = format!("<style>{rules}</style>{}", "<p>Hi</p>".repeat(20_000));
        let quoted = assert_takes(20, &format!("Content-Type: text/html\r\n\r\n{body}"));
        assert!(!quoted.quote.html.contains("<style"));
        let vars: String = (1..60)
            .map(|n| format!("--v{n}:var(--v{0}) var(--v{0});", n - 1))
            .collect();
        let body = format!("<style>p{{--v0:red;{vars}color:var(--v59)}}</style><p>Hi</p>");
        assert_takes(20, &format!("Content-Type: text/html\r\n\r\n{body}"));
    }
}

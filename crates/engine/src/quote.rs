//! Turns the message a reply answers, or that is forwarded, into what is quoted under what is typed
//! (docs/engine.md, "What is quoted").
//! Pure, with no I/O.
//!
//! The original is a stranger's. Its HTML goes to others with the person's own words above it, so
//! none of its CSS may reach those: its stylesheets are inlined on its elements, and only what
//! can't leave the quote is kept of its styles.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use ammonia::Url;
use cssparser::{Delimiter, ParseError, Parser, ToCss, Token};
use posthouse_mime::{
    BodyText, Draft, Picture, Quote, each_part, encoded_len, html_to_text, longest_frame,
    quotable_text, text_as_html_within,
};
use posthouse_protocol::{Attachment, MAX_RAW_BYTES};
use uuid::Uuid;

use crate::markup::measure;
use crate::sanitise::{
    Options, PART_SCHEME, Sanitised, clean_body_attributes, is_safe_link, mail_builder,
    sanitise_html,
};
use crate::stylesheets::{self, Inlined};

/// How large a reply may be with nothing typed in it yet, in bytes: 1 MB less than the largest.
const MOST: usize = MAX_RAW_BYTES - 1024 * 1024;
/// How much is quoted of an original that is longer than that by itself, in bytes of its text.
const TEXT_KEPT: usize = 4 * 1024 * 1024;
/// The least that a picture takes besides what it holds: its headers, and what parts it from
/// others.
const ROUND_A_PICTURE: u64 = 150;
/// How many pictures come along at most. Each is a file of its own to be kept.
const MOST_PICTURES: usize = 300;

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

/// The original as a reply or a forward quotes it.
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

/// What stands above the original.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Above<'a> {
    pub(crate) attribution: &'a str,
    pub(crate) is_forward: bool,
}

impl Above<'_> {
    fn quote(self, text: &str, html: &str, pictures: Vec<Picture>) -> Quote {
        let of = if self.is_forward {
            Quote::forward
        } else {
            Quote::new
        };
        of(self.attribution, text, html, pictures)
    }
}

/// Quotes the original, whose Message this is. Its pictures are called something at `domain`. `raw`
/// needn't have what those of its attachments hold that are `listed`.
///
/// If it is so large that the reply couldn't be sent, its largest pictures stay behind, then its
/// layout, then the end of its text.
pub(crate) fn quote(
    message_id: Uuid,
    raw: &[u8],
    listed: &[Attachment],
    above: Above<'_>,
    domain: &str,
) -> Quoted {
    let body = posthouse_mime::body(raw);
    let own_text = quotable_text(raw);
    let html = match body.text {
        BodyText::Html(html) => html,
        BodyText::Text(text) => {
            return without_layout(above, &own_text.unwrap_or(text));
        }
    };
    // One that can't be taken apart in a moment, before or since, was made so on purpose.
    let options = Options {
        message_id,
        content_ids: body.content_ids.into_iter().collect(),
        allow_remote: false,
        for_quote: true,
    };
    let clean = measure(&html).map(|_| sanitise_html(&html, &options).html);
    let inlined = clean.and_then(|clean| {
        if clean.len() > MOST {
            return Some(Inlined::TooLong);
        }
        let size = measure(&clean)?;
        Some(stylesheets::inline(&clean, size, MOST))
    });
    let inlined = match inlined {
        Some(Inlined::Whole(inlined)) => inlined,
        without => {
            let text = own_text.unwrap_or_else(|| html_to_text(&html));
            let quoted = without_layout(above, &text);
            return Quoted {
                is_shortened: quoted.is_shortened || without.is_some(),
                ..quoted
            };
        }
    };

    let mut shown = parts_shown(&inlined, message_id);
    let mut pictures: Vec<Candidate> = Vec::new();
    let sizes: HashMap<&str, u64> = listed
        .iter()
        .filter_map(|listed| Some((&*listed.part, u64::try_from(listed.size).ok()?)))
        .collect();
    // The message is taken apart once for all of them.
    each_part(raw, &shown, |at, part| {
        if is_picture(&part.content_type) {
            // What a listed one holds needn't be here.
            let size = sizes.get(shown[at]).copied();
            let size = size.unwrap_or(part.body.len() as u64);
            pictures.push(Candidate {
                part: shown[at].to_owned(),
                picture: Picture {
                    content_id: format!("{}@{domain}", Uuid::new_v4()),
                    content_type: part.content_type,
                },
                size: encoded_len(size) + ROUND_A_PICTURE,
            });
        }
    });
    shown.clear();
    let mut is_shortened = pictures.len() > MOST_PICTURES;
    pictures.truncate(MOST_PICTURES);
    loop {
        let names = pictures.iter();
        let names = names.map(|one| (one.part.clone(), one.picture.content_id.clone()));
        let html = contain(&inlined, message_id, names.collect());
        // One can be named only by a style that wasn't kept.
        let named: HashSet<&str> = content_ids_in(&html).collect();
        pictures.retain(|one| named.contains(&*one.picture.content_id));
        let text = match &own_text {
            Some(text) => Cow::Borrowed(&**text),
            None => Cow::Owned(html_to_text(&html)),
        };
        let named = pictures.iter().map(|one| one.picture.clone()).collect();
        let quote = above.quote(&text, &html, named);
        let held = pictures.iter().map(|one| one.size - ROUND_A_PICTURE).sum();
        let Some(over) = over(&quote, held) else {
            let parts = pictures.into_iter().map(|one| one.part).collect();
            return Quoted {
                quote,
                parts,
                is_shortened,
            };
        };
        is_shortened = true;
        if pictures.is_empty() {
            return Quoted {
                is_shortened,
                ..without_layout(above, &text)
            };
        }
        drop_largest(&mut pictures, over);
    }
}

/// A picture that the original shows.
struct Candidate {
    /// Its part in the original.
    part: String,
    picture: Picture,
    /// How much longer it makes the reply, at least.
    size: u64,
}

/// Leaves out the largest pictures, as many as take this much and no more. The others keep their
/// order.
fn drop_largest(pictures: &mut Vec<Candidate>, over: u64) {
    let mut sizes: Vec<(u64, usize)> = (0..)
        .zip(&*pictures)
        .map(|(at, one)| (one.size, at))
        .collect();
    sizes.sort_unstable_by(|one, other| other.cmp(one));
    let mut left = over;
    let going: HashSet<usize> = sizes
        .into_iter()
        .take_while(|(size, _)| {
            let is_over = left > 0;
            left = left.saturating_sub(*size);
            is_over
        })
        .map(|(_, at)| at)
        .collect();
    let mut at = 0..;
    pictures.retain(|_| at.next().is_some_and(|at| !going.contains(&at)));
}

/// A quote of the text alone, or of as much as fits.
fn without_layout(above: Above<'_>, text: &str) -> Quoted {
    let text = text.trim_end();
    let mut most = text.len();
    loop {
        let kept = &text[..text.floor_char_boundary(most)];
        if let Some(html) = text_as_html_within(kept, MOST) {
            let quote = above.quote(kept, &html, Vec::new());
            if over(&quote, 0).is_none() {
                return Quoted {
                    quote,
                    parts: Vec::new(),
                    is_shortened: kept.len() < text.len(),
                };
            }
        }
        // Some characters take many times what they are, so it is measured each time.
        most = TEXT_KEPT.min(most / 2);
    }
}

/// How much too long a reply with this quote is to be sent, if it is, with pictures that take
/// `held` together, encoded.
fn over(quote: &Quote, held: u64) -> Option<u64> {
    let most = MOST as u64;
    // What it is laid out as is longer still.
    let least = (quote.html.len() + quote.text.len()) as u64;
    if least > most {
        return Some(least + held - most);
    }
    let draft = Draft {
        quote: Some(quote.clone()),
        ..Draft::default()
    };
    // What is typed can change how it is encoded.
    let length = longest_frame(&draft) + held;
    (length > most).then(|| length - most)
}

/// What each picture in a quote's HTML is called.
fn content_ids_in(html: &str) -> impl Iterator<Item = &str> {
    html.split("cid:").skip(1).map(|rest| {
        let end = rest.find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '.' | '@'));
        &rest[..end.unwrap_or(rest.len())]
    })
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

/// What a reply or a forward quotes, made safe again to be shown under what is typed. Each picture
/// is a part of the draft that the app calls `draft`, numbered from 1.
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

/// The body of the document, with nothing in it that can show outside it.
fn contain(html: &str, message_id: Uuid, shown: Shown) -> String {
    let own = format!("{PART_SCHEME}://{message_id}/");
    let url = move |url: &str| -> Option<String> {
        if let Some(part) = url.strip_prefix(&own) {
            return shown.get(part).map(|id| format!("cid:{id}"));
        }
        kept_url(url).filter(|url| !url.starts_with(PART_SCHEME))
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

/// The address of a picture as a quote keeps it: a part of the original's Message, one that holds
/// the picture itself, or a remote one.
pub(crate) fn kept_url(url: &str) -> Option<String> {
    let is_data = url
        .get(..11)
        .is_some_and(|s| s.eq_ignore_ascii_case("data:image/"));
    let schemes = ["http", "https", PART_SCHEME];
    let is_kept = is_data || Url::parse(url).is_ok_and(|url| schemes.contains(&url.scheme()));
    is_kept.then(|| url.to_owned())
}

/// The declarations of a `style` attribute that can't reach out of the element's own quote.
pub(crate) fn contained_css(css: &str, url: &impl Fn(&str) -> Option<String>) -> String {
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
    use posthouse_mime::frame_draft;
    use std::time::{Duration, Instant};

    const LINE: &str = "On 28 Dec 2026 at 10:04, Grace wrote:";
    const PNG: &str = "iVBORw0KGgo=";

    fn quoted(raw: &str) -> Quoted {
        let above = Above {
            attribution: LINE,
            is_forward: false,
        };
        quote(Uuid::nil(), raw.as_bytes(), &[], above, "example.com")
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

    /// Unoptimised, and beside the other tests, so these are far from what the app takes. They have
    /// room for the slowest of GitHub's machines, which has taken twice as long as the others.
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
        let quoted = assert_takes(180, &format!("Content-Type: text/html\r\n\r\n{body}"));
        assert!(quoted.quote.html.contains("Hi"));
        assert!(quoted.quote.html.matches("<blockquote").count() == deep);
        let shown = show(&quoted.quote, Uuid::nil());
        assert!(shown.html.contains("Hi"));

        // Far more than any thread has, and only its text comes along.
        let body = format!("{}Hi", "<div>".repeat(500_000));
        let quoted = assert_takes(180, &format!("Content-Type: text/html\r\n\r\n{body}"));
        assert_eq!(quoted.quote.html, "Hi");
        assert_eq!(quoted.quote.text, "Hi");
        // Elements that nobody ended keep their layout.
        let body = "<p>a<br><img src=x><li>b".repeat(20_000);
        assert!(html(&body).contains("<li>"));
    }

    #[test]
    fn a_crafted_stylesheet_takes_no_time() {
        let rules: String = (0..5000)
            .map(|n| format!("p p:not(.a{n}){{color:red}}"))
            .collect();
        let vars: String = (1..60)
            .map(|n| format!("--v{n}:var(--v{0}) var(--v{0});", n - 1))
            .collect();
        let many: String = (0..100_000).map(|n| format!("a{n}:1;")).collect();
        let mut bodies = vec![
            format!("<style>{rules}</style>{}", "<p>Hi</p>".repeat(20_000)),
            format!("<style>p{{--v0:red;{vars}color:var(--v59)}}</style><p>Hi</p>"),
            // Walks past every sibling, or every ancestor.
            format!(
                "<style>.x~p{{color:red}}</style>{}<p class=x>",
                "<p>Hi</p>".repeat(100_000)
            ),
            format!(
                "<style>{}</style>{}",
                ".x .y i{color:red}".repeat(300),
                format!("{}<i>Hi</i>{}", "<div>".repeat(300), "</div>".repeat(300)).repeat(60)
            ),
            // More than there is any use for, on one element or on all.
            format!("<style>p{{{many}}}</style><p>Hi</p>"),
            format!("<style>p{{{many}}}</style><p style=\"{many}\">Hi</p>"),
            format!("<style>{}</style><p>Hi</p>", ":not(".repeat(200_000)),
            format!("<p style=\"width:{}\">Hi</p>", "calc(".repeat(200_000)),
        ];
        for walk in [
            "p:nth-child(3n)",
            "p:nth-last-child(3n)",
            "p:last-of-type",
            "p:has(~.x)",
        ] {
            // Not more, since the matcher checks each place it counts again if it isn't optimised.
            let body = "<p>Hi</p>".repeat(5000);
            bodies.push(format!("<style>{walk}{{color:red}}</style>{body}"));
        }
        for body in bodies {
            let quoted = assert_takes(180, &format!("Content-Type: text/html\r\n\r\n{body}"));
            assert!(quoted.quote.html.contains("Hi"));
            assert!(!quoted.quote.html.contains("<style"));
        }
    }

    /// Half a megabyte on each of 200 elements.
    #[test]
    fn css_that_would_make_it_too_large_is_never_written_out() {
        let font = "x".repeat(500_000);
        let body = format!(
            "<style>p{{font-family:{font}}}</style>{}",
            "<p>Hi</p>".repeat(200)
        );
        let quoted = assert_takes(180, &format!("Content-Type: text/html\r\n\r\n{body}"));
        assert!(quoted.is_shortened);
        assert!(!quoted.quote.html.contains("<p"));
        assert_eq!(quoted.quote.text.matches("Hi").count(), 200);
    }

    #[test]
    fn crafted_markup_takes_no_time() {
        for body in [
            "<div></x>".repeat(300_000),
            format!(
                "{}<!--{}-->",
                "<div>".repeat(300_000),
                "</div>".repeat(300_000)
            ),
            // Each paragraph begins with every one of these again.
            format!(
                "{}</p>{}",
                (0..5000).fold("<p>".into(), |all: String, n| all
                    + &format!("<font size={n}>")),
                "<p>Hi</p>".repeat(20_000)
            ),
            format!(
                "<p><font face=\"{}\"></p>{}",
                "x".repeat(200_000),
                "<p>Hi".repeat(5000)
            ),
            // Each goes before the table, after all that is there.
            format!("<table>{}</table>", "<i>Hi</i>".repeat(150_000)),
            format!(
                "<p {}>Hi</p>",
                (0..150_000).map(|n| format!("a{n} ")).collect::<String>()
            ),
        ] {
            let quoted = assert_takes(180, &format!("Content-Type: text/html\r\n\r\n{body}"));
            assert!(quoted.quote.html.len() < 26_000_000);
        }
    }

    /// The message is taken apart once, however many there are.
    #[test]
    fn many_pictures_take_no_time() {
        let count = 3000;
        let ids: Vec<String> = (0..count).map(|n| format!("p{n}")).collect();
        let parts: Vec<_> = ids.iter().map(|id| (&**id, "image/png", PNG)).collect();
        let body: String = ids
            .iter()
            .map(|id| format!("<img src=\"cid:{id}\">"))
            .collect();
        let quoted = assert_takes(30, &with_parts(&(body + "Hi"), &parts));
        assert!(quoted.quote.html.ends_with("Hi"));
        // Each is a file of its own to be kept, so not all of so many come along.
        assert_eq!(quoted.parts.len(), MOST_PICTURES);
        assert_eq!(quoted.parts[0], "2");
        assert!(quoted.is_shortened);

        // Too large together: the largest go, and it is worked out once.
        let large = "A".repeat(400_000);
        let parts: Vec<_> = ids[..100]
            .iter()
            .map(|id| (&**id, "image/png", &*large))
            .collect();
        let body: String = ids[..100]
            .iter()
            .map(|id| format!("<img src=\"cid:{id}\">"))
            .collect();
        let quoted = assert_takes(180, &with_parts(&body, &parts));
        assert!(quoted.is_shortened);
        assert!(
            (55..65).contains(&quoted.parts.len()),
            "{}",
            quoted.parts.len()
        );
        assert_eq!(
            over(
                &quoted.quote,
                quoted.parts.len() as u64 * encoded_len(300_000)
            ),
            None
        );
    }

    #[test]
    fn what_is_left_of_a_long_text_always_fits() {
        for piece in ["  ", "\r\n", "\t", "\r\nword", "&", "\u{e9}", "a"] {
            let raw = format!(
                "Content-Type: text/plain; charset=utf-8\r\n\r\nx{}y",
                piece.repeat(12_000_000 / piece.len())
            );
            let quoted = quoted(&raw);
            assert_eq!(over(&quoted.quote, 0), None, "{piece:?}");
            assert!(quoted.quote.text.starts_with('x'));
        }
    }

    #[test]
    fn a_stylesheet_for_something_else_than_a_screen_stays_behind() {
        for (media, is_kept) in [
            ("", true),
            ("all", true),
            ("only screen", true),
            ("print", false),
            ("screen and (max-width: 600px)", false),
            ("(prefers-color-scheme: dark)", false),
        ] {
            let html = html(&format!(
                "<style media=\"{media}\">p{{color:red}}</style><p>Hi</p>"
            ));
            assert_eq!(html.contains("color:red"), is_kept, "{media}: {html}");
        }
    }
}

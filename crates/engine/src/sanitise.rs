//! Turns a Message's body into safe HTML for the app's web view
//! (docs/engine.md, "The sanitiser"). Pure, with no I/O.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ammonia::{Builder, Url};
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{
    BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};
use linkify::{LinkFinder, LinkKind};
use posthouse_mime::percent_decode;
use uuid::Uuid;

use crate::quote::{contained_css, kept_url};

/// How to sanitise one HTML body.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// The Message the body belongs to, which `posthouse-part:` URLs name.
    pub message_id: Uuid,
    /// Each inline part's Content-ID, mapped to its MIME part number, such
    /// as `"<logo@example.com>"` to `"1.2"`. Angle brackets and case don't
    /// matter.
    pub content_ids: HashMap<String, String>,
    /// Whether remote images, stylesheets and fonts may load, for this
    /// open only.
    pub allow_remote: bool,
    /// Whether it is to be sent on in a reply, and not shown. Then remote images keep their
    /// addresses as they are, `http:` ones too, and no `srcset` is kept.
    pub for_quote: bool,
}

/// A body made safe, as a whole HTML document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sanitised {
    pub html: String,
    /// Whether the body asked for any remote content, loaded or not, so the
    /// app can offer to load it.
    pub has_remote_content: bool,
}

/// The scheme the app's web view serves a Message's parts on.
pub(crate) const PART_SCHEME: &str = "posthouse-part";

/// Tags kept on top of ammonia's defaults, for the way email is laid out.
const EXTRA_TAGS: &[&str] = &["address", "big", "font", "section", "style", "tfoot"];

/// Tags removed along with everything inside them. Any other tag that isn't
/// allowed is removed, but its content stays.
const DROPPED_WITH_CONTENT: &[&str] = &[
    "applet", "embed", "form", "frame", "frameset", "iframe", "noembed", "noframes", "noscript",
    "object", "script", "select", "template", "textarea", "title",
];

/// Attributes kept on any allowed tag.
const GENERIC_ATTRIBUTES: &[&str] = &[
    "align",
    "background",
    "bgcolor",
    "border",
    "class",
    "dir",
    "height",
    "id",
    "style",
    "valign",
    "width",
];

/// Schemes ammonia lets through `href` and `src`. The attribute filter then
/// narrows them for each attribute.
const URL_SCHEMES: &[&str] = &["cid", "data", "http", "https", "mailto", "tel"];

/// The schemes a link keeps.
const LINK_SCHEMES: &[&str] = &["http", "https", "mailto", "tel"];

/// Sanitises an HTML body.
pub fn sanitise_html(body: &str, options: &Options) -> Sanitised {
    let images = Arc::new(Images {
        message_id: options.message_id,
        parts: options
            .content_ids
            .iter()
            .map(|(id, part)| (normalise_content_id(id), part.clone()))
            .collect(),
        allow_remote: options.allow_remote,
        for_quote: options.for_quote,
        remote: AtomicBool::new(false),
    });

    let mut builder = mail_builder();
    builder.add_tag_attributes("style", &["media"]);
    let tags: HashSet<&'static str> = builder.clone_tags();
    let filter_images = Arc::clone(&images);
    builder.attribute_filter(move |element, attribute, value| {
        // Ammonia passes the attributes of tags it then removes, too.
        if !tags.contains(element) {
            return Some(value.into());
        }
        let images = &filter_images;
        match (element, attribute) {
            ("a", "href") => is_safe_link(value).then(|| value.into()),
            ("img", "src") | (_, "background") => images.url(value).map(Cow::Owned),
            ("img", "srcset") if images.for_quote => None,
            ("img", "srcset") => images.srcset(value).map(Cow::Owned),
            ("style", "media") if !is_media_query(value) => Some("not all".into()),
            (_, "style") if images.for_quote => {
                let css = contained_css(&images.css(value), &kept_url);
                (!css.is_empty()).then_some(Cow::Owned(css))
            }
            (_, "style") => Some(Cow::Owned(images.css(value))),
            (_, "cite") => None,
            _ => Some(value.into()),
        }
    });

    let clean = builder.clean(body).to_string();
    let clean = rewrite_style_elements(&clean, |css| images.css(css));
    let body_attributes = clean_body_attributes(&builder, body);
    Sanitised {
        html: document(options.allow_remote, &body_attributes, &clean),
        has_remote_content: images.remote.load(Ordering::Relaxed),
    }
}

/// What is kept of any HTML, before its URLs and its CSS are looked at.
pub(crate) fn mail_builder() -> Builder<'static> {
    let mut builder = Builder::default();
    builder
        .add_tags(EXTRA_TAGS)
        .rm_clean_content_tags(&["style"])
        .add_clean_content_tags(DROPPED_WITH_CONTENT)
        .add_generic_attributes(GENERIC_ATTRIBUTES)
        .add_tag_attributes("a", &["name"])
        .add_tag_attributes("img", &["hspace", "srcset", "vspace"])
        .add_tag_attributes("table", &["cellpadding", "cellspacing"])
        .add_tag_attributes("td", &["nowrap"])
        .add_tag_attributes("th", &["nowrap"])
        .add_tag_attributes("font", &["color", "face", "size"])
        .add_tag_attributes("ol", &["start", "type"])
        .add_tag_attributes("ul", &["type"])
        .url_schemes(URL_SCHEMES.iter().copied().collect());
    builder
}

/// Sanitises a plain-text body: escapes it, keeps its line breaks, and links
/// its web and email addresses.
pub fn sanitise_text(body: &str) -> Sanitised {
    let mut html = String::from(r#"<div style="white-space: pre-wrap">"#);
    for span in LinkFinder::new().spans(body) {
        let text = span.as_str();
        match span.kind() {
            Some(LinkKind::Url) if is_web_url(text) => push_link(&mut html, text, text),
            Some(LinkKind::Email) => push_link(&mut html, &format!("mailto:{text}"), text),
            _ => html.push_str(&escape(text)),
        }
    }
    html.push_str("</div>");
    Sanitised {
        html: document(false, "", &html),
        has_remote_content: false,
    }
}

/// The whole document, with the CSP as the first thing in `<head>`.
fn document(allow_remote: bool, body_attributes: &str, body: &str) -> String {
    let csp = if allow_remote {
        "default-src 'none'; img-src posthouse-part: data: https:; \
         style-src 'unsafe-inline' https:; font-src https:"
    } else {
        "default-src 'none'; img-src posthouse-part: data:; style-src 'unsafe-inline'"
    };
    format!(
        "<!DOCTYPE html><html><head>\
         <meta http-equiv=\"Content-Security-Policy\" content=\"{csp}\">\
         <meta http-equiv=\"x-dns-prefetch-control\" content=\"off\">\
         <meta charset=\"utf-8\">\
         <meta name=\"referrer\" content=\"no-referrer\">\
         </head><body{body_attributes}>{body}</body></html>"
    )
}

/// The source `<body>`'s attributes, cleaned like those of any element, as
/// text to put in the output `<body>` tag. Ammonia cleans the body as a
/// fragment, which loses them.
pub(crate) fn clean_body_attributes(builder: &Builder, body: &str) -> String {
    let mut div = String::from("<div");
    for (name, value) in source_body_attributes(body) {
        if name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            div.push_str(&format!(" {name}=\"{}\"", escape(&value)));
        }
    }
    div.push_str("></div>");
    let clean = builder.clean(&div).to_string();
    clean
        .strip_prefix("<div")
        .and_then(|rest| rest.strip_suffix("></div>"))
        .unwrap_or_default()
        .to_owned()
}

/// The attributes of the source's `<body>` tags. When there are several,
/// the first value of each name wins, as in a browser.
fn source_body_attributes(body: &str) -> Vec<(String, String)> {
    let input = BufferQueue::default();
    input.push_back(StrTendril::from(body));
    let tokenizer = Tokenizer::new(BodyTags::default(), TokenizerOpts::default());
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    tokenizer.sink.attributes.into_inner()
}

/// Collects `<body>` tags' attributes from the tokenizer.
#[derive(Default)]
struct BodyTags {
    attributes: RefCell<Vec<(String, String)>>,
}

impl TokenSink for BodyTags {
    type Handle = ();

    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        let Token::TagToken(tag) = token else {
            return TokenSinkResult::Continue;
        };
        if tag.kind != TagKind::StartTag {
            return TokenSinkResult::Continue;
        }
        // Text inside these elements is not markup, so a `<body` in it is
        // not read as a tag.
        match &*tag.name {
            "body" => {
                let mut attributes = self.attributes.borrow_mut();
                // Only names the body may keep are collected, so the list
                // stays short however many attributes the source has.
                for attribute in tag.attrs {
                    let name = &*attribute.name.local;
                    if GENERIC_ATTRIBUTES.contains(&name)
                        && !attributes.iter().any(|(seen, _)| seen == name)
                    {
                        attributes.push((name.to_owned(), attribute.value.to_string()));
                    }
                }
                TokenSinkResult::Continue
            }
            "script" => TokenSinkResult::RawData(RawKind::ScriptData),
            "style" | "xmp" | "iframe" | "noembed" | "noframes" | "noscript" => {
                TokenSinkResult::RawData(RawKind::Rawtext)
            }
            "title" | "textarea" => TokenSinkResult::RawData(RawKind::Rcdata),
            "plaintext" => TokenSinkResult::Plaintext,
            _ => TokenSinkResult::Continue,
        }
    }
}

/// An image URL as it is kept.
enum Image {
    /// A part of the Message, or a `data:` URL.
    Local(String),
    /// An `https:` URL.
    Remote(String),
}

/// Rewrites image URLs, and notes when one is remote.
struct Images {
    message_id: Uuid,
    /// Part numbers by normalised Content-ID.
    parts: HashMap<String, String>,
    allow_remote: bool,
    for_quote: bool,
    remote: AtomicBool,
}

impl Images {
    fn note_remote(&self) {
        self.remote.store(true, Ordering::Relaxed);
    }

    /// What an image URL becomes, or `None` to drop it. A remote URL is
    /// upgraded to `https:`, the only scheme the CSP may let load.
    fn image(&self, value: &str) -> Option<Image> {
        let value = value.trim();
        if value.starts_with("//") {
            return Some(Image::Remote(format!("https:{value}")));
        }
        // Relative URLs mean nothing in an email, and would resolve against
        // the app's own scheme, so they fail to parse here and are dropped.
        let mut url = Url::parse(value).ok()?;
        match url.scheme() {
            "https" => Some(Image::Remote(value.to_owned())),
            "http" if self.for_quote => Some(Image::Remote(value.to_owned())),
            "http" => {
                url.set_scheme("https").ok()?;
                Some(Image::Remote(url.into()))
            }
            "data" if value.get(..11)?.eq_ignore_ascii_case("data:image/") => {
                Some(Image::Local(value.to_owned()))
            }
            "cid" => self.part_url(value).map(Image::Local),
            _ => None,
        }
    }

    /// The `posthouse-part:` URL of a `cid:` URL's part, if it has one.
    fn part_url(&self, cid: &str) -> Option<String> {
        let (_, id) = cid.split_once(':')?;
        let part = self
            .parts
            .get(&normalise_content_id(&percent_decode(id)))
            .filter(|part| is_part_number(part))?;
        Some(format!("{PART_SCHEME}://{}/{part}", self.message_id))
    }

    /// What an image's `src` or `background` becomes.
    fn url(&self, value: &str) -> Option<String> {
        match self.image(value)? {
            Image::Local(url) => Some(url),
            Image::Remote(url) => {
                self.note_remote();
                Some(url)
            }
        }
    }

    /// What a `srcset` becomes, or `None` when no candidate is left. Remote
    /// candidates go when they may not load, so the web view falls back to
    /// `src` rather than pick one that is blocked.
    fn srcset(&self, value: &str) -> Option<String> {
        let kept: Vec<String> = srcset_candidates(value)
            .into_iter()
            .filter_map(|(url, descriptor)| {
                let url = match self.image(url)? {
                    Image::Local(url) => url,
                    Image::Remote(url) => {
                        self.note_remote();
                        self.allow_remote.then_some(url)?
                    }
                };
                Some(match descriptor {
                    "" => url,
                    _ => format!("{url} {descriptor}"),
                })
            })
            .collect();
        (!kept.is_empty()).then(|| kept.join(", "))
    }

    /// CSS with each `url(cid:…)` rewritten to its part, or emptied when
    /// there is no part. Notes when the CSS asks for remote content.
    fn css(&self, css: &str) -> String {
        if css_has_remote_url(css) {
            self.note_remote();
        }
        let lower = css.to_ascii_lowercase();
        let mut out = String::with_capacity(css.len());
        let mut done = 0;
        // Each `url(` that starts inside text an earlier one already read is
        // skipped, so no text is read twice and a crafted style can't make
        // this quadratic.
        let mut read_to = 0;
        for (at, _) in lower.match_indices("url(") {
            if at < read_to {
                continue;
            }
            let (url, end) = match css_url_argument(css, at + "url(".len()) {
                Ok(found) => found,
                Err(scanned) => {
                    read_to = scanned;
                    continue;
                }
            };
            read_to = end;
            if !url.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("cid:")) {
                continue;
            }
            out.push_str(&css[done..at]);
            match self.part_url(url) {
                Some(part) => out.push_str(&format!("url(\"{part}\")")),
                None => out.push_str("url()"),
            }
            done = end;
        }
        out.push_str(&css[done..]);
        out
    }
}

/// The argument of a CSS `url(` whose text starts at `start`, and where the
/// whole `url()` ends. When it isn't a whole `url()`, the error says how far
/// the search read.
fn css_url_argument(css: &str, start: usize) -> Result<(&str, usize), usize> {
    let rest = &css[start..];
    let rest_start = start + (rest.len() - rest.trim_start().len());
    let rest = &css[rest_start..];
    let (url, after) = match rest.chars().next() {
        None => return Err(css.len()),
        Some(quote @ ('"' | '\'')) => {
            let Some(len) = rest[1..].find(quote) else {
                return Err(css.len());
            };
            (&rest[1..1 + len], rest_start + 1 + len + 1)
        }
        Some(_) => {
            let Some(len) = rest.find(|c: char| c == ')' || c.is_whitespace()) else {
                return Err(css.len());
            };
            (&rest[..len], rest_start + len)
        }
    };
    let tail = &css[after..];
    let close = after + (tail.len() - tail.trim_start().len());
    if css[close..].starts_with(')') {
        Ok((url, close + 1))
    } else {
        Err(close)
    }
}

/// A Content-ID as it is matched: without spaces, angle brackets or case.
fn normalise_content_id(id: &str) -> String {
    let id = id.trim();
    let id = id.strip_prefix('<').unwrap_or(id);
    let id = id.strip_suffix('>').unwrap_or(id);
    id.trim().to_lowercase()
}

/// Whether a part number is one, such as `"2"` or `"1.3"`.
fn is_part_number(part: &str) -> bool {
    part.split('.')
        .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The `(url, descriptor)` pairs of a `srcset`, split as the HTML standard
/// does: a URL runs to HTML whitespace, and a comma at its end ends the
/// candidate.
fn srcset_candidates(value: &str) -> Vec<(&str, &str)> {
    let mut candidates = Vec::new();
    let mut rest = value;
    loop {
        rest = rest.trim_start_matches(|c: char| is_html_space(c) || c == ',');
        if rest.is_empty() {
            return candidates;
        }
        let url_end = rest.find(is_html_space).unwrap_or(rest.len());
        let url = &rest[..url_end];
        rest = &rest[url_end..];
        if let Some(url) = url.strip_suffix(',') {
            candidates.push((url.trim_end_matches(','), ""));
            continue;
        }
        let descriptor_end = rest.find(',').unwrap_or(rest.len());
        candidates.push((url, rest[..descriptor_end].trim_matches(is_html_space)));
        rest = &rest[descriptor_end..];
    }
}

/// HTML's ASCII whitespace. A non-breaking space is not in it.
fn is_html_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0C' | '\r')
}

/// Whether CSS may ask for anything remote. The check is broad on purpose:
/// after decoding CSS escapes, any `http:` or `https:`, or a `//` just after
/// a `(` or a quote, counts. Saying yes too often only offers to load
/// content; saying no would hide it.
fn css_has_remote_url(css: &str) -> bool {
    let css = decode_css_escapes(css).to_lowercase();
    if css.contains("http:") || css.contains("https:") {
        return true;
    }
    css.match_indices("//")
        .any(|(at, _)| css[..at].trim_end().ends_with(['(', '"', '\'']))
}

/// CSS with its `\` escapes decoded, such as `\68` to `h`.
fn decode_css_escapes(css: &str) -> Cow<'_, str> {
    if !css.contains('\\') {
        return Cow::Borrowed(css);
    }
    let mut out = String::with_capacity(css.len());
    let mut chars = css.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6 {
            match chars.next_if(char::is_ascii_hexdigit) {
                Some(digit) => hex.push(digit),
                None => break,
            }
        }
        if hex.is_empty() {
            out.extend(chars.next());
            continue;
        }
        chars.next_if(|c| is_html_space(*c));
        let code = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32);
        out.push(code.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    Cow::Owned(out)
}

/// Ammonia's output with the text of each `<style>` element passed through
/// `rewrite`. The output escapes `<` everywhere but in such text, so a
/// `<style` in it can only start an element.
pub(crate) fn rewrite_style_elements(html: &str, rewrite: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(html.len());
    let mut done = 0;
    while let Some(at) = html[done..].find("<style").map(|at| done + at) {
        let tag = at + "<style".len();
        let Some(start) = html[tag..]
            .starts_with(['>', ' '])
            .then(|| html[tag..].find('>'))
            .flatten()
            .map(|end| tag + end + 1)
        else {
            out.push_str(&html[done..tag]);
            done = tag;
            continue;
        };
        let end = html[start..]
            .find("</style")
            .map_or(html.len(), |end| start + end);
        out.push_str(&html[done..start]);
        out.push_str(&rewrite(&html[start..end]));
        done = end;
    }
    out.push_str(&html[done..]);
    out
}

/// Whether this can say what a stylesheet is for. Nothing in one ends a tag.
fn is_media_query(media: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || " ,:()-./".contains(c);
    media.chars().all(allowed)
}

/// Whether a link may keep this target.
pub(crate) fn is_safe_link(href: &str) -> bool {
    if href.trim_start().starts_with('#') {
        return true;
    }
    Url::parse(href).is_ok_and(|url| LINK_SCHEMES.contains(&url.scheme()))
}

fn is_web_url(text: &str) -> bool {
    Url::parse(text).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

fn push_link(html: &mut String, href: &str, text: &str) {
    html.push_str(&format!(
        r#"<a href="{}" rel="noopener noreferrer">{}</a>"#,
        escape(href),
        escape(text)
    ));
}

fn escape(text: &str) -> Cow<'_, str> {
    if !text.contains(['&', '<', '>', '"', '\'']) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

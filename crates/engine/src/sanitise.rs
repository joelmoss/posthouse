//! Turns a Message's body into safe HTML for the app's web view
//! (docs/engine.md, "The sanitiser"). Pure, with no I/O.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ammonia::{Builder, Url};
use linkify::{LinkFinder, LinkKind};
use uuid::Uuid;

/// How to sanitise one HTML body.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// The Message the body belongs to, which `posthouse-part:` URLs name.
    pub message_id: Uuid,
    /// Each inline part's Content-ID, mapped to its MIME part number, such
    /// as `"<logo@example.com>"` to `"1.2"`. Angle brackets and case don't
    /// matter.
    pub content_ids: HashMap<String, String>,
    /// Whether remote images may load, for this open only.
    pub allow_remote: bool,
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
const PART_SCHEME: &str = "posthouse-part";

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
    let remote = Arc::new(AtomicBool::new(false));
    let images = Images {
        message_id: options.message_id,
        parts: options
            .content_ids
            .iter()
            .map(|(id, part)| (normalise_content_id(id), part.clone()))
            .collect(),
        remote: Arc::clone(&remote),
    };

    let mut builder = Builder::default();
    builder
        .add_tags(EXTRA_TAGS)
        .rm_clean_content_tags(&["style"])
        .add_clean_content_tags(DROPPED_WITH_CONTENT)
        .add_generic_attributes(GENERIC_ATTRIBUTES)
        .add_tag_attributes("img", &["hspace", "srcset", "vspace"])
        .add_tag_attributes("table", &["cellpadding", "cellspacing"])
        .add_tag_attributes("td", &["nowrap"])
        .add_tag_attributes("th", &["nowrap"])
        .add_tag_attributes("font", &["color", "face", "size"])
        .add_tag_attributes("ol", &["start", "type"])
        .add_tag_attributes("ul", &["type"])
        .url_schemes(URL_SCHEMES.iter().copied().collect());
    let tags: HashSet<&'static str> = builder.clone_tags();
    builder.attribute_filter(move |element, attribute, value| {
        // Ammonia passes the attributes of tags it then removes, too.
        if !tags.contains(element) {
            return Some(value.into());
        }
        match (element, attribute) {
            ("a" | "area", "href") => is_safe_link(value).then(|| value.into()),
            ("img", "src") | (_, "background") => images.url(value).map(Cow::Owned),
            ("img", "srcset") => images.srcset(value).map(Cow::Owned),
            (_, "style") => {
                if css_has_remote_url(value) {
                    images.remote.store(true, Ordering::Relaxed);
                }
                Some(value.into())
            }
            (_, "cite") => None,
            _ => Some(value.into()),
        }
    });

    let clean = builder.clean(body).to_string();
    if style_elements(&clean).any(css_has_remote_url) {
        remote.store(true, Ordering::Relaxed);
    }
    Sanitised {
        html: document(options.allow_remote, &clean),
        has_remote_content: remote.load(Ordering::Relaxed),
    }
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
        html: document(false, &html),
        has_remote_content: false,
    }
}

/// The whole document, with the CSP as the first thing in `<head>`.
fn document(allow_remote: bool, body: &str) -> String {
    let remote = if allow_remote { " https:" } else { "" };
    format!(
        "<!DOCTYPE html><html><head>\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
         img-src {PART_SCHEME}: data:{remote}; style-src 'unsafe-inline'\">\
         <meta charset=\"utf-8\">\
         <meta name=\"referrer\" content=\"no-referrer\">\
         </head><body>{body}</body></html>"
    )
}

/// Rewrites image URLs, and notes when one is remote.
struct Images {
    message_id: Uuid,
    /// Part numbers by normalised Content-ID.
    parts: HashMap<String, String>,
    remote: Arc<AtomicBool>,
}

impl Images {
    /// What an image URL becomes, or `None` to drop it.
    fn url(&self, value: &str) -> Option<String> {
        let value = value.trim();
        if value.starts_with("//") {
            self.remote.store(true, Ordering::Relaxed);
            return Some(format!("https:{value}"));
        }
        // Relative URLs mean nothing in an email, and would resolve against
        // the app's own scheme, so they fail to parse here and are dropped.
        let url = Url::parse(value).ok()?;
        match url.scheme() {
            "http" | "https" => {
                self.remote.store(true, Ordering::Relaxed);
                Some(value.to_owned())
            }
            "data" if value.get(..11)?.eq_ignore_ascii_case("data:image/") => {
                Some(value.to_owned())
            }
            "cid" => {
                let (_, id) = value.split_once(':')?;
                let part = self
                    .parts
                    .get(&normalise_content_id(&percent_decode(id)))
                    .filter(|part| is_part_number(part))?;
                Some(format!("{PART_SCHEME}://{}/{part}", self.message_id))
            }
            _ => None,
        }
    }

    /// What a `srcset` becomes, keeping only the candidates [`Self::url`]
    /// keeps, or `None` when none are left.
    fn srcset(&self, value: &str) -> Option<String> {
        let kept: Vec<String> = srcset_candidates(value)
            .into_iter()
            .filter_map(|(url, descriptor)| {
                let url = self.url(url)?;
                Some(match descriptor {
                    "" => url,
                    _ => format!("{url} {descriptor}"),
                })
            })
            .collect();
        (!kept.is_empty()).then(|| kept.join(", "))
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

/// Decodes `%XX` escapes, as a `cid:` URL may have them (RFC 2392).
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The `(url, descriptor)` pairs of a `srcset`, split as the HTML standard
/// does: a URL runs to whitespace, and a comma at its end ends the
/// candidate.
fn srcset_candidates(value: &str) -> Vec<(&str, &str)> {
    let mut candidates = Vec::new();
    let mut rest = value;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        if rest.is_empty() {
            return candidates;
        }
        let url_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let url = &rest[..url_end];
        rest = &rest[url_end..];
        if let Some(url) = url.strip_suffix(',') {
            candidates.push((url.trim_end_matches(','), ""));
            continue;
        }
        let descriptor_end = rest.find(',').unwrap_or(rest.len());
        candidates.push((url, rest[..descriptor_end].trim()));
        rest = &rest[descriptor_end..];
    }
}

/// Whether CSS asks for anything remote, through `url()` or `@import`.
fn css_has_remote_url(css: &str) -> bool {
    let css = css.to_lowercase();
    ["url(", "@import"].iter().any(|marker| {
        css.match_indices(marker).any(|(at, _)| {
            let target = css[at + marker.len()..]
                .trim_start_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'');
            ["http:", "https:", "//"]
                .iter()
                .any(|scheme| target.starts_with(scheme))
        })
    })
}

/// The text of each `<style>` element in ammonia's output. The output
/// escapes `<` everywhere but in such text, so a `<style` in it can only
/// start an element.
fn style_elements(html: &str) -> impl Iterator<Item = &str> {
    html.match_indices("<style").filter_map(|(at, _)| {
        let rest = &html[at + "<style".len()..];
        if !rest.starts_with(['>', ' ']) {
            return None;
        }
        let start = rest.find('>')? + 1;
        let end = rest[start..]
            .find("</style")
            .map_or(rest.len(), |end| start + end);
        Some(&rest[start..end])
    })
}

/// Whether a link may keep this target.
fn is_safe_link(href: &str) -> bool {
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

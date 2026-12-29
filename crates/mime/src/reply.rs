//! What makes a draft a reply or a forward: its subject, the headers that thread a reply, and the
//! original quoted under what is typed.
//!
//! The quote goes in the message twice, as text and as HTML, each laid out in one way alone. So a
//! message is read back as one only if building it again gives the same text and the same HTML.
//! Nothing in it names what built it.

use std::collections::HashSet;

use mail_parser::{DateTime, PartKind};
use posthouse_protocol::Person;

use super::draft::{one_line, settled};
use super::{ParsedMessage, subject_key};

/// The longest Message-ID that goes in a header, without angle brackets. A header's line can't be
/// longer than 998 characters, and an ID can't go on to the next.
const LONGEST_ID: usize = 900;
/// The most Message-IDs in `References`: as many as the server threads by.
const MOST_REFERENCES: usize = 100;
/// The longest that they are together, in bytes, but for the first and the last.
const REFERENCES_BYTES: usize = 8 * 1024;
/// The longest name in the line above a quote, in characters.
const LONGEST_NAME: usize = 200;
/// The longest line above what is forwarded, in characters but for what says that it was cut. The
/// lines must leave room for the original's text in what is read for a snippet.
const LONGEST_LINE: usize = 2000;
/// The longest prefix looked for in a subject, as when threading.
const LONGEST_PREFIX: usize = 40;

/// How a subject says that it is a reply, in the languages that [`subject_key`] knows. It doesn't
/// say which of its prefixes are for a reply, and which for a forward.
const REPLY_PREFIXES: &[&str] = &[
    "re",
    "res",
    "resp",
    "resposta",
    "respuesta",
    "rsp",
    "ref",
    "réf",
    "rép",
    "rep",
    "réponse",
    "reponse",
    "aw",
    "antw",
    "antwort",
    "antwoord",
    "sv",
    "svar",
    "svara",
    "vast",
    "vastaus",
    "vastus",
    "vá",
    "va",
    "válasz",
    "valasz",
    "r",
    "ri",
    "rif",
    "odp",
    "odpowiedź",
    "odpowiedz",
    "odpov",
    "odg",
    "odgovor",
    "απ",
    "σχετ",
    "απάντηση",
    "ynt",
    "yn",
    "yan",
    "yanıt",
    "yanit",
    "atb",
    "atb.",
    "atbilde",
    "ateb",
    "ats",
    "ats.",
    "atsakymas",
    "bls",
    "balas",
    "השב",
    "תשובה",
    "رد",
    "پاسخ",
    "отв",
    "ответ",
    "відп",
    "відповідь",
    "отг",
    "отговор",
    "回复",
    "回覆",
    "答复",
    "答覆",
    "返信",
    "회신",
    "답장",
    "ตอบกลับ",
    "பதில்",
    "trả lời",
];

/// How a subject says that it is a forward, in the languages that [`subject_key`] knows.
const FORWARD_PREFIXES: &[&str] = &[
    "fwd",
    "fw",
    "rv",
    "reenviado",
    "enc",
    "encaminhado",
    "tr",
    "transfert",
    "wg",
    "weitergeleitet",
    "doorst",
    "doorgestuurd",
    "vs",
    "videresendt",
    "vb",
    "vidarebefordrat",
    "vl",
    "välitetty",
    "ed",
    "edastatud",
    "fs",
    "framsenda",
    "i",
    "inoltro",
    "inoltrato",
    "pd",
    "podaj dalej",
    "przekazane",
    "prosl",
    "proslijeđeno",
    "πρθ",
    "προωθ",
    "προωθημένο",
    "i\u{307}lt",
    "ilt",
    "i\u{307}let",
    "ilet",
    "i\u{307}letilen",
    "iletilen",
    "yml",
    "ymlaen",
    "pārs",
    "pārs.",
    "pārsūtīts",
    "persiųsta",
    "trs",
    "terusan",
    "teruskan",
    "továbbítás",
    "הועבר",
    "העברה",
    "إعادة توجيه",
    "перес",
    "переслано",
    "пересылка",
    "пре",
    "препратено",
    "转发",
    "转寄",
    "轉寄",
    "転送",
    "전달",
    "ส่งต่อ",
    "முன்னனுப்பு",
    "chuyển tiếp",
];

/// The first of the lines above what is forwarded.
const FORWARDED: &str = "---------- Forwarded message ----------";

/// The original, as it goes under what is typed. [`Quote::new`] and [`Quote::forward`] make one that
/// comes back the same.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Quote {
    /// Whether it is forwarded, and not answered. Then nothing goes before each line of its text.
    pub is_forward: bool,
    /// Who wrote it and when, on one line. Above what is forwarded, the lines that say that, with
    /// nothing empty among them.
    pub attribution: String,
    /// Its text, without the `> ` that goes before each line of it in a reply.
    pub text: String,
    /// Its HTML, already made safe: what goes inside the `<blockquote>`.
    pub html: String,
    /// The pictures of its own that the HTML shows, by `cid:`.
    pub pictures: Vec<Picture>,
}

/// A picture that a quote shows, but for what it holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Picture {
    /// Without angle brackets.
    pub content_id: String,
    /// Its MIME type.
    pub content_type: String,
}

impl Quote {
    /// That of a reply.
    pub fn new(attribution: &str, text: &str, html: &str, pictures: Vec<Picture>) -> Quote {
        Quote {
            attribution: one_spaced(&one_line(attribution)),
            ..Quote::settled(text, html, pictures)
        }
    }

    /// That of a forward, below these lines, such as [`forwarded_from`] gives.
    pub fn forward(header: &str, text: &str, html: &str, pictures: Vec<Picture>) -> Quote {
        let header = settled(header);
        let lines = header.lines().map(|line| one_spaced(&one_line(line)));
        let lines: Vec<String> = lines.filter(|line| !line.is_empty()).collect();
        Quote {
            is_forward: true,
            attribution: lines.join("\n"),
            ..Quote::settled(text, html, pictures)
        }
    }

    fn settled(text: &str, html: &str, pictures: Vec<Picture>) -> Quote {
        let text = settled(text);
        let lines: Vec<&str> = text.trim_end().lines().map(str::trim_end).collect();
        let first = lines.iter().position(|line| !line.is_empty());
        Quote {
            is_forward: false,
            attribution: String::new(),
            text: lines[first.unwrap_or(lines.len())..].join("\n"),
            html: settled(html).trim().to_owned(),
            pictures,
        }
    }
}

/// The line with one space between two words.
fn one_spaced(line: &str) -> String {
    let words: Vec<&str> = line.split_whitespace().collect();
    words.join(" ")
}

/// What the text part of a reply or a forward says.
pub(crate) fn with_quote_as_text(typed: &str, quote: &Quote) -> String {
    let mut text = format!("{typed}\n\n{}", quote.attribution);
    if quote.is_forward {
        if !quote.text.is_empty() {
            text.push_str("\n\n");
            text.push_str(&quote.text);
        }
        return text;
    }
    for line in quote.text.lines() {
        text.push_str(if line.is_empty() { "\n>" } else { "\n> " });
        text.push_str(line);
    }
    text
}

const HTML_START: &str = "<!DOCTYPE html>\n<html><body>\n\
    <div dir=\"auto\" style=\"white-space: pre-wrap\">";
const HTML_ATTRIBUTION: &str = "</div>\n<br>\n<div dir=\"auto\">";
// It cuts off what would show above it, whatever the original says of how large its letters are.
const HTML_QUOTE: &str = "</div>\n<blockquote type=\"cite\" style=\"margin: 8px 0 0 0; \
    border-left: 2px solid #c0c0c0; padding: 0 0 0 12px; overflow-y: clip\">\n";
const HTML_END: &str = "\n</blockquote>\n</body></html>";
// Not as a quote, which some mail apps fold away or colour: it is what the message is for.
const HTML_FORWARD: &str = "</div>\n<br>\n<div style=\"overflow-y: clip\">\n";
const HTML_FORWARD_END: &str = "\n</div>\n</body></html>";

/// What goes round the HTML of a quote.
fn html_round(is_forward: bool) -> (&'static str, &'static str) {
    if is_forward {
        (HTML_FORWARD, HTML_FORWARD_END)
    } else {
        (HTML_QUOTE, HTML_END)
    }
}

/// What the HTML part of a reply or a forward says.
pub(crate) fn with_quote_as_html(typed: &str, quote: &Quote) -> String {
    let mut html = String::with_capacity(typed.len() + quote.html.len() + 1024);
    html.push_str(HTML_START);
    push_text_as_html(typed, &mut html);
    html.push_str(HTML_ATTRIBUTION);
    push_text_as_html(&quote.attribution, &mut html);
    let (before, after) = html_round(quote.is_forward);
    html.push_str(before);
    html.push_str(&quote.html);
    html.push_str(after);
    html
}

/// Reads back what was typed, and the quote but for its pictures. `None` if it isn't just what
/// [`with_quote_as_text`] and [`with_quote_as_html`] make of them.
pub(crate) fn read_quote(text: &str, html: &str) -> Option<(String, Quote)> {
    let rest = html.strip_prefix(HTML_START)?;
    let (typed, rest) = rest.split_once(HTML_ATTRIBUTION)?;
    // No tag is in what is above the quote but a line break, so its end is the first of these.
    let end = rest.find("</div>")?;
    let (attribution, rest) = rest.split_at(end);
    let is_forward = rest.starts_with(HTML_FORWARD);
    let (before, after) = html_round(is_forward);
    let quoted = rest.strip_prefix(before)?.strip_suffix(after)?;
    let typed = html_as_text(typed)?;
    let attribution = html_as_text(attribution)?;
    let below = text
        .strip_prefix(&typed)?
        .strip_prefix("\n\n")?
        .strip_prefix(&attribution)?;
    let quoted_text = if is_forward {
        below.trim_start_matches('\n').to_owned()
    } else {
        let lines = below.lines().skip(1).map(|line| {
            let line = line.strip_prefix('>')?;
            Some(line.strip_prefix(' ').unwrap_or(line))
        });
        lines.collect::<Option<Vec<&str>>>()?.join("\n")
    };
    let again = if is_forward {
        Quote::forward
    } else {
        Quote::new
    };
    let quote = again(&attribution, &quoted_text, quoted, Vec::new());
    let is_same =
        with_quote_as_text(&typed, &quote) == text && with_quote_as_html(&typed, &quote) == html;
    is_same.then_some((typed, quote))
}

/// Plain text as HTML that shows its line breaks, its spaces and its tabs, also in a mail app that
/// knows nothing of `white-space`.
pub fn text_as_html(text: &str) -> String {
    text_as_html_within(text, usize::MAX).unwrap_or_default()
}

/// [`text_as_html`], or `None` if that would be much longer than `longest`, in bytes.
pub fn text_as_html_within(text: &str, longest: usize) -> Option<String> {
    const STOP: usize = 8;
    let text = settled(text);
    let mut html = String::with_capacity(text.len());
    for (at, line) in text.lines().enumerate() {
        if at > 0 {
            html.push_str("<br>");
        }
        if line.contains('\t') {
            let mut column = 0;
            // A tab is eight spaces at most, so a long line of them is looked at in parts.
            let mut spaced = String::new();
            for c in line.chars() {
                let width = if c == '\t' { STOP - column % STOP } else { 1 };
                match c {
                    '\t' => spaced.extend(std::iter::repeat_n('\u{20}', width)),
                    c => spaced.push(c),
                }
                column += width;
                if spaced.len() > longest {
                    return None;
                }
            }
            push_text_as_html(&spaced, &mut html);
        } else {
            push_text_as_html(line, &mut html);
        }
        if html.len() > longest {
            return None;
        }
    }
    Some(html)
}

fn push_text_as_html(text: &str, html: &mut String) {
    let mut before = '\n';
    for c in text.chars() {
        match c {
            '\n' => html.push_str("<br>"),
            ' ' if matches!(before, ' ' | '\n') => html.push_str("&nbsp;"),
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            _ => html.push(c),
        }
        before = c;
    }
}

/// Reads [`push_text_as_html`] back. Anything it doesn't write is `None`, or gives a text that it
/// makes something else of.
fn html_as_text(html: &str) -> Option<String> {
    const WRITTEN: [(&str, char); 5] = [
        ("<br>", '\n'),
        ("&nbsp;", ' '),
        ("&amp;", '&'),
        ("&lt;", '<'),
        ("&gt;", '>'),
    ];
    let mut text = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find(['<', '&']) {
        text.push_str(&rest[..at]);
        rest = &rest[at..];
        let (written, c) = WRITTEN.iter().find(|(w, _)| rest.starts_with(w))?;
        text.push(*c);
        rest = &rest[written.len()..];
    }
    text.push_str(rest);
    Some(text)
}

/// The text that a message shows, for a reply to quote, or `None` if it has only HTML. With an HTML
/// part where the text would be, as before a mailing list's footer, it is the text of that too.
pub fn quotable_text(raw: &[u8]) -> Option<String> {
    let message = mail_parser::MessageParser::new().parse(raw)?;
    let mut has_text = false;
    let mut texts = Vec::new();
    for part in message.root().text_body() {
        let text = part.text().unwrap_or_default();
        match part.kind() {
            PartKind::Text => {
                has_text |= !text.trim().is_empty();
                texts.push(text.into_owned());
            }
            PartKind::Html => texts.push(html_to_text(&text)),
            _ => {}
        }
    }
    has_text.then(|| texts.join("\n"))
}

/// The text of an HTML body.
pub fn html_to_text(html: &str) -> String {
    mail_parser::html_to_text(html)
}

/// The subject of a reply. Both have the same [`subject_key`], or the server would put the reply in
/// a Thread of its own.
pub fn reply_subject(subject: &str) -> String {
    let subject = one_line(subject);
    let subject = subject.trim();
    if begins_with(subject, REPLY_PREFIXES) {
        return subject.to_owned();
    }
    let reply = format!("Re: {subject}");
    let reply = reply.trim_end();
    if subject_key(reply) == subject_key(subject) {
        reply.to_owned()
    } else {
        subject.to_owned()
    }
}

/// The subject of a forward.
pub fn forward_subject(subject: &str) -> String {
    let subject = one_line(subject);
    let subject = subject.trim();
    if begins_with(subject, FORWARD_PREFIXES) {
        return subject.to_owned();
    }
    format!("Fwd: {subject}").trim_end().to_owned()
}

/// Whether the subject begins with one of these prefixes, which may have a counter after it, as in
/// `Re[2]:`.
fn begins_with(subject: &str, prefixes: &[&str]) -> bool {
    let Some((prefix, _)) = subject.split_once(':') else {
        return false;
    };
    let prefix = prefix.trim();
    if prefix.len() > LONGEST_PREFIX {
        return false;
    }
    let prefix = prefix.to_lowercase();
    let is_counter =
        |c: char| c.is_ascii_digit() || matches!(c, '[' | ']' | '(' | ')') || c.is_whitespace();
    [prefix.as_str(), prefix.trim_end_matches(is_counter)]
        .iter()
        .any(|prefix| prefixes.contains(prefix))
}

/// Whether this can go in a header as a Message-ID, without angle brackets.
pub(crate) fn is_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= LONGEST_ID
        && id
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'<' | b'>'))
}

/// The `In-Reply-To` of a reply to this message and its `References`, without angle brackets. An
/// original with no Message-ID, or one that a header can't hold, gives neither.
///
/// Of more `References` than are of use, the ones in the middle go: the first says where the
/// Thread began, and the last ones are the nearest.
pub fn reply_references(original: &ParsedMessage) -> (String, Vec<String>) {
    let bare = |id: &String| -> Option<String> {
        let id = id.strip_prefix('<')?.strip_suffix('>')?;
        is_id(id).then(|| id.to_owned())
    };
    let Some(id) = original.message_id.as_ref().and_then(bare) else {
        return Default::default();
    };
    let before = match (&original.references[..], &original.in_reply_to[..]) {
        ([], one @ [_]) => one,
        (references, _) => references,
    };
    let mut seen = HashSet::from([id.clone()]);
    let mut references: Vec<String> = before
        .iter()
        .filter_map(bare)
        .filter(|id| seen.insert(id.clone()))
        .collect();
    let mut left = REFERENCES_BYTES;
    let nearest = references.iter().skip(1).rev().take(MOST_REFERENCES - 2);
    let kept = nearest
        .take_while(|id| {
            let room = left.checked_sub(id.len() + 3);
            left = room.unwrap_or(0);
            room.is_some()
        })
        .count();
    let end = references.len().saturating_sub(kept);
    references.drain(end.min(1)..end);
    references.push(id.clone());
    (id, references)
}

/// The line above a quote, such as `On 28 Dec 2026 at 10:04, Grace Hopper <grace@example.org>
/// wrote:`. `date` is in RFC 3339, and the time is what a clock `utc_offset` seconds ahead of UTC
/// said.
pub fn attribution(date: &str, utc_offset: i32, from: Option<&Person>) -> String {
    let who = from.map_or_else(|| "someone".into(), named);
    format!("On {}, {who} wrote:", when(date, utc_offset))
}

/// The lines above what is forwarded: that it is, then who the original is from, when it was
/// written, its subject and who it went to, but for what it doesn't say. Nothing says who had a
/// blind copy. `date` and `utc_offset` are as for [`attribution`].
pub fn forwarded_from(original: &ParsedMessage, date: &str, utc_offset: i32) -> String {
    let mut lines = FORWARDED.to_owned();
    for (name, says) in [
        ("From", people_line(&original.from)),
        ("Date", when(date, utc_offset)),
        ("Subject", cut(&plain(&original.subject))),
        ("To", people_line(&original.to)),
        ("Cc", people_line(&original.cc)),
    ] {
        if !says.is_empty() {
            lines.push_str(&format!("\n{name}: {says}"));
        }
    }
    lines
}

/// As many of the people as a line holds, and how many more there are.
fn people_line(people: &[Person]) -> String {
    let mut line = String::new();
    for (at, person) in people.iter().enumerate() {
        let person = cut(&named(person));
        if at > 0 && line.chars().count() + person.chars().count() > LONGEST_LINE {
            let left = people.len() - at;
            let others = if left == 1 { "other" } else { "others" };
            line.push_str(&format!(" and {left} {others}"));
            break;
        }
        if at > 0 {
            line.push_str(", ");
        }
        line.push_str(&person);
    }
    line
}

/// The line, or its start if it is too long, which then says so.
fn cut(line: &str) -> String {
    match line.char_indices().nth(LONGEST_LINE) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line.to_owned(),
    }
}

/// Whether what begins with these lines is a message forwarded inside another, as this and Gmail
/// lay it out, and how many of them say what it is.
pub(crate) fn forwarded_lines(lines: &[&str]) -> Option<usize> {
    let [first, second, ..] = lines else {
        return None;
    };
    let is_first = first.starts_with("-----")
        && first.ends_with("-----")
        && first.trim_matches('-').trim() == "Forwarded message";
    // An original can say nothing of who it is from, but this always says when it was.
    let is_second = second.starts_with("From:") || second.starts_with("Date:");
    if !is_first || !is_second {
        return None;
    }
    let end = lines.iter().position(|line| line.is_empty());
    Some(end.unwrap_or(lines.len()))
}

/// When it was, such as `28 Dec 2026 at 10:04`.
fn when(date: &str, utc_offset: i32) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    const DAY: i64 = 24 * 60 * 60;
    let at = DateTime::parse_rfc3339(date).map_or(0, |date| date.to_timestamp());
    let at = DateTime::from_timestamp(at + i64::from(utc_offset).clamp(-DAY, DAY));
    let month = MONTHS[usize::from(at.month.clamp(1, 12)) - 1];
    format!(
        "{} {month} {} at {:02}:{:02}",
        at.day, at.year, at.hour, at.minute
    )
}

/// Someone by name and address, or by address alone.
fn named(person: &Person) -> String {
    let name = person.name.as_deref().map(plain_name).unwrap_or_default();
    let address = plain_name(&person.address);
    if name.is_empty() || name.eq_ignore_ascii_case(&address) {
        address
    } else {
        format!("{name} <{address}>")
    }
}

/// A name for the middle of a line, without what turns the rest of it round.
fn plain_name(name: &str) -> String {
    plain(name).chars().take(LONGEST_NAME).collect()
}

/// Text for one line, without what turns the rest of that round.
fn plain(text: &str) -> String {
    let turns = |c: char| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    one_line(text).replace(turns, "").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_prefix_is_one_that_threading_knows() {
        for prefix in REPLY_PREFIXES {
            assert_eq!(subject_key(&format!("{prefix}: Lunch")), "lunch");
        }
        for prefix in FORWARD_PREFIXES {
            assert_eq!(subject_key(&format!("{prefix}: Lunch")), "lunch");
            assert!(!REPLY_PREFIXES.contains(prefix));
        }
    }
}

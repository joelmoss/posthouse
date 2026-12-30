//! Parse and build email, threading keys and HTML sanitising.
//!
//! Plain library, no I/O, shared by the engine and the server. The rules it
//! follows are in docs/receiving-mail.md.

mod draft;
mod reply;
mod skim;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

pub use draft::{
    AT_SIGNS, Draft, DraftFile, FoundFile, Frame, LINE_BYTES, LINE_LEN, build_draft, encode_lines,
    encoded_len, frame_draft, largest_file, list_people, longest_frame, named_in, read_draft,
    read_draft_and_files, settled_name,
};
use mail_parser::{DateTime, Encoding, Header, MessageParser, MessagePart, MessageRef, PartKind};
pub use posthouse_protocol::{Attachment, Person};
pub use reply::{
    Picture, Quote, attribution, forward_subject, forwarded_from, html_to_text, quotable_text,
    reply_references, reply_subject, text_as_html, text_as_html_within,
};
use serde::{Deserialize, Serialize};
pub use skim::{Skim, Skimmed, SpanDecoder};

/// The longest snippet, in characters.
const SNIPPET_CHARS: usize = 200;
/// How far back from the end of a long snippet it may be cut, to end on a
/// whole word.
const SNIPPET_WORD_SLACK: usize = 20;
/// How much of the text body is read for the snippet, in characters. Enough
/// for a reply written below a long quote.
const PLAIN_PREFIX_CHARS: usize = 16 * 1024;
const HTML_PREFIX_CHARS: usize = 256 * 1024;
/// The longest `cid:` reference looked for in HTML, in bytes.
const CONTENT_ID_MAX_BYTES: usize = 256;

/// What a raw message says about itself: every field a Message row holds
/// that comes from the message, and its threading keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedMessage {
    /// Its `Date` header in UTC, as RFC 3339, or `None` if missing or
    /// unreadable.
    pub date: Option<String>,
    pub from: Vec<Person>,
    pub to: Vec<Person>,
    pub cc: Vec<Person>,
    /// Only a message on its way out has any: whoever sends it takes the
    /// header out first ([`strip_headers`]).
    pub bcc: Vec<Person>,
    /// Which of its `To`, `Cc` and `Bcc` headers name somebody with no
    /// address, such as `ann` in `To: ann, bob@example.org`. They are left
    /// out of the lists above, which is all that can be done with a message
    /// received, but one being sent would go to fewer people than it says.
    pub without_address: Vec<&'static str>,
    pub reply_to: Vec<Person>,
    /// Its `Subject` header, decoded; `""` if missing.
    pub subject: String,
    /// Its `Message-ID`, in angle brackets.
    pub message_id: Option<String>,
    /// The Message-IDs of `In-Reply-To`, in angle brackets.
    pub in_reply_to: Vec<String>,
    /// The Message-IDs of `References`, oldest first, in angle brackets.
    pub references: Vec<String>,
    /// The subject without reply and forward prefixes or list tags, in lower
    /// case with its whitespace collapsed (see [`subject_key`]).
    pub subject_key: String,
    /// Up to about 200 characters of its text, for the message list.
    pub snippet: String,
    pub attachments: Vec<Attachment>,
    /// Where each attachment's body lies in the raw message, in the same
    /// order as `attachments`. Not synced: the server keeps them so a
    /// download can read only the part it needs.
    pub attachment_spans: Vec<AttachmentSpan>,
}

/// Where an attachment's body lies in the raw message, still
/// transfer-encoded: `raw[start..end]`, decoded with `encoding`, is the
/// attachment. With its MIME type and `charset`, it is all
/// [`decode_span`] needs to give what [`decode_part`] would.
///
/// It is stored as JSON under its part number, so the part number itself
/// isn't in its JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentSpan {
    /// Its part number, as in its [`Attachment`].
    #[serde(skip)]
    pub part: String,
    /// The byte its body starts at.
    pub start: u64,
    /// The byte after its body ends.
    pub end: u64,
    pub encoding: TransferEncoding,
    /// Its MIME type, as in its [`Attachment`].
    pub content_type: String,
    /// The `charset` of its Content-Type, as [`DecodedPart`] has it.
    pub charset: Option<String>,
}

/// How a part's body is encoded for sending. Its JSON is `none`, `base64`
/// or `quoted-printable`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransferEncoding {
    /// As it is: `7bit`, `8bit`, `binary`, no `Content-Transfer-Encoding`,
    /// or one that isn't known.
    None,
    Base64,
    QuotedPrintable,
}

/// One MIME part, decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedPart {
    /// Its MIME type, such as `application/pdf`.
    pub content_type: String,
    /// The `charset` of its Content-Type, in lower case, such as
    /// `iso-8859-1`. The body is still in it.
    pub charset: Option<String>,
    pub filename: Option<String>,
    /// Its bytes, with the transfer encoding (base64 or quoted-printable)
    /// undone.
    pub body: Vec<u8>,
}

/// Parses a raw message. It never fails: a malformed message gives whatever
/// fields could be read, and bytes that aren't a message give empty ones.
pub fn parse(raw: &[u8]) -> ParsedMessage {
    let Some(message) = MessageParser::new().parse(raw) else {
        return ParsedMessage::default();
    };
    let root = message.root();
    let subject = root.subject().unwrap_or_default().to_owned();

    ParsedMessage {
        date: root.date().and_then(utc_rfc3339),
        // Everyone in every copy of the header, should it be repeated, so a
        // sender or a recipient is never missed.
        from: root.all_from().flat_map(people).collect(),
        to: root.all_to().flat_map(people).collect(),
        cc: root.all_cc().flat_map(people).collect(),
        bcc: root.all_bcc().flat_map(people).collect(),
        without_address: [
            ("To", root.all_to().any(misses_an_address)),
            ("Cc", root.all_cc().any(misses_an_address)),
            ("Bcc", root.all_bcc().any(misses_an_address)),
        ]
        .into_iter()
        .filter_map(|(header, misses)| misses.then_some(header))
        .collect(),
        reply_to: root.reply_to().map(people).unwrap_or_default(),
        message_id: root.message_id().filter(|id| !id.is_empty()).map(bracketed),
        in_reply_to: message_ids(root.in_reply_to()),
        references: message_ids(root.references()),
        subject_key: subject_key(&subject),
        snippet: snippet(&root),
        attachments: attachments(&root),
        attachment_spans: attachment_spans(&root),
        subject,
    }
}

/// Takes every header with one of these names out of a raw message, in any
/// case. Nothing else changes.
///
/// What a header is, and where it ends, is the parser's word alone, as it is
/// for [`parse`]. A second opinion here could leave in a `Bcc` that `parse`
/// read a recipient from, however oddly it was laid out.
///
/// A name that ends in `*`, such as `Resent-*`, is every one that begins so.
pub fn strip_headers(raw: &mut Vec<u8>, names: &[&str]) {
    let Some(message) = MessageParser::new().parse_headers(raw) else {
        return;
    };
    let going: Vec<Range<usize>> = message
        .root()
        .headers()
        .iter()
        .filter(|header| is_named(header, names))
        .map(|header| {
            // With whatever the parser passed over at the start of its line.
            // Left behind, a space would join the next header to the last.
            let field = header.offset_field() as usize;
            let line = raw[..field].iter().rposition(|&byte| byte == b'\n');
            line.map_or(0, |end| end + 1)..header.offset_end() as usize
        })
        .collect();
    for header in going.into_iter().rev() {
        raw.drain(header);
    }
}

/// Whether a raw message has a header with one of these names, as [`strip_headers`] takes them.
pub fn has_header(raw: &[u8], names: &[&str]) -> bool {
    let message = MessageParser::new().parse_headers(raw);
    message.is_some_and(|message| {
        let root = message.root();
        root.headers().iter().any(|header| is_named(&header, names))
    })
}

fn is_named(header: &Header<'_>, names: &[&str]) -> bool {
    let has = header.raw_name().as_bytes();
    names.iter().any(|name| match name.strip_suffix('*') {
        Some(start) => has
            .get(..start.len())
            .is_some_and(|has| has.eq_ignore_ascii_case(start.as_bytes())),
        None => has.eq_ignore_ascii_case(name.as_bytes()),
    })
}

/// Whether a raw message has one `From` header, which holds one person with an address and nothing
/// else. [`parse`] gives the people it can: it passes over anyone without an address, a group's
/// name, and a second header that names nobody. Another program may show any of those.
pub fn is_from_one_person(raw: &[u8]) -> bool {
    let Some(message) = MessageParser::new().parse_headers(raw) else {
        return false;
    };
    let root = message.root();
    let mut headers = root.headers().iter().filter(|h| is_named(h, &["From"]));
    if headers.next().is_none() || headers.next().is_some() {
        return false;
    }
    let mut people = root.all_from().flat_map(|list| list.iter());
    let is_one = matches!(people.next(), Some(mail_parser::Address::Mailbox(person))
                          if address(&person).is_some());
    is_one && people.next().is_none()
}

/// A raw message with every line ending CRLF, as mail is sent. A file saved
/// on a Mac or Linux has LF alone.
pub fn with_crlf(raw: Vec<u8>) -> Vec<u8> {
    let bare = raw
        .iter()
        .enumerate()
        .filter(|&(i, &byte)| byte == b'\n' && (i == 0 || raw[i - 1] != b'\r'))
        .count();
    if bare == 0 {
        return raw;
    }
    let mut out = Vec::with_capacity(raw.len() + bare);
    for byte in raw {
        if byte == b'\n' && out.last() != Some(&b'\r') {
            out.push(b'\r');
        }
        out.push(byte);
    }
    out
}

/// Lays a raw message's headers and line endings out as mail must be, so that a mail server finds
/// the headers and the body that the parser did. Its lines must already end in CRLF
/// ([`with_crlf`]). The headers of its parts, and of messages attached to it, stay as they are.
///
/// - Its headers are the ones the parser reads, each with nothing before its name or between its
///   name and its colon. A line that is no header, or whose name mail can't hold, is left out: a
///   mail server would end the headers there, and show the rest as text. Nothing is lost if
///   [`only_headers_before_the_body`] was asked first.
/// - An empty line ends them, where the parser says they end.
/// - A CR just before a line ending goes, and one anywhere else becomes a space.
pub fn lay_out(raw: &mut Vec<u8>) {
    if let Some(message) = MessageParser::new().parse_headers(raw) {
        let root = message.root();
        let body = root.root_part().offset_body() as usize;
        let mut head = Vec::with_capacity(body + 2);
        for header in root.headers().iter() {
            let Some(name) = header_name(raw, &header) else {
                continue;
            };
            head.extend_from_slice(name);
            head.push(b':');
            head.extend_from_slice(
                &raw[header.offset_start() as usize..header.offset_end() as usize],
            );
            if !head.ends_with(b"\n") {
                head.extend_from_slice(b"\r\n");
            }
        }
        head.extend_from_slice(b"\r\n");
        raw.splice(..body, head);
    }
    settle_crs(raw);
}

/// Whether every line of a raw message before its body belongs to a header that mail can hold.
///
/// One that doesn't may be the start of its text, when nothing divides that from the headers.
/// [`lay_out`] would leave it out. The `From ` line that a mailbox file puts before each message
/// is never text, so as the first line it is passed over.
pub fn only_headers_before_the_body(raw: &[u8]) -> bool {
    let raw = after_from_line(raw);
    let Some(message) = MessageParser::new().parse_headers(raw) else {
        return raw.trim_ascii().is_empty();
    };
    let root = message.root();
    let mut read = 0;
    for header in root.headers().iter() {
        let before = &raw[read..header.offset_field() as usize];
        if !before.trim_ascii().is_empty() || header_name(raw, &header).is_none() {
            return false;
        }
        read = header.offset_end() as usize;
    }
    let body = root.root_part().offset_body() as usize;
    raw[read..body].trim_ascii().is_empty()
}

/// A raw message without the line a mailbox file puts before it, if it has one. An indented line
/// after it would go on with it for the parser, and be left out with it, so then it stays.
fn after_from_line(raw: &[u8]) -> &[u8] {
    let is_header = |rest: &[u8]| rest.trim_ascii_start().starts_with(b":");
    match raw.strip_prefix(b">").unwrap_or(raw).strip_prefix(b"From ") {
        Some(rest) if !is_header(rest) => {
            let end = raw.iter().position(|&byte| byte == b'\n');
            let after = end.map_or(&[][..], |end| &raw[end + 1..]);
            if after.starts_with(b" ") || after.starts_with(b"\t") {
                raw
            } else {
                after
            }
        }
        _ => raw,
    }
}

/// The header's name as the raw message has it, if mail can hold it and it is the name the parser
/// read.
fn header_name<'a>(raw: &'a [u8], header: &Header<'_>) -> Option<&'a [u8]> {
    let colon = header.offset_start() as usize - 1;
    let name = raw[header.offset_field() as usize..colon].trim_ascii_end();
    (name == header.raw_name().as_bytes() && name.iter().all(is_name_byte)).then_some(name)
}

/// Whether a header's name can hold it (RFC 5322, section 2.2).
fn is_name_byte(byte: &u8) -> bool {
    byte.is_ascii_graphic() && *byte != b':'
}

/// Takes out every CR that comes just before a line ending, and makes a space of any other that
/// is no part of one.
fn settle_crs(raw: &mut Vec<u8>) {
    let mut kept = 0;
    let mut read = 0;
    while read < raw.len() {
        let crs = raw[read..]
            .iter()
            .take_while(|&&byte| byte == b'\r')
            .count();
        read += crs;
        if crs > 0 && raw.get(read) == Some(&b'\n') {
            raw[kept] = b'\r';
            kept += 1;
        } else {
            raw[kept..kept + crs].fill(b' ');
            kept += crs;
        }
        if let Some(&byte) = raw.get(read) {
            raw[kept] = byte;
            kept += 1;
            read += 1;
        }
    }
    raw.truncate(kept);
}

/// What a message shows as its body, and the parts its HTML can refer to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageBody {
    pub text: BodyText,
    /// Each part with a Content-ID, by that Content-ID in lower case without
    /// angle brackets, mapped to its IMAP part number, as [`decode_part`]
    /// takes it. Parts of a message forwarded inside it aren't included.
    pub content_ids: BTreeMap<String, String>,
}

/// A message's body, decoded from its charset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BodyText {
    /// The parts of its HTML body, in order: each HTML part as it is, and
    /// each text part, such as a mailing list's footer, escaped in a
    /// `<div style="white-space: pre-wrap">`.
    Html(String),
    /// The text parts of its text body, in order, when it has no HTML.
    Text(String),
}

impl Default for BodyText {
    fn default() -> BodyText {
        BodyText::Text(String::new())
    }
}

/// The body a message shows: its HTML if it has any, else its text. It
/// never fails: bytes that aren't a message give an empty text body.
pub fn body(raw: &[u8]) -> MessageBody {
    let Some(message) = MessageParser::new().parse(raw) else {
        return MessageBody::default();
    };
    let root = message.root();
    let html_body: Vec<_> = root.html_body().collect();
    let text = if html_body
        .iter()
        .any(|part| matches!(part.kind(), PartKind::Html))
    {
        BodyText::Html(
            html_body
                .iter()
                .filter_map(|part| match part.kind() {
                    PartKind::Html => Some(part.text().unwrap_or_default().into_owned()),
                    // Text standing in for an HTML part, such as a mailing
                    // list's footer: shown as text.
                    PartKind::Text => Some(format!(
                        r#"<div style="white-space: pre-wrap">{}</div>"#,
                        escape_html(&part.text().unwrap_or_default())
                    )),
                    // Media no `cid:` uses is an attachment.
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        )
    } else {
        BodyText::Text(
            root.text_body()
                .filter(|part| matches!(part.kind(), PartKind::Text))
                .map(|part| part.text().unwrap_or_default().into_owned())
                .collect::<Vec<_>>()
                .join("\n"),
        )
    };
    let content_ids = content_ids(&leaf_parts(&root));
    MessageBody { text, content_ids }
}

/// Text escaped for HTML.
fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// The key a reply's subject is compared against, to tell whether it
/// still belongs to its Thread: the subject without `Re:`, `Fwd:` and their
/// translations, however often they repeat, and without `[list-tag]`s, in
/// lower case, with its whitespace collapsed.
pub fn subject_key(subject: &str) -> String {
    collapse_whitespace(mail_parser::thread_name(subject)).to_lowercase()
}

/// Decodes the part with an IMAP part number, such as `"2"` or `"1.2"`, for
/// `/raw/{hash}/parts/{part}`. `None` when there is no such part.
pub fn decode_part(raw: &[u8], number: &str) -> Option<DecodedPart> {
    let message = MessageParser::new().parse(raw)?;
    Some(decoded(&find_part(&message.root(), number)?))
}

/// Decodes each part with one of these numbers, one at a time in their order, and gives it to
/// `read` with where it is among them. As [`decode_part`] does for one, but the message is parsed
/// once. Parts of a message forwarded inside it aren't found.
pub fn each_part(raw: &[u8], numbers: &[&str], mut read: impl FnMut(usize, DecodedPart)) {
    let Some(message) = MessageParser::new().parse(raw) else {
        return;
    };
    let leaves: HashMap<String, MessagePart<'_>> =
        leaf_parts(&message.root()).into_iter().collect();
    for (at, number) in numbers.iter().enumerate() {
        if let Some(part) = leaves.get(*number) {
            read(at, decoded(part));
        }
    }
}

fn decoded(part: &MessagePart<'_>) -> DecodedPart {
    DecodedPart {
        content_type: content_type(part),
        charset: charset(part),
        filename: filename(part),
        body: part.decoded().into_owned(),
    }
}

/// The type of each part with one of these numbers, with its parameters, such as `text/csv;
/// charset=windows-1252`. Its bare type if a draft's file can't have those ([`DraftFile`]). `None`
/// where there is no such part, or it is one of a message forwarded inside this. The message is
/// parsed once.
pub fn full_types(raw: &[u8], numbers: &[&str]) -> Vec<Option<String>> {
    let Some(message) = MessageParser::new().parse(raw) else {
        return vec![None; numbers.len()];
    };
    let leaves: HashMap<String, MessagePart<'_>> =
        leaf_parts(&message.root()).into_iter().collect();
    let full = |part| draft::full_type(part).unwrap_or_else(|| content_type(part));
    numbers.iter().map(|n| leaves.get(*n).map(full)).collect()
}

/// Decodes an attachment from its span alone, where `encoded` is
/// `raw[span.start..span.end]`. It gives the same body, MIME type and
/// `charset` as [`decode_part`] without the rest of the message, but no
/// filename.
pub fn decode_span(span: &AttachmentSpan, encoded: &[u8]) -> DecodedPart {
    let encoding = match span.encoding {
        TransferEncoding::None => Encoding::None,
        TransferEncoding::Base64 => Encoding::Base64,
        TransferEncoding::QuotedPrintable => Encoding::QuotedPrintable,
    };
    DecodedPart {
        content_type: span.content_type.clone(),
        charset: span.charset.clone(),
        filename: None,
        body: encoding.decode(encoded).into_owned(),
    }
}

/// What is left of a message `len` bytes long once what its attachments hold is taken out: the
/// ranges of it to keep, in order. Their headers stay, so every part keeps its number and [`body`]
/// gives the same. `None` if these spans can't be of such a message.
pub fn without_attachments(spans: &[AttachmentSpan], len: u64) -> Option<Vec<Range<u64>>> {
    let mut spans: Vec<_> = spans.iter().map(|span| span.start..span.end).collect();
    spans.sort_unstable_by_key(|span| span.start);
    let mut kept = Vec::with_capacity(spans.len() + 1);
    let mut from = 0;
    for span in spans {
        if span.start < from || span.end < span.start || span.end > len {
            return None;
        }
        kept.push(from..span.start);
        from = span.end;
    }
    kept.push(from..len);
    kept.retain(|range| !range.is_empty());
    Some(kept)
}

/// The `charset` of a part's Content-Type, in lower case.
fn charset(part: &MessagePart<'_>) -> Option<String> {
    part.content_type()
        .and_then(|content_type| content_type.attribute("charset"))
        .map(str::trim)
        .filter(|charset| !charset.is_empty())
        .map(str::to_lowercase)
}

fn utc_rfc3339(date: DateTime) -> Option<String> {
    date.is_valid()
        .then(|| DateTime::from_timestamp(date.to_timestamp()).to_rfc3339())
}

fn people(list: mail_parser::AddressList<'_>) -> Vec<Person> {
    list.mailboxes()
        .filter_map(|mailbox| {
            let address = address(&mailbox)?;
            Some(Person {
                name: mailbox
                    .name()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned),
                address: address.to_owned(),
            })
        })
        .collect()
}

/// Whether anyone in the list has no address. An empty group has nobody.
fn misses_an_address(list: mail_parser::AddressList<'_>) -> bool {
    list.mailboxes().any(|mailbox| address(&mailbox).is_none())
}

fn address<'m>(mailbox: &mail_parser::Mailbox<'m>) -> Option<&'m str> {
    mailbox.address().filter(|address| !address.is_empty())
}

fn message_ids(list: Option<mail_parser::TextList<'_>>) -> Vec<String> {
    list.map(|list| {
        list.iter()
            .filter(|id| !id.is_empty())
            .map(bracketed)
            .collect()
    })
    .unwrap_or_default()
}

fn bracketed(id: &str) -> String {
    format!("<{id}>")
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// Part numbers

/// Every part of the message that isn't a multipart, with its IMAP part
/// number, in order. A forwarded message (`message/rfc822`) is one part:
/// its own parts aren't walked.
fn leaf_parts<'m>(message: &MessageRef<'m>) -> Vec<(String, MessagePart<'m>)> {
    fn walk<'m>(part: MessagePart<'m>, number: String, out: &mut Vec<(String, MessagePart<'m>)>) {
        if part.is_multipart() {
            for (index, child) in part.children().enumerate() {
                walk(child, format!("{number}.{}", index + 1), out);
            }
        } else {
            out.push((number, part));
        }
    }

    let root = message.root_part();
    let mut out = Vec::new();
    if root.is_multipart() {
        for (index, child) in root.children().enumerate() {
            walk(child, (index + 1).to_string(), &mut out);
        }
    } else {
        out.push(("1".to_owned(), root));
    }
    out
}

/// The part an IMAP part number names. In a message that isn't multipart,
/// `1` is its body. Under a forwarded message numbered `N`, its parts are
/// `N.1`, `N.2` and so on, or `N.1` alone is its body if it has one part.
fn find_part<'m>(message: &MessageRef<'m>, number: &str) -> Option<MessagePart<'m>> {
    let mut part = message.root_part();
    let mut at_message_root = true;

    for index in number.split('.') {
        if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let index: usize = index.parse().ok()?;
        let position = index.checked_sub(1)?;

        if !at_message_root && let Some(nested) = part.nested() {
            part = nested.root_part();
            at_message_root = true;
        }
        part = if part.is_multipart() {
            part.children().nth(position)?
        } else if at_message_root && position == 0 {
            part
        } else {
            return None;
        };
        at_message_root = false;
    }
    Some(part)
}

/// Each part with a Content-ID, by that Content-ID in lower case without
/// angle brackets, mapped to its part number. Of two parts with one
/// Content-ID, the first is kept.
fn content_ids(leaves: &[(String, MessagePart<'_>)]) -> BTreeMap<String, String> {
    let mut content_ids = BTreeMap::new();
    for (number, part) in leaves {
        let Some(id) = part.content_id() else {
            continue;
        };
        let id = id.trim();
        let id = id.strip_prefix('<').unwrap_or(id);
        let id = id.strip_suffix('>').unwrap_or(id);
        if !id.is_empty() {
            content_ids
                .entry(id.to_lowercase())
                .or_insert_with(|| number.clone());
        }
    }
    content_ids
}

// Attachments

fn attachments(message: &MessageRef<'_>) -> Vec<Attachment> {
    attachment_parts(message)
        .into_iter()
        .map(attachment)
        .collect()
}

fn attachment((number, part): (String, MessagePart<'_>)) -> Attachment {
    Attachment {
        part: number,
        filename: filename(&part),
        content_type: content_type(&part),
        size: i64::try_from(part.decoded_len()).unwrap_or(i64::MAX),
    }
}

/// The parts of a message that its HTML names by `cid:`, which aren't among its attachments. One
/// that is in the body besides, as a text, isn't here.
pub fn parts_named_by_html(raw: &[u8]) -> Vec<Attachment> {
    let Some(message) = MessageParser::new().parse(raw) else {
        return Vec::new();
    };
    let leaves = leaf_parts(&message.root());
    let named = named_by_html(&leaves);
    let own = leaves.into_iter().filter(|(number, part)| {
        let is_in_body = part.is_text() && (part.in_text_body() || part.in_html_body());
        named.contains(number) && !is_in_body
    });
    own.map(attachment).collect()
}

/// Where each attachment's body lies in the raw message. Attachments are
/// all parts of the message itself, never of a message forwarded inside
/// it, so their offsets are into the raw message.
fn attachment_spans(message: &MessageRef<'_>) -> Vec<AttachmentSpan> {
    attachment_parts(message)
        .into_iter()
        .map(|(number, part)| span_of(number, &part))
        .collect()
}

fn span_of(number: String, part: &MessagePart<'_>) -> AttachmentSpan {
    AttachmentSpan {
        part: number,
        start: part.offset_body().into(),
        end: part.offset_end().into(),
        encoding: match part.encoding() {
            Encoding::Base64 => TransferEncoding::Base64,
            Encoding::QuotedPrintable => TransferEncoding::QuotedPrintable,
            Encoding::None => TransferEncoding::None,
        },
        content_type: content_type(part),
        charset: charset(part),
    }
}

/// The parts that are attachments, with their part numbers.
fn attachment_parts<'m>(message: &MessageRef<'m>) -> Vec<(String, MessagePart<'m>)> {
    let leaves = leaf_parts(message);
    let shown_by_cid = named_by_html(&leaves);

    leaves
        .into_iter()
        .filter(|(number, part)| {
            let marked = part
                .content_disposition()
                .is_some_and(|disposition| disposition.ctype().eq_ignore_ascii_case("attachment"));
            // A text part with a name is only left out when it shows in the
            // body. Apple Mail marks every attachment as inline.
            let in_body = part.in_text_body() || part.in_html_body();
            let named_file = filename(part).is_some() && !(part.is_text() && in_body);
            let used_inline = shown_by_cid.contains(number);
            // Media the body doesn't show, such as an image after the text
            // or one beside the HTML that no `cid:` uses, is listed.
            let media = content_type(part)
                .split('/')
                .next()
                .is_some_and(|kind| matches!(kind, "image" | "audio" | "video"));
            let unshown = !part.is_text() && !part.is_message() && (in_body || media);
            (marked || named_file || part.is_message() || unshown) && !used_inline
        })
        .collect()
}

/// The numbers of the parts that the HTML shows by `cid:`: for a Content-ID two parts share, the
/// first, as the body maps it.
fn named_by_html(leaves: &[(String, MessagePart<'_>)]) -> HashSet<String> {
    let used_by_html = content_ids_used_by_html(leaves);
    content_ids(leaves)
        .into_iter()
        .filter(|(id, _)| used_by_html.contains(id))
        .map(|(_, number)| number)
        .collect()
}

/// The Content-IDs the message's HTML parts refer to as `cid:…`, in lower
/// case, with `%` escapes undone as the reader undoes them.
fn content_ids_used_by_html(leaves: &[(String, MessagePart<'_>)]) -> HashSet<String> {
    let mut used = HashSet::new();
    for (_, part) in leaves {
        if !matches!(part.kind(), PartKind::Html) {
            continue;
        }
        let html = part.text().unwrap_or_default().to_lowercase();
        let mut rest = html.as_str();
        while let Some(start) = rest.find("cid:") {
            rest = &rest[start + "cid:".len()..];
            // Content-IDs are short. Looking no further, and going on after
            // what was read, keeps a body full of `cid:` linear.
            let limit = rest.floor_char_boundary(CONTENT_ID_MAX_BYTES.min(rest.len()));
            let end = rest[..limit]
                .find(|ch: char| matches!(ch, '"' | '\'' | '>' | ')' | '<') || ch.is_whitespace())
                .unwrap_or(limit);
            used.insert(percent_decode(&rest[..end]).to_lowercase());
            rest = &rest[end..];
        }
    }
    used
}

/// Decodes `%XX` escapes, as a `cid:` URL may have them (RFC 2392).
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .filter(|h| h.iter().all(u8::is_ascii_hexdigit))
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

fn filename(part: &MessagePart<'_>) -> Option<String> {
    part.attachment_name()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// A part's MIME type, in lower case. A part with no Content-Type is
/// `text/plain`, or `message/rfc822` inside a `multipart/digest`.
fn content_type(part: &MessagePart<'_>) -> String {
    match part.content_type() {
        Some(content_type) => match content_type.subtype() {
            Some(subtype) => format!("{}/{}", content_type.ctype(), subtype).to_lowercase(),
            None => "application/octet-stream".to_owned(),
        },
        None if part.is_message() => "message/rfc822".to_owned(),
        None => "text/plain".to_owned(),
    }
}

// The snippet

fn snippet(message: &MessageRef<'_>) -> String {
    let plain = message
        .text_body()
        .find(|part| matches!(part.kind(), PartKind::Text))
        .map(|part| text_prefix(&part, PLAIN_PREFIX_CHARS));
    let text = plain.or_else(|| {
        message
            .html_body()
            .find(|part| matches!(part.kind(), PartKind::Html))
            .map(|part| {
                let html = text_prefix(&part, HTML_PREFIX_CHARS);
                mail_parser::html_to_text(&without_blockquotes(&html))
            })
    });
    text.map(|text| snippet_from_text(&text))
        .unwrap_or_default()
}

/// The start of a text part, decoded from its charset. A charset that can't
/// be decoded gives the bytes read as UTF-8, with any that aren't replaced.
fn text_prefix(part: &MessagePart<'_>, chars: usize) -> String {
    part.text_prefix(chars)
        .map(|text| text.into_owned())
        .unwrap_or_else(|| {
            String::from_utf8_lossy(&part.decoded())
                .chars()
                .take(chars)
                .collect()
        })
}

/// HTML with every `<blockquote>` element, and what it holds, taken out:
/// where an HTML reply puts the message it quotes. Comments are passed over.
/// A blockquote that is never closed is kept, with all that follows it.
fn without_blockquotes(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut depth = 0usize;
    // Where the outermost open blockquote started, in `html` and in `out`.
    let mut opened_at = (0, 0);
    let mut position = 0;

    while position < html.len() {
        let rest = &lower[position..];
        let length = if rest.starts_with("<!--") {
            let length = rest.find("-->").map_or(rest.len(), |end| end + "-->".len());
            if depth == 0 {
                out.push_str(&html[position..position + length]);
            }
            length
        } else if is_tag(rest, "<blockquote") {
            if depth == 0 {
                opened_at = (position, out.len());
            }
            depth += 1;
            tag_end(rest)
        } else if is_tag(rest, "</blockquote") {
            depth = depth.saturating_sub(1);
            tag_end(rest)
        } else {
            let ch = html[position..].chars().next().unwrap_or_default();
            if depth == 0 {
                out.push(ch);
            }
            ch.len_utf8()
        };
        position += length;
    }

    if depth > 0 {
        out.truncate(opened_at.1);
        out.push_str(&html[opened_at.0..]);
    }
    out
}

/// Whether `text` starts with the tag `name`, and not a longer one.
fn is_tag(text: &str, name: &str) -> bool {
    text.starts_with(name)
        && text[name.len()..]
            .chars()
            .next()
            .is_none_or(|ch| ch == '>' || ch == '/' || ch.is_whitespace())
}

/// The length of the tag at the start of `text`, through its `>`.
fn tag_end(text: &str) -> usize {
    text.find('>').map_or(text.len(), |end| end + 1)
}

/// Up to about 200 characters of `text`, without quoted lines or the "On …
/// wrote:" line before them, and with its whitespace collapsed. Of a message
/// that forwards another, it is what stands above that, or else what the other
/// says. A longer text is cut at a word where it can be.
fn snippet_from_text(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let mut kept = Vec::new();
    let mut index = 0;

    while index < lines.len() {
        let line = lines[index];
        if let Some(length) = reply::forwarded_lines(&lines[index..]) {
            // What is above one says why it was sent on. With nothing there, what it says does.
            if kept.iter().any(|line: &&str| !line.is_empty()) {
                break;
            }
            index += length;
            continue;
        }
        let quote_or_attribution =
            line.starts_with('>') || (line.starts_with("On ") && line.ends_with("wrote:"));
        if quote_or_attribution {
            index += 1;
        } else if line.starts_with("On ")
            && lines
                .get(index + 1)
                .is_some_and(|next| next.ends_with("wrote:"))
            && lines[index + 2..]
                .iter()
                .find(|line| !line.is_empty())
                .is_none_or(|line| line.starts_with('>'))
        {
            // Gmail wraps a long "On … wrote:" line in two. Only taken for one
            // when a quote, or nothing, comes after it.
            index += 2;
        } else {
            kept.push(line);
            index += 1;
        }
    }

    let text = collapse_whitespace(&kept.join(" "));
    if text.chars().count() <= SNIPPET_CHARS {
        return text;
    }
    let cut: String = text.chars().take(SNIPPET_CHARS + 1).collect();
    let at_word = cut
        .char_indices()
        .rev()
        .take(SNIPPET_WORD_SLACK + 1)
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(position, _)| cut[..position].to_owned());
    at_word.unwrap_or_else(|| cut.chars().take(SNIPPET_CHARS).collect())
}

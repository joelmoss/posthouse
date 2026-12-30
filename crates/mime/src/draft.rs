//! Drafts as raw messages: what a person has typed, built into a message, and read back.
//!
//! A built message is one that no mail server on its way needs to change, since a change would
//! break its signature: every line is ASCII, ends in CRLF, and is well within the 78 characters
//! that mail asks for, but for an address or a quoted name that is longer. The same draft always
//! gives the same bytes, so its content hash says whether it has been saved.
//!
//! The files attached to it can be large, so nothing here needs them in memory. [`frame_draft`]
//! builds all but what they hold, and says where each goes, as [`encode_lines`] gives it.

use mail_parser::{DateTime, Encoding, MessageParser, MessagePart, MessageRef, PartKind};
use posthouse_protocol::Person;
use std::fmt::Write;
use std::ops::Range;

use super::reply::{Picture, Quote, is_id, read_quote, with_quote_as_html, with_quote_as_text};

/// How long a line of a header is before it goes on to the next.
const HEADER_LINE: usize = 76;
/// The longest line of an encoded body, without its line ending.
const BODY_LINE: usize = 76;
/// The most bytes an encoded word holds, so that one fits on the line of a header with its name.
const ENCODED_WORD_BYTES: usize = 42;
/// A longer word of a header is encoded, since one can't go on to the next line.
const LONGEST_WORD: usize = 60;
/// The longest that each half of a type can be, by RFC 6838. Those of Word, Excel and PowerPoint
/// are longer than most words.
const LONGEST_TYPE: usize = 127;
/// The longest address mail can go to.
const LONGEST_ADDRESS: usize = 254;
/// What people read as the `@` of an address: that, and the wide and the small one that some
/// keyboards give.
pub const AT_SIGNS: [char; 3] = ['@', '\u{ff20}', '\u{fe6b}'];

/// A message as it is being written: plain text, with the original under it if it is a reply or a
/// forward.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Draft {
    /// Who it is from, as `ann@example.org` or `Ann <ann@example.org>`; empty if nobody yet.
    pub from: String,
    /// Who it is to, as typed: people between commas, semicolons or line breaks. One that isn't
    /// finished, such as `ann`, is kept as it is.
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    /// Its lines end in `\n`.
    pub text: String,
    /// Its `Date`, in seconds since 1970.
    pub date: i64,
    /// Its `Message-ID`, without angle brackets.
    pub message_id: String,
    /// The `Message-ID` of what it answers, without angle brackets; empty if nothing.
    pub in_reply_to: String,
    /// Its `References`, oldest first, each without angle brackets.
    pub references: Vec<String>,
    pub quote: Option<Quote>,
}

/// A file attached to a draft, but for what it holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DraftFile {
    pub name: String,
    /// Its MIME type, with any parameters, such as `text/csv; charset=windows-1252`. One that a
    /// header can't hold, or that says the file is itself a message or holds parts, goes as
    /// `application/octet-stream`.
    pub content_type: String,
    /// In bytes, before it is encoded.
    pub size: u64,
}

/// A raw message without what its files hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub bytes: Vec<u8>,
    /// Where in `bytes` each picture of the quote and then each file goes, encoded, in order.
    pub gaps: Vec<usize>,
}

impl Frame {
    /// The raw message, given what each file holds.
    pub fn fill(&self, files: &[&[u8]]) -> Vec<u8> {
        let mut raw = Vec::new();
        let mut from = 0;
        for (&gap, file) in self.gaps.iter().zip(files) {
            raw.extend_from_slice(&self.bytes[from..gap]);
            encode_lines(file, &mut raw);
            from = gap;
        }
        raw.extend_from_slice(&self.bytes[from..]);
        raw
    }
}

/// A file, or a picture of the quote, found in a draft's raw message, and where it lies there,
/// encoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundFile {
    pub file: DraftFile,
    pub encoded: Range<usize>,
}

impl FoundFile {
    /// What it holds, given the raw message it was found in.
    pub fn decode(&self, raw: &[u8]) -> Vec<u8> {
        Encoding::Base64
            .decode(&raw[self.encoded.clone()])
            .into_owned()
    }
}

/// How many bytes of a file each whole line holds, encoded.
pub const LINE_BYTES: usize = BODY_LINE / 4 * 3;
/// How long each whole line is, encoded, with its line ending.
pub const LINE_LEN: usize = BODY_LINE + 2;

/// How long a file of this size is once encoded.
pub fn encoded_len(size: u64) -> u64 {
    size.div_ceil(3) * 4 + size.div_ceil(LINE_BYTES as u64) * 2
}

/// The size of the largest file that is no longer than `room` once encoded.
pub fn largest_file(room: u64) -> u64 {
    let line = LINE_LEN as u64;
    room / line * LINE_BYTES as u64 + (room % line).saturating_sub(2) / 4 * 3
}

/// Encodes a file, or a part of one that begins and ends with a whole line of it.
pub fn encode_lines(bytes: &[u8], out: &mut Vec<u8>) {
    out.reserve(encoded_len(bytes.len() as u64) as usize);
    for line in bytes.chunks(LINE_BYTES) {
        base64_onto(line, out);
        out.extend_from_slice(b"\r\n");
    }
}

/// Someone typed into a list of recipients.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Recipient {
    Person {
        name: Option<String>,
        address: String,
    },
    /// Not an address yet, or not one a message can hold.
    Unfinished(String),
}

/// Every header [`build_draft`] writes. A message with any other holds something a [`Draft`] can't.
const HEADERS: [&str; 12] = [
    "Date",
    "From",
    "To",
    "Cc",
    "Bcc",
    "Subject",
    "Message-ID",
    "In-Reply-To",
    "References",
    "MIME-Version",
    "Content-Type",
    "Content-Transfer-Encoding",
];

/// Every header of a part of a message that [`frame_draft`] writes.
const PART_HEADERS: [&str; 3] = [
    "Content-Type",
    "Content-Transfer-Encoding",
    "Content-Disposition",
];

/// Every header of a picture that a quote shows.
const PICTURE_HEADERS: [&str; 4] = [
    "Content-Type",
    "Content-Transfer-Encoding",
    "Content-ID",
    "Content-Disposition",
];

/// Builds the raw message of a draft with no files and no pictures, with its `Bcc`, which whoever
/// sends it takes out first.
pub fn build_draft(draft: &Draft) -> Vec<u8> {
    frame_draft(draft, &[]).bytes
}

/// Builds the raw message, with its `Bcc`, but for what its files and the quote's pictures hold.
/// With neither files nor a quote, that is all of it, and the text is its only part.
///
/// A quote is there as text and as HTML, in a `multipart/alternative`. Its pictures are beside that
/// in a `multipart/related`, and the files round it all in a `multipart/mixed`.
pub fn frame_draft(draft: &Draft, files: &[DraftFile]) -> Frame {
    let mut head = String::new();
    header(
        &mut head,
        "Date",
        &[DateTime::from_timestamp(draft.date).to_rfc822()],
    );
    for (name, list) in [
        ("From", &draft.from),
        ("To", &draft.to),
        ("Cc", &draft.cc),
        ("Bcc", &draft.bcc),
    ] {
        header(&mut head, name, &people_words(&recipients(list)));
    }
    header(&mut head, "Subject", &text_words(&one_line(&draft.subject)));
    let id: String = draft
        .message_id
        .chars()
        .filter(|c| c.is_ascii_graphic() && !matches!(c, '<' | '>'))
        .collect();
    if !id.is_empty() {
        header(&mut head, "Message-ID", &[format!("<{id}>")]);
    }
    if is_id(&draft.in_reply_to) {
        let word = format!("<{}>", draft.in_reply_to);
        header(&mut head, "In-Reply-To", &[word]);
    }
    let references = draft.references.iter().filter(|id| is_id(id));
    let references: Vec<String> = references.map(|id| format!("<{id}>")).collect();
    header(&mut head, "References", &references);
    head.push_str("MIME-Version: 1.0\r\n");
    let typed = settled(&draft.text);
    let bodies = match &draft.quote {
        None => vec![("text/plain", encode_text(&typed))],
        Some(quote) => {
            let typed = typed.strip_suffix('\n').unwrap_or(&typed);
            let both = [
                ("text/plain", with_quote_as_text(typed, quote)),
                ("text/html", with_quote_as_html(typed, quote)),
            ];
            both.map(|(kind, body)| (kind, encode_text(&settled(&body))))
                .into()
        }
    };
    let boundary = |start| boundary(start, &id, &bodies);
    let mixed = (!files.is_empty()).then(|| boundary("=_"));
    if let Some(mixed) = &mixed {
        begin_parts(&mut head, "multipart/mixed", mixed);
    }
    let pictures = draft.quote.as_ref().map_or(&[][..], |q| &q.pictures);
    let related = (!pictures.is_empty()).then(|| boundary("=r_"));
    if let Some(related) = &related {
        begin_parts(&mut head, "multipart/related", related);
    }
    let alternative = draft.quote.is_some().then(|| boundary("=t_"));
    if let Some(alternative) = &alternative {
        begin_parts(&mut head, "multipart/alternative", alternative);
    }
    for (at, (kind, (encoding, body))) in bodies.iter().enumerate() {
        if let Some(alternative) = alternative.as_ref().filter(|_| at > 0) {
            next_part(&mut head, alternative);
        }
        let _ = write!(head, "Content-Type: {kind}; charset=utf-8\r\n");
        let _ = write!(head, "Content-Transfer-Encoding: {encoding}\r\n\r\n");
        head.push_str(body);
    }
    if let Some(alternative) = &alternative {
        end_parts(&mut head, alternative);
    }
    let mut gaps = Vec::with_capacity(pictures.len() + files.len());
    if let Some(related) = &related {
        for picture in pictures {
            next_part(&mut head, related);
            encoded_part(&mut head, &picture.content_type);
            let content_id = format!("<{}>", picture.content_id);
            header(&mut head, "Content-ID", &[content_id]);
            head.push_str("Content-Disposition: inline\r\n\r\n");
            gaps.push(head.len());
        }
        end_parts(&mut head, related);
    }
    if let Some(mixed) = &mixed {
        for file in files {
            next_part(&mut head, mixed);
            encoded_part(&mut head, &file.content_type);
            header(&mut head, "Content-Disposition", &disposition(&file.name));
            head.push_str("\r\n");
            gaps.push(head.len());
        }
        end_parts(&mut head, mixed);
    }
    Frame {
        bytes: head.into_bytes(),
        gaps,
    }
}

/// The longest that the [`Frame`] of a draft with no files can be, however its text and its quote
/// are encoded. One letter that is typed can change how all of the quote goes.
pub fn longest_frame(draft: &Draft) -> u64 {
    let typed = settled(&draft.text);
    let mut bare = draft.clone();
    bare.text.clear();
    let bodies = match &mut bare.quote {
        None => longest_encoded(&typed),
        Some(quote) => {
            let typed = typed.strip_suffix('\n').unwrap_or(&typed);
            let text = longest_encoded(&settled(&with_quote_as_text(typed, quote)));
            let html = longest_encoded(&settled(&with_quote_as_html(typed, quote)));
            for said in [&mut quote.attribution, &mut quote.text, &mut quote.html] {
                said.clear();
            }
            text + html
        }
    };
    // What goes round them, and a little more.
    frame_draft(&bare, &[]).bytes.len() as u64 + bodies
}

/// The longest that [`encode_text`] makes of it: base64, or it takes what is shorter.
fn longest_encoded(text: &str) -> u64 {
    let breaks = text.bytes().filter(|&byte| byte == b'\n').count();
    let encoded = (text.len() + breaks).div_ceil(3) as u64 * 4;
    encoded + encoded.div_ceil(BODY_LINE as u64) * 2
}

/// Begins a part that holds others, and the first of those.
fn begin_parts(out: &mut String, kind: &str, boundary: &str) {
    let words = [format!("{kind};"), format!("boundary=\"{boundary}\"")];
    header(out, "Content-Type", &words);
    next_part(out, boundary);
}

fn next_part(out: &mut String, boundary: &str) {
    let _ = write!(out, "\r\n--{boundary}\r\n");
}

fn end_parts(out: &mut String, boundary: &str) {
    let _ = write!(out, "\r\n--{boundary}--\r\n");
}

/// The type of a part in base64, and that it is.
fn encoded_part(out: &mut String, content_type: &str) {
    let kind = type_words(content_type);
    let kind = kind.unwrap_or_else(|| vec!["application/octet-stream".into()]);
    header(out, "Content-Type", &kind);
    out.push_str("Content-Transfer-Encoding: base64\r\n");
}

/// What parts one part from the next, which no line of a text begins with. Files are in base64,
/// which has none of its characters. Each message has its own, so that one can hold another. None
/// of the `start`s begins another, or a part within would end the one round it.
fn boundary(start: &str, message_id: &str, bodies: &[(&str, (&str, String))]) -> String {
    let id = message_id.chars().filter(char::is_ascii_alphanumeric);
    let mut boundary = start.to_owned();
    boundary.extend(id.take(32));
    while bodies.iter().any(|(_, (_, body))| body.contains(&boundary)) {
        boundary.push('_');
    }
    boundary
}

/// The words of a file's `Content-Type`: its type, then each parameter. `None` if a header can't
/// hold it, or it is a message or anything of parts, which can't be in base64.
fn type_words(content_type: &str) -> Option<Vec<String>> {
    let (kind, mut rest) = content_type.split_once(';').unwrap_or((content_type, ""));
    let kind = kind.trim_end().to_ascii_lowercase();
    let is_kind = kind.split_once('/').is_some_and(|(kind, subtype)| {
        let mut halves = [kind, subtype].into_iter();
        halves.all(|half| is_token(half) && half.len() <= LONGEST_TYPE)
            && !matches!(kind, "message" | "multipart")
    });
    if !is_kind {
        return None;
    }
    let mut words = vec![kind];
    while !rest.trim().is_empty() {
        let mut is_quoted = false;
        let end = rest.find(|c| {
            is_quoted ^= c == '"';
            c == ';' && !is_quoted
        });
        let (parameter, after) = rest.split_at(end.unwrap_or(rest.len()));
        rest = after.strip_prefix(';').unwrap_or_default();
        let parameter = parameter.trim();
        let (name, value) = parameter.split_once('=')?;
        let quoted = value.strip_prefix('"').and_then(|v| v.strip_suffix('"'));
        let is_value = quoted.map_or(is_token(value), is_quotable);
        if !is_token(name) || !is_value || parameter.len() > LONGEST_WORD {
            return None;
        }
        words.last_mut()?.push(';');
        words.push(parameter.to_owned());
    }
    Some(words)
}

/// Whether a type, or the name or value of a parameter, can be this with no quotes.
fn is_token(text: &str) -> bool {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b);
    !text.is_empty() && text.bytes().all(allowed)
}

/// Whether a parameter can be this between quotes, with nothing escaped.
fn is_quotable(text: &str) -> bool {
    let allowed = |b: u8| b == b' ' || b.is_ascii_graphic() && !matches!(b, b'"' | b'\\');
    text.bytes().all(allowed)
}

/// The words of a `Content-Disposition` for a file of this name: quoted if it is plain, and
/// otherwise as RFC 2231 has it, in as many parts as it takes.
fn disposition(name: &str) -> Vec<String> {
    const PART: usize = 56;
    let name = settled_name(name);
    let is_plain = name.bytes().all(|b| b == b' ' || b.is_ascii_graphic());
    if is_plain && !name.contains("=?") && quoted(&name).len() <= LONGEST_WORD {
        return vec!["attachment;".into(), format!("filename={}", quoted(&name))];
    }
    let mut parts = vec![String::new()];
    for c in name.chars() {
        let mut encoded = String::new();
        for byte in c.encode_utf8(&mut [0; 4]).bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                encoded.push(byte.into());
            } else {
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
        // A character's bytes stay together, so that each part can be read by itself.
        match parts.last_mut() {
            Some(part) if part.len() + encoded.len() <= PART => part.push_str(&encoded),
            _ => parts.push(encoded),
        }
    }
    let mut words = vec!["attachment;".into()];
    if let [only] = &parts[..] {
        words.push(format!("filename*=utf-8''{only}"));
        return words;
    }
    let last = parts.len() - 1;
    for (at, part) in parts.iter().enumerate() {
        let charset = if at == 0 { "utf-8''" } else { "" };
        let end = if at < last { ";" } else { "" };
        words.push(format!("filename*{at}*={charset}{part}{end}"));
    }
    words
}

/// The name a file goes by, on one line and with nothing that says it is in a folder. It is what
/// comes back when the draft is read.
pub fn settled_name(name: &str) -> String {
    let name = one_line(name).replace(['/', '\\'], "_");
    match name.trim() {
        "" | "." | ".." => "Attachment".into(),
        name => name.to_owned(),
    }
}

/// Reads a draft with no files back, as [`read_draft_and_files`] does.
pub fn read_draft(raw: &[u8]) -> Option<Draft> {
    let (draft, files) = read_draft_and_files(raw)?;
    files.is_empty().then_some(draft)
}

/// Reads a draft's raw message back, or its [`Frame`]. `None` if it holds anything that neither a
/// [`Draft`] nor a [`DraftFile`] does, such as other HTML: it would be lost if the draft were saved
/// again.
///
/// What it finds is in the order of [`Frame::gaps`]: first each picture of the quote, which has no
/// name, then each file.
pub fn read_draft_and_files(raw: &[u8]) -> Option<(Draft, Vec<FoundFile>)> {
    let message = MessageParser::new().parse(raw)?;
    let root = message.root();
    if !has_only(root.root_part(), &HEADERS) {
        return None;
    }
    let (body, files) = match parts_of(root.root_part(), "multipart/mixed") {
        Some((body, files)) => {
            let files: Option<Vec<FoundFile>> = files.into_iter().map(read_file).collect();
            (body, files.filter(|files| !files.is_empty())?)
        }
        None => (root.root_part(), Vec::new()),
    };
    let (body, pictures) = match parts_of(body, "multipart/related") {
        Some((body, pictures)) => (body, pictures),
        None => (body, Vec::new()),
    };
    let (text, quote) = match parts_of(body, "multipart/alternative") {
        Some((text, others)) => {
            let [html] = others[..] else { return None };
            has_only(html, &PART_HEADERS[..2]).then_some(())?;
            let text = body_text(&text, "text/plain")?;
            let (typed, quote) = read_quote(&text, &body_text(&html, "text/html")?)?;
            (typed, Some(quote))
        }
        None => (body_text(&body, "text/plain")?, None),
    };
    let pictures: Option<Vec<_>> = pictures.into_iter().map(read_picture).collect();
    let (pictures, mut found): (Vec<_>, Vec<_>) = pictures?.into_iter().unzip();
    let quote = match quote {
        Some(quote) => Some(Quote { pictures, ..quote }),
        None if pictures.is_empty() => None,
        None => return None,
    };
    found.extend(files);
    let draft = Draft {
        text,
        quote,
        ..read_headers(raw, &root)?
    };
    Some((draft, found))
}

/// The first part within a part of this kind, and the others. `None` if it is of another, or that
/// first one has a header that a body doesn't.
fn parts_of<'m>(
    part: MessagePart<'m>,
    kind: &str,
) -> Option<(MessagePart<'m>, Vec<MessagePart<'m>>)> {
    if !part.is_multipart() || super::content_type(&part) != kind {
        return None;
    }
    let mut parts = part.children();
    let first = parts
        .next()
        .filter(|part| has_only(*part, &PART_HEADERS[..2]))?;
    Some((first, parts.collect()))
}

/// What a part that is a text of this kind says.
fn body_text(part: &MessagePart<'_>, kind: &str) -> Option<String> {
    let is_text =
        matches!(part.kind(), PartKind::Text | PartKind::Html) && super::content_type(part) == kind;
    let text = part.text().filter(|_| is_text)?.replace("\r\n", "\n");
    // The line ending that every body has at its end.
    Some(text.strip_suffix('\n').unwrap_or(&text).to_owned())
}

/// Whether the part has none but these headers.
fn has_only(part: MessagePart<'_>, known: &[&str]) -> bool {
    let is_known = |name: &str| known.iter().any(|h| h.eq_ignore_ascii_case(name));
    part.headers().iter().all(|h| is_known(h.raw_name()))
}

fn read_picture(part: MessagePart<'_>) -> Option<(Picture, FoundFile)> {
    let is_picture = has_only(part, &PICTURE_HEADERS)
        && matches!(part.encoding(), Encoding::Base64)
        && part
            .content_disposition()
            .is_some_and(|how| how.ctype().eq_ignore_ascii_case("inline"))
        && super::filename(&part).is_none();
    let content_type = is_picture.then(|| full_type(&part))??;
    let picture = Picture {
        content_id: part.content_id().filter(|id| is_id(id))?.to_owned(),
        content_type: content_type.clone(),
    };
    let file = DraftFile {
        name: String::new(),
        content_type,
        size: part.decoded().len() as u64,
    };
    let encoded = part.offset_body() as usize..part.offset_end() as usize;
    Some((picture, FoundFile { file, encoded }))
}

fn read_file(part: MessagePart<'_>) -> Option<FoundFile> {
    let is_file = has_only(part, &PART_HEADERS)
        && matches!(part.encoding(), Encoding::Base64)
        && part
            .content_disposition()
            .is_some_and(|how| how.ctype().eq_ignore_ascii_case("attachment"));
    let content_type = is_file.then(|| full_type(&part))??;
    Some(FoundFile {
        file: DraftFile {
            name: super::filename(&part).unwrap_or_default(),
            content_type,
            size: part.decoded().len() as u64,
        },
        encoded: part.offset_body() as usize..part.offset_end() as usize,
    })
}

/// The part's type with its parameters, as [`DraftFile`] has it, or `None` if it would be another
/// once saved. Its `name` is left out, since that is what the file is called.
pub(super) fn full_type(part: &MessagePart<'_>) -> Option<String> {
    let mut full = super::content_type(part);
    let parameters = part.content_type().into_iter().flat_map(|c| c.attributes());
    for (name, value) in parameters.filter(|(name, _)| *name != "name") {
        // A value can have a quote in it, which would end it.
        if !is_quotable(value) {
            return None;
        }
        let quote = if is_token(value) { "" } else { "\"" };
        let _ = write!(full, "; {name}={quote}{value}{quote}");
    }
    type_words(&full).map(|words| words.join(" "))
}

/// What was typed into the draft but for its text, and what it answers. `None` if that isn't as
/// [`frame_draft`] writes it.
fn read_headers(raw: &[u8], root: &MessageRef<'_>) -> Option<Draft> {
    let list = |people: Vec<Recipient>| shown_list(&people);
    let mut answered = message_ids(raw, root, "In-Reply-To")?;
    let in_reply_to = answered.pop().unwrap_or_default();
    answered.is_empty().then_some(())?;
    Some(Draft {
        from: list(root.all_from().flat_map(read_people).collect()),
        to: list(root.all_to().flat_map(read_people).collect()),
        cc: list(root.all_cc().flat_map(read_people).collect()),
        bcc: list(root.all_bcc().flat_map(read_people).collect()),
        subject: root.subject().unwrap_or_default().to_owned(),
        date: root.date().map_or(0, |date| date.to_timestamp()),
        message_id: root.message_id().unwrap_or_default().to_owned(),
        in_reply_to,
        references: message_ids(raw, root, "References")?,
        ..Draft::default()
    })
}

/// The Message-IDs in the headers of this name, without angle brackets. `None` if they hold
/// anything else.
fn message_ids(raw: &[u8], root: &MessageRef<'_>, name: &str) -> Option<Vec<String>> {
    let headers = root.headers();
    let named = headers
        .iter()
        .filter(|h| h.raw_name().eq_ignore_ascii_case(name));
    let mut ids = Vec::new();
    for header in named {
        let value = &raw[header.offset_start() as usize..header.offset_end() as usize];
        for word in std::str::from_utf8(value).ok()?.split_ascii_whitespace() {
            let id = word.strip_prefix('<')?.strip_suffix('>')?;
            ids.push(is_id(id).then(|| id.to_owned())?);
        }
    }
    Some(ids)
}

/// People as they would be typed into a list, which reads as the same ones. One whose address a
/// header can't hold is quoted whole, so that it is no one else's, and stays to be put right.
pub fn list_people(people: &[Person]) -> String {
    let people = people.iter().map(|Person { name, address }| {
        let name = name.as_deref().map(one_line);
        let name = name.as_deref().map(str::trim).unwrap_or_default();
        let address = one_line(address).trim().to_owned();
        if is_address(&address) {
            Recipient::Person {
                name: (!name.is_empty() && name != address).then(|| name.to_owned()),
                address,
            }
        } else {
            Recipient::Unfinished(format!("{name} <{address}>").trim().to_owned())
        }
    });
    shown_list(&people.collect::<Vec<_>>())
}

/// The address of each person in a list as typed, or the text of one that mail can't be sent to: it
/// isn't finished, or its domain has no dot, which nothing outside one network has.
pub fn named_in(list: &str) -> Vec<Result<String, String>> {
    let named = recipients(list).into_iter();
    named
        .map(|recipient| match recipient {
            Recipient::Person { address, .. }
                if address
                    .split_once('@')
                    .is_some_and(|(_, d)| d.contains('.')) =>
            {
                Ok(address)
            }
            other => Err(shown(&other)),
        })
        .collect()
}

fn read_people(list: mail_parser::AddressList<'_>) -> Vec<Recipient> {
    list.mailboxes()
        .filter_map(|mailbox| {
            let name = mailbox
                .name()
                .map(str::trim)
                .filter(|name| !name.is_empty());
            match super::address(&mailbox) {
                Some(address) => Some(Recipient::Person {
                    name: name.map(str::to_owned),
                    address: address.to_owned(),
                }),
                None => name.map(|name| Recipient::Unfinished(name.to_owned())),
            }
        })
        .collect()
}

/// The list as a person would type it, which reads as the same people.
fn shown_list(people: &[Recipient]) -> String {
    let join = |shown: &dyn Fn(&Recipient) -> String| {
        let people: Vec<String> = people.iter().map(shown).collect();
        people.join(", ")
    };
    let list = join(&shown);
    if recipients(&list) == people {
        return list;
    }
    // Something unfinished would run into what is after it, or be read as someone.
    join(&|recipient| match recipient {
        Recipient::Unfinished(text) => quoted(text),
        person => shown(person),
    })
}

/// A recipient as a person would type it.
fn shown(recipient: &Recipient) -> String {
    match recipient {
        Recipient::Unfinished(text) => text.clone(),
        Recipient::Person {
            name: None,
            address,
        } => address.clone(),
        Recipient::Person {
            name: Some(name),
            address,
        } if name.contains([',', ';', '<', '>', '"', '\\']) || holds_another(name, address) => {
            format!("{} <{address}>", quoted(name))
        }
        Recipient::Person {
            name: Some(name),
            address,
        } => format!("{name} <{address}>"),
    }
}

/// The people in a list, in order.
fn recipients(list: &str) -> Vec<Recipient> {
    let mut found = Vec::new();
    let mut rest = list;
    while !rest.is_empty() {
        let (one, after) = rest.split_at(recipient_len(rest));
        found.extend(recipient(one));
        let mut after = after.chars();
        after.next();
        rest = after.as_str();
    }
    found
}

/// How long the first recipient of the list is, up to what parts it from the next: a comma, a
/// semicolon or a line break. Only a quoted part at its start holds any of those.
fn recipient_len(list: &str) -> usize {
    let start = list.len() - list.trim_start_matches(is_blank).len();
    let quoted = quoted_len(&list[start..]).unwrap_or(0);
    let rest = &list[start + quoted..];
    start + quoted + rest.find(is_separator).unwrap_or(rest.len())
}

fn is_line_break(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn is_separator(c: char) -> bool {
    matches!(c, ',' | ';') || is_line_break(c)
}

/// A space of any kind, or a control character, which a header can't hold and so becomes one.
fn is_blank(c: char) -> bool {
    (c.is_whitespace() || c.is_control()) && !is_line_break(c)
}

/// How long the quoted part at the start of this is, with its quotes. It is one only if it closes
/// on the same line, where a quoted part can: before an address, a separator or the end. Any other
/// quote is a character like the rest, or it would take the people after it along.
fn quoted_len(text: &str) -> Option<usize> {
    let mut chars = text.char_indices();
    chars.next().filter(|(_, c)| *c == '"')?;
    let mut escaped = false;
    let end = chars.find(|(_, c)| {
        let ends = is_line_break(*c) || *c == '"' && !escaped;
        escaped = *c == '\\' && !escaped;
        ends
    });
    let len = end.filter(|(_, c)| *c == '"')?.0 + 1;
    let after = text[len..].trim_start_matches(is_blank).chars().next();
    after
        .is_none_or(|c| matches!(c, '<' | '@') || is_separator(c))
        .then_some(len)
}

/// What a quoted part says, if that is all this is.
fn unquoted(text: &str) -> Option<String> {
    (quoted_len(text) == Some(text.len())).then(|| unescaped(&text[1..text.len() - 1]))
}

fn recipient(text: &str) -> Option<Recipient> {
    let text = one_line(text);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    // Quotes round all of it say only where it ends.
    let whole = unquoted(text);
    let text = whole.as_deref().map_or(text, str::trim);
    if text.is_empty() {
        return None;
    }
    if is_address(text) {
        return Some(Recipient::Person {
            name: None,
            address: text.to_owned(),
        });
    }
    if whole.is_none()
        && let Some((name, address)) = text.strip_suffix('>').and_then(|t| t.rsplit_once('<'))
        && is_address(address.trim())
    {
        let name = name.trim();
        let quoted_name = unquoted(name);
        if quoted_name.is_none() && holds_another(name, address.trim()) {
            return Some(Recipient::Unfinished(text.to_owned()));
        }
        let name = quoted_name.as_deref().map_or(name, str::trim);
        return Some(Recipient::Person {
            name: (!name.is_empty()).then(|| name.to_owned()),
            address: address.trim().to_owned(),
        });
    }
    Some(Recipient::Unfinished(text.to_owned()))
}

/// Whether what stands before an address holds another, as when the comma after someone is
/// forgotten. Unquoted, that isn't a name, or whoever it is would be dropped. Any word with an `@`
/// inside it counts, since someone may be meant by an address that a header can't hold as it is. So
/// do its look-alikes, [`AT_SIGNS`].
fn holds_another(name: &str, address: &str) -> bool {
    let name = name.replace(AT_SIGNS, "@");
    name.split(|c: char| c.is_whitespace() || matches!(c, '<' | '>'))
        .filter(|word| word.trim_matches('@').contains('@'))
        .any(|word| {
            // The same address again is nobody else, as in `'ann@example.org' <ann@example.org>`.
            let within = |open: char, close: char| word.strip_prefix(open)?.strip_suffix(close);
            let within = within('\'', '\'').or_else(|| within('(', ')'));
            !within.unwrap_or(word).eq_ignore_ascii_case(address)
        })
}

fn unescaped(quoted: &str) -> String {
    let mut out = String::with_capacity(quoted.len());
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        out.push(if c == '\\' {
            chars.next().unwrap_or(c)
        } else {
            c
        });
    }
    out
}

fn quoted(name: &str) -> String {
    let name = name.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{name}\"")
}

/// Whether a header can hold this as an address with no quoting, in ASCII.
fn is_address(text: &str) -> bool {
    let dotted = |text: &str, allowed: &dyn Fn(u8) -> bool| {
        text.split('.')
            .all(|part| !part.is_empty() && part.bytes().all(allowed))
    };
    let atom = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&b);
    let host = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
    // Which a header would take for the start of an encoded word.
    !text.contains("=?")
        && text.len() <= LONGEST_ADDRESS
        && text
            .split_once('@')
            .is_some_and(|(local, domain)| dotted(local, &atom) && dotted(domain, &host))
}

/// Text for one line of a header, with every control character and line break a space, so that
/// nothing pasted can begin another header.
pub(crate) fn one_line(text: &str) -> String {
    text.replace("\r\n", " ").replace(
        |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'),
        " ",
    )
}

/// The words of a list of people, each of which stays on one line.
fn people_words(people: &[Recipient]) -> Vec<String> {
    let mut words = Vec::new();
    for (index, person) in people.iter().enumerate() {
        match person {
            Recipient::Person { name, address } => {
                match name {
                    Some(name) => {
                        words.extend(name_words(name));
                        words.push(format!("<{address}>"));
                    }
                    None => words.push(address.clone()),
                };
            }
            // Encoded even when it is plain, so that nobody takes it for an address.
            Recipient::Unfinished(text) => words.extend(encoded_words(text)),
        }
        if index + 1 < people.len()
            && let Some(last) = words.last_mut()
        {
            last.push(',');
        }
    }
    words
}

fn name_words(name: &str) -> Vec<String> {
    let atoms = |c: char| c.is_ascii_alphanumeric() || " !#$%&'*+-/=?^_`{|}~".contains(c);
    if !is_plain(name) || name.len() > LONGEST_WORD {
        encoded_words(name)
    } else if name.chars().all(atoms) {
        name.split(' ').map(str::to_owned).collect()
    } else {
        vec![quoted(name)]
    }
}

fn text_words(text: &str) -> Vec<String> {
    if text.is_empty() {
        Vec::new()
    } else if is_plain(text) {
        text.split(' ').map(str::to_owned).collect()
    } else {
        encoded_words(text)
    }
}

/// Whether a header can hold the text as it is, and give it back the same however it is folded.
fn is_plain(text: &str) -> bool {
    text.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
        && !text.contains("=?")
        && text
            .split(' ')
            .all(|word| !word.is_empty() && word.len() <= LONGEST_WORD)
}

fn encoded_words(text: &str) -> Vec<String> {
    let (mut words, mut start) = (Vec::new(), 0);
    let mut push = |part: &str| words.push(format!("=?utf-8?B?{}?=", base64(part.as_bytes())));
    for (at, c) in text.char_indices() {
        if at + c.len_utf8() - start > ENCODED_WORD_BYTES {
            push(&text[start..at]);
            start = at;
        }
    }
    push(&text[start..]);
    words
}

/// Writes a header, going on to a new line between words. One with none is left out.
fn header(out: &mut String, name: &str, words: &[String]) {
    if words.is_empty() {
        return;
    }
    out.push_str(name);
    out.push(':');
    let mut line = name.len() + 1;
    for (index, word) in words.iter().enumerate() {
        // The first word stays with the name: some servers refuse a header that starts empty.
        if index > 0 && line + 1 + word.len() > HEADER_LINE {
            out.push_str("\r\n");
            line = 0;
        }
        out.push(' ');
        out.push_str(word);
        line += 1 + word.len();
    }
    out.push_str("\r\n");
}

/// The text with every line ending `\n`, one at its end, and no NUL, which mail can't hold.
pub(crate) fn settled(text: &str) -> String {
    let mut text = text
        .replace("\r\n", "\n")
        .replace(['\r', '\u{2028}', '\u{2029}'], "\n")
        .replace('\0', "");
    text.push('\n');
    text
}

/// The body's transfer encoding, and the body in it. Text that mail can hold as it is stays
/// readable; any other is in whichever encoding makes it shorter.
fn encode_text(text: &str) -> (&'static str, String) {
    let safe = text.lines().all(|line| {
        line.len() <= BODY_LINE
            && line
                .bytes()
                .all(|b| b == b' ' || b == b'\t' || b.is_ascii_graphic())
            && !line.ends_with([' ', '\t'])
            && !starts_badly(line)
    });
    if safe {
        return ("7bit", text.replace('\n', "\r\n"));
    }
    let quoted = quoted_printable(text);
    let crlf = text.replace('\n', "\r\n");
    // With a line ending every 76 characters.
    if quoted.len() <= crlf.len().div_ceil(3) * 4 * 78 / 76 {
        return ("quoted-printable", quoted);
    }
    let encoded = base64(crlf.as_bytes());
    let mut body = String::with_capacity(encoded.len() + encoded.len() / 38 + 2);
    let mut rest = encoded.as_str();
    while !rest.is_empty() {
        let (line, after) = rest.split_at(rest.len().min(BODY_LINE));
        body.push_str(line);
        body.push_str("\r\n");
        rest = after;
    }
    ("base64", body)
}

/// Whether some mail server may change a line for how it starts: one puts `>` before `From `, and
/// another takes a dot off.
fn starts_badly(line: &str) -> bool {
    line.starts_with('.') || line.starts_with("From ")
}

fn quoted_printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3 / 2);
    for line in text.lines() {
        let mut written = 0;
        for (at, c) in line.char_indices() {
            let rest = &line[at..];
            let last = rest.len() == c.len_utf8();
            let plain = |starting: bool| {
                (c.is_ascii_graphic() && c != '=' && !(starting && starts_badly(rest)))
                    || (matches!(c, ' ' | '\t') && !last)
            };
            let width = if plain(written == 0) {
                1
            } else {
                c.len_utf8() * 3
            };
            // Room for the `=` that says the line goes on. A character's bytes stay together.
            if written + width > BODY_LINE - 1 {
                out.push_str("=\r\n");
                written = 0;
            }
            if plain(written == 0) {
                out.push(c);
                written += 1;
            } else {
                for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                    let _ = write!(out, "={byte:02X}");
                    written += 3;
                }
            }
        }
        out.push_str("\r\n");
    }
    out
}

fn base64(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len().div_ceil(3) * 4);
    base64_onto(bytes, &mut out);
    String::from_utf8(out).unwrap_or_default()
}

fn base64_onto(bytes: &[u8], out: &mut Vec<u8>) {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let digit = |group: u32, at: u32| DIGITS[(group >> (18 - 6 * at) & 63) as usize];
    let (whole, rest) = bytes.as_chunks::<3>();
    for [first, second, third] in whole {
        let group = u32::from(*first) << 16 | u32::from(*second) << 8 | u32::from(*third);
        out.extend_from_slice(&[0, 1, 2, 3].map(|at| digit(group, at)));
    }
    if let [first, second @ ..] = rest {
        let second = second.first().copied();
        let group = u32::from(*first) << 16 | u32::from(second.unwrap_or(0)) << 8;
        let third = second.map_or(b'=', |_| digit(group, 2));
        out.extend_from_slice(&[digit(group, 0), digit(group, 1), third, b'=']);
    }
}

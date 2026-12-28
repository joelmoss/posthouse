//! Downloading raw messages and their attachments
//! (docs/specs/sync-protocol.md, section 7): `GET …/raw/{hash}`,
//! `GET …/raw/{hash}/body` and `GET …/raw/{hash}/parts/{part}`, all with
//! `Range` requests.
//!
//! Each answers only for a hash a Message in the Mailbox holds. Any other,
//! even one another Mailbox holds, is `not-found`, so the answer never says
//! what is stored elsewhere.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::StreamExt;
use posthouse_protocol::Attachment;
use std::ops::Range;
use std::sync::Arc;

use crate::auth::guard::SignedIn;
use crate::problem::Problem;
use crate::state::AppState;
use crate::storage::sealed::CHUNK;
use crate::storage::{self, Hash, Storage, Stored};

/// How much of a message a download decrypts at a time: 16 chunks, 1 MiB.
const BATCH: u64 = 16 * CHUNK;

/// `GET /v1/mailboxes/{mailbox_id}/raw/{hash}`: the raw message, as
/// `message/rfc822`, read and decrypted a batch at a time.
///
/// The first batch is read before anything is sent, so an object that
/// won't decrypt there answers `500`, not a `200` that stops part-way and
/// says it may be kept for good. A later batch that fails can only cut
/// the download off.
pub async fn message(
    State(state): State<AppState>,
    signed_in: SignedIn,
    Path((mailbox_id, hash)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    let Found { hash, stored, .. } = find(&state, &signed_in, &mailbox_id, &hash).await?;
    let tag = etag(&storage::hex(&hash));
    let len = stored.len();
    let Some((status, range)) = sending(&headers, len, &tag) else {
        return Ok(unsatisfiable(len));
    };
    let first_end = batch_end(range.start, range.end);
    let first = state
        .storage
        .read(&stored, range.start..first_end)
        .await
        .map_err(Problem::internal)?;
    let body = stream(
        state.storage.clone(),
        Arc::new(stored),
        first.into(),
        first_end..range.end,
    );
    let mut response = (status, body).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("message/rfc822"),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from(range.end - range.start),
    );
    downloaded(headers, &tag, status, &range, len);
    Ok(response)
}

/// `GET /v1/mailboxes/{mailbox_id}/raw/{hash}/parts/{part}`: one part of
/// the message, decoded, with its own `Content-Type`.
///
/// An attachment whose span ingest recorded is read from that span alone,
/// decrypting only the chunks it is in, so memory is bounded by the part.
/// Any other part, or one whose span can't be used, means parsing the
/// whole message, so that reads and decrypts all of it. A `Range` is a
/// slice of the decoded part, which is decoded whole either way.
pub async fn part(
    State(state): State<AppState>,
    signed_in: SignedIn,
    Path((mailbox_id, hash, number)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    let found = find(&state, &signed_in, &mailbox_id, &hash).await?;
    let Found {
        hash,
        stored,
        spans,
        ..
    } = found;
    let span = spans.get(&number).cloned();
    let span = span.and_then(|span| recorded(span, &mailbox_id, &number, stored.len()));
    let decoded = match span {
        Some(span) => {
            let encoded = state
                .storage
                .read(&stored, span.start..span.end)
                .await
                .map_err(Problem::internal)?;
            let decoded = tokio::task::spawn_blocking(move || {
                tagged(posthouse_mime::decode_span(&span, &encoded))
            })
            .await
            .map_err(Problem::internal)?;
            Some(decoded)
        }
        None => {
            let raw = state
                .storage
                .read(&stored, 0..stored.len())
                .await
                .map_err(Problem::internal)?;
            tokio::task::spawn_blocking(move || {
                posthouse_mime::decode_part(&raw, &number).map(tagged)
            })
            .await
            .map_err(Problem::internal)?
        }
    };
    let Some((decoded, part_tag)) = decoded else {
        return Err(Problem::not_found());
    };
    let content_type = match &decoded.charset {
        Some(charset) => format!("{}; charset={charset}", decoded.content_type),
        None => decoded.content_type.clone(),
    };
    let content_type = HeaderValue::from_str(&content_type)
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));
    let tag = etag(&format!("{}/{part_tag}", storage::hex(&hash)));
    Ok(slice(&headers, decoded.body.into(), &tag, content_type))
}

/// `GET /v1/mailboxes/{mailbox_id}/raw/{hash}/body`: the raw message, as
/// `message/rfc822`, without what its attachments hold. Their headers are
/// there, so it reads as the whole does but for empty attachments. A Device
/// opens a message with this when they are large.
///
/// Little more than what is sent is read and decrypted, a batch at a time,
/// however many attachments there are. If one has no span that can be used,
/// the whole message is parsed. What is sent is all in memory, as a part is.
pub async fn body(
    State(state): State<AppState>,
    signed_in: SignedIn,
    Path((mailbox_id, hash)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, Problem> {
    let found = find(&state, &signed_in, &mailbox_id, &hash).await?;
    let Found {
        hash,
        stored,
        spans,
        attachments,
    } = found;
    let len = stored.len();
    let read = |range| async { state.storage.read(&stored, range).await };
    // Each has to have one, or it would be left in and sent.
    let listed = serde_json::from_value::<Vec<Attachment>>(attachments).ok();
    let spans: Option<Vec<_>> = listed.and_then(|listed| {
        let spans = listed.iter().map(|attachment| {
            let span = spans.get(&attachment.part)?.clone();
            recorded(span, &mailbox_id, &attachment.part, len)
        });
        spans.collect()
    });
    let kept = spans.and_then(|spans| posthouse_mime::without_attachments(&spans, len));
    let left = match kept {
        Some(kept) => {
            let mut left = Vec::new();
            for (range, kept) in reads(kept) {
                let start = range.start;
                let batch = read(range).await.map_err(Problem::internal)?;
                for kept in kept {
                    let kept = (kept.start - start) as usize..(kept.end - start) as usize;
                    left.extend_from_slice(&batch[kept]);
                }
            }
            left
        }
        None => {
            let mut raw = read(0..len).await.map_err(Problem::internal)?;
            tokio::task::spawn_blocking(move || {
                let spans = posthouse_mime::parse(&raw).attachment_spans;
                // Moved up in place, so that there is only ever one copy.
                if let Some(kept) = posthouse_mime::without_attachments(&spans, len) {
                    let mut at = 0;
                    for kept in kept {
                        let kept = kept.start as usize..kept.end as usize;
                        let next = at + kept.len();
                        raw.copy_within(kept, at);
                        at = next;
                    }
                    raw.truncate(at);
                }
                raw
            })
            .await
            .map_err(Problem::internal)?
        }
    };
    let own = storage::hex(&storage::hash(&left)[..8]);
    let tag = etag(&format!("{}/body/{own}", storage::hex(&hash)));
    let content_type = HeaderValue::from_static("message/rfc822");
    Ok(slice(&headers, left.into(), &tag, content_type))
}

/// How to read these ranges of a message, which are in order: at most one
/// read for each [`BATCH`] of the message, with what to keep of it. So a
/// message of thousands of attachments takes few reads, and none is large.
fn reads(kept: Vec<Range<u64>>) -> Vec<(Range<u64>, Vec<Range<u64>>)> {
    let mut reads: Vec<(Range<u64>, Vec<Range<u64>>)> = Vec::new();
    for mut range in kept {
        while !range.is_empty() {
            let end = batch_end(range.start, range.end);
            let part = range.start..end;
            range.start = end;
            match reads.last_mut() {
                Some((read, kept)) if read.start / BATCH == part.start / BATCH => {
                    read.end = part.end;
                    kept.push(part);
                }
                _ => reads.push((part.clone(), vec![part])),
            }
        }
    }
    reads
}

/// The answer to a download of `body`, all of which is in memory: whichever
/// bytes of it `headers` ask for.
fn slice(headers: &HeaderMap, body: Bytes, tag: &str, content_type: HeaderValue) -> Response {
    let len = body.len() as u64;
    let Some((status, range)) = sending(headers, len, tag) else {
        return unsatisfiable(len);
    };
    let body = body.slice(range.start as usize..range.end as usize);
    let mut response = (status, body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, content_type);
    downloaded(headers, tag, status, &range, len);
    response
}

/// A part, and what its ETag adds to its message's hash: the part's own hash,
/// so a tag never names two different bodies.
fn tagged(decoded: posthouse_mime::DecodedPart) -> (posthouse_mime::DecodedPart, String) {
    let tag = storage::hex(&storage::hash(&decoded.body)[..8]);
    (decoded, tag)
}

/// The span ingest recorded for `part` of a message `len` bytes long, if it
/// can be read from. Otherwise the part is found by parsing the whole
/// message. A span recorded before spans held the part's type falls back
/// quietly; one that won't read or lies outside the message is logged.
fn recorded(
    json: serde_json::Value,
    mailbox_id: &str,
    part: &str,
    len: u64,
) -> Option<posthouse_mime::AttachmentSpan> {
    if json.is_object() && json.get("content_type").is_none() {
        tracing::debug!(mailbox_id, part, "an attachment span without its type");
        return None;
    }
    match serde_json::from_value::<posthouse_mime::AttachmentSpan>(json) {
        Ok(span) if span.start <= span.end && span.end <= len => {
            Some(posthouse_mime::AttachmentSpan {
                part: part.to_owned(),
                ..span
            })
        }
        Ok(span) => {
            tracing::warn!(
                mailbox_id,
                part,
                start = span.start,
                end = span.end,
                len,
                "an attachment span outside its message"
            );
            None
        }
        Err(error) => {
            tracing::warn!(mailbox_id, part, %error, "an attachment span that won't read");
            None
        }
    }
}

/// A stored message, and what ingest recorded of its attachments.
struct Found {
    hash: Hash,
    stored: Stored,
    /// Their spans, by part number.
    spans: serde_json::Value,
    /// Those the Message lists.
    attachments: serde_json::Value,
}

/// The stored message the path names, if a Message in the Mailbox holds it.
/// Everything else is `not-found`: a Mailbox the User can't open, a hash
/// that isn't one, and a hash held only by other Mailboxes.
async fn find(
    state: &AppState,
    signed_in: &SignedIn,
    mailbox_id: &str,
    hash: &str,
) -> Result<Found, Problem> {
    let hash = storage::parse_hash(hash).ok_or_else(Problem::not_found)?;
    let mut conn = state.db.acquire().await?;
    let mailbox = crate::sync::open(&mut conn, signed_in, mailbox_id).await?;
    let found = sqlx::query!(
        r#"SELECT m.workspace_id, msg.attachment_spans, msg.attachments
           FROM mailboxes m
           JOIN messages msg ON msg.mailbox_id = m.id AND msg.raw_hash = $2
           WHERE m.id = $1"#,
        mailbox.id,
        &hash[..]
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(Problem::not_found)?;
    let workspace_id = found.workspace_id;
    let key = state
        .storage
        .key(&mut conn, workspace_id)
        .await
        .map_err(Problem::internal)?
        .ok_or_else(|| {
            Problem::internal(format!(
                "Workspace {workspace_id} holds mail but has no key"
            ))
        })?;
    drop(conn);
    let stored = state
        .storage
        .find(&key, &hash)
        .await
        .map_err(Problem::internal)?
        .ok_or_else(|| {
            Problem::internal(format!(
                "Workspace {workspace_id} has a Message whose raw message isn't stored"
            ))
        })?;
    Ok(Found {
        hash,
        stored,
        spans: found.attachment_spans,
        attachments: found.attachments,
    })
}

/// The body of a download: `range` of the message, read and decrypted a
/// batch of chunks at a time, so memory stays small whatever its size.
fn stream(storage: Storage, stored: Arc<Stored>, first: Bytes, rest: Range<u64>) -> Body {
    let rest = futures_util::stream::try_unfold(rest.start, move |at| {
        let storage = storage.clone();
        let stored = stored.clone();
        let end = batch_end(at, rest.end);
        async move {
            if at >= rest.end {
                return Ok(None);
            }
            let bytes = storage.read(&stored, at..end).await?;
            Ok::<_, crate::jobs::Error>(Some((Bytes::from(bytes), end)))
        }
    });
    Body::from_stream(futures_util::stream::once(async { Ok(first) }).chain(rest))
}

/// Where the batch of a download that starts at `at` ends: at the end of
/// the 16th chunk it touches, or at `end`, whichever is first.
fn batch_end(at: u64, end: u64) -> u64 {
    end.min(at - at % CHUNK + BATCH)
}

fn etag(tag: &str) -> String {
    format!("\"{tag}\"")
}

/// What a request's `Range` asks for.
#[derive(Debug, PartialEq, Eq)]
enum Requested {
    /// The whole body: no `Range`, one this doesn't read, several ranges,
    /// or an `If-Range` that doesn't match.
    Whole,
    Part(Range<u64>),
    /// A range that starts past the end.
    Unsatisfiable,
}

/// What `headers` ask for of a body `len` bytes long, tagged `tag`. One
/// range of bytes is served (RFC 9110, section 14); several are served as
/// the whole body, as are ranges that can't be read.
fn requested(headers: &HeaderMap, len: u64, tag: &str) -> Requested {
    let Some(range) = headers.get(header::RANGE) else {
        return Requested::Whole;
    };
    if let Some(if_range) = headers.get(header::IF_RANGE)
        && if_range.as_bytes() != tag.as_bytes()
    {
        return Requested::Whole;
    }
    let Some((unit, set)) = range.to_str().ok().and_then(|range| range.split_once('=')) else {
        return Requested::Whole;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") || set.contains(',') {
        return Requested::Whole;
    }
    let Some((first, last)) = set.trim().split_once('-') else {
        return Requested::Whole;
    };
    let number = |text: &str| {
        let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
        digits.then(|| text.parse::<u64>().ok()).flatten()
    };
    match (first.trim(), last.trim()) {
        ("", suffix) => match number(suffix) {
            None => Requested::Whole,
            Some(0) => Requested::Unsatisfiable,
            Some(_) if len == 0 => Requested::Unsatisfiable,
            Some(suffix) => Requested::Part(len.saturating_sub(suffix)..len),
        },
        (first, last) => {
            let Some(start) = number(first) else {
                return Requested::Whole;
            };
            let end = match last {
                "" => len,
                last => match number(last) {
                    Some(last) if last >= start => last.saturating_add(1).min(len),
                    _ => return Requested::Whole,
                },
            };
            if start >= len {
                Requested::Unsatisfiable
            } else {
                Requested::Part(start..end)
            }
        }
    }
}

/// The status a download answers with and the bytes it sends, from what
/// `headers` ask for of a body `len` bytes long, tagged `tag`; or nothing,
/// for a range past the end.
fn sending(headers: &HeaderMap, len: u64, tag: &str) -> Option<(StatusCode, Range<u64>)> {
    match requested(headers, len, tag) {
        Requested::Whole => Some((StatusCode::OK, 0..len)),
        Requested::Part(range) => Some((StatusCode::PARTIAL_CONTENT, range)),
        Requested::Unsatisfiable => None,
    }
}

/// `416`, for a range past the end of a body `len` bytes long.
fn unsatisfiable(len: u64) -> Response {
    let mut response = Problem::range_not_satisfiable().into_response();
    response.headers_mut().insert(
        header::CONTENT_RANGE,
        HeaderValue::try_from(format!("bytes */{len}")).expect("a valid header"),
    );
    response
}

/// The headers every download has: its tag, that it may be kept for good
/// (the bytes behind a hash never change), that it takes ranges, and, for a
/// part, which. The content is someone else's mail, so a browser is told
/// never to sniff its type or run it.
fn downloaded(
    headers: &mut HeaderMap,
    tag: &str,
    status: StatusCode,
    range: &Range<u64>,
    len: u64,
) {
    headers.insert(
        header::ETAG,
        HeaderValue::try_from(tag).expect("a valid header"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    if status == StatusCode::PARTIAL_CONTENT {
        let value = format!("bytes {}-{}/{len}", range.start, range.end - 1);
        headers.insert(
            header::CONTENT_RANGE,
            HeaderValue::try_from(value).expect("a valid header"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asking(range: &str) -> Requested {
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, HeaderValue::from_str(range).unwrap());
        requested(&headers, 1000, "\"tag\"")
    }

    #[test]
    fn only_a_span_in_ingests_shape_within_the_message_is_read_from() {
        let span = |json: serde_json::Value| recorded(json, "mailbox", "2", 1000);
        let good = serde_json::json!({
            "start": 10, "end": 1000, "encoding": "base64",
            "content_type": "text/csv", "charset": "utf-8",
        });
        let read = span(good.clone()).unwrap();
        assert_eq!((read.part.as_str(), read.start, read.end), ("2", 10, 1000));
        assert_eq!(read.charset.as_deref(), Some("utf-8"));

        let without = |key: &str| {
            let mut json = good.clone();
            json.as_object_mut().unwrap().remove(key);
            json
        };
        let with = |key: &str, value: serde_json::Value| {
            let mut json = good.clone();
            json[key] = value;
            json
        };
        assert!(span(without("content_type")).is_none(), "an older shape");
        assert!(span(with("end", 1001.into())).is_none());
        assert!(span(with("start", 1000.into())).is_some());
        assert!(span(with("start", 1001.into())).is_none());
        assert!(span(with("encoding", "uuencode".into())).is_none());
    }

    #[test]
    fn reads_one_range_of_bytes() {
        assert_eq!(asking("bytes=0-99"), Requested::Part(0..100));
        assert_eq!(asking("bytes=900-"), Requested::Part(900..1000));
        assert_eq!(asking("bytes=-100"), Requested::Part(900..1000));
        assert_eq!(asking("bytes=-5000"), Requested::Part(0..1000));
        assert_eq!(asking("bytes=990-5000"), Requested::Part(990..1000));
        assert_eq!(asking("Bytes = 5-5"), Requested::Part(5..6));
    }

    #[test]
    fn a_range_past_the_end_is_unsatisfiable() {
        assert_eq!(asking("bytes=1000-"), Requested::Unsatisfiable);
        assert_eq!(asking("bytes=-0"), Requested::Unsatisfiable);
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-"));
        assert_eq!(requested(&headers, 0, "\"tag\""), Requested::Unsatisfiable);
    }

    #[test]
    fn anything_else_is_the_whole_body() {
        for range in [
            "bytes=0-1,5-6",
            "bytes=5-1",
            "items=0-1",
            "bytes=a-b",
            "bytes=-",
            "bytes",
        ] {
            assert_eq!(asking(range), Requested::Whole, "{range}");
        }
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-1"));
        headers.insert(header::IF_RANGE, HeaderValue::from_static("\"other\""));
        assert_eq!(requested(&headers, 1000, "\"tag\""), Requested::Whole);
        headers.insert(header::IF_RANGE, HeaderValue::from_static("\"tag\""));
        assert_eq!(requested(&headers, 1000, "\"tag\""), Requested::Part(0..2));
    }
}

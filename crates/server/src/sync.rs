//! Syncing a Mailbox: first sync's Labels and Messages, and changes since a
//! version (docs/specs/sync-protocol.md, sections 4 to 6).

use axum::Json;
use axum::extract::{Path, State};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use posthouse_protocol::{
    Attachment, Changes, Deleted, DeletedKind, Flag, Label, LabelRole, Labels, Message, Messages,
    Person,
};
use serde::Deserialize;
use sqlx::types::Json as Jsonb;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use std::collections::HashMap;
use uuid::Uuid;

use crate::auth::guard::SignedIn;
use crate::problem::{ApiQuery, Problem};
use crate::state::AppState;

/// The most objects one page holds, of every kind together.
pub(crate) const PAGE_SIZE: usize = 500;

/// A Mailbox the signed-in User can open.
pub(crate) struct OpenMailbox {
    pub id: Uuid,
    pub version: i64,
    /// The highest version of any deletion marker cleaned out.
    pub pruned_through: i64,
}

/// Opens the Mailbox the path names, if the User can. One they can't, one
/// that doesn't exist and an ID that isn't one all answer `not-found`, so the
/// answer never says which Mailboxes exist.
pub(crate) async fn open(
    conn: &mut PgConnection,
    signed_in: &SignedIn,
    mailbox_id: &str,
) -> Result<OpenMailbox, Problem> {
    let mailbox_id = Uuid::parse_str(mailbox_id).map_err(|_| Problem::not_found())?;
    sqlx::query_as!(
        OpenMailbox,
        "SELECT m.id, m.version, m.pruned_through
         FROM mailboxes m JOIN mailbox_access a ON a.mailbox_id = m.id
         WHERE m.id = $1 AND a.user_id = $2",
        mailbox_id,
        signed_in.user_id
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(Problem::not_found)
}

/// The end of the year 9999, in microseconds since 1970: no Message was
/// received later.
const LATEST_MICROS: i64 = 253_402_300_799_999_999;

/// The earliest time Postgres stores, 24 November 4714 BC, in microseconds
/// since 1970.
const EARLIEST_MICROS: i64 = -210_866_803_200_000_000;

/// Reads a Mailbox as it was at one moment: a write or clean-up that commits
/// meanwhile is wholly in the read or wholly out of it. Without this, a page
/// of changes could check which deletion markers are kept, and then miss
/// some that the clean-up deleted before the page read them.
async fn snapshot(db: &PgPool) -> sqlx::Result<Transaction<'static, Postgres>> {
    let mut tx = db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// A whole number of at least 0, written as plain digits.
fn whole_number(text: &str) -> Option<i64> {
    let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    digits.then(|| text.parse().ok()).flatten()
}

/// A whole number, written as plain digits with a `-` if it is below 0.
fn signed_number(text: &str) -> Option<i64> {
    match text.strip_prefix('-') {
        Some(digits) => whole_number(digits).map(|number| -number),
        None => whole_number(text),
    }
}

/// A cursor: the server's own text, opaque to the Device.
pub(crate) fn encode_cursor(text: &str) -> String {
    URL_SAFE_NO_PAD.encode(text)
}

/// The text of a cursor, or `bad-request` for one the server didn't make.
pub(crate) fn decode_cursor(cursor: &str) -> Result<String, Problem> {
    URL_SAFE_NO_PAD
        .decode(cursor)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(Problem::bad_request)
}

pub(crate) fn label_role(role: Option<&str>) -> Result<Option<LabelRole>, Problem> {
    Ok(match role {
        None => None,
        Some("inbox") => Some(LabelRole::Inbox),
        Some("sent") => Some(LabelRole::Sent),
        Some("drafts") => Some(LabelRole::Drafts),
        Some("junk") => Some(LabelRole::Junk),
        Some("trash") => Some(LabelRole::Trash),
        Some(other) => return Err(Problem::internal(format!("unknown label role {other}"))),
    })
}

/// The Mailbox's Labels with the given IDs, in that order.
pub(crate) async fn load_labels(
    conn: &mut PgConnection,
    mailbox_id: Uuid,
    ids: &[Uuid],
) -> Result<Vec<Label>, Problem> {
    let rows = sqlx::query!(
        "SELECT id, version, name, role FROM labels WHERE mailbox_id = $1 AND id = ANY($2)",
        mailbox_id,
        ids
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut labels = HashMap::with_capacity(rows.len());
    for row in rows {
        let label = Label {
            id: row.id,
            version: row.version,
            name: row.name,
            role: label_role(row.role.as_deref())?,
        };
        labels.insert(label.id, label);
    }
    Ok(ids.iter().filter_map(|id| labels.remove(id)).collect())
}

/// The Mailbox's Messages with the given IDs, in full and in that order.
pub(crate) async fn load_messages(
    conn: &mut PgConnection,
    mailbox_id: Uuid,
    ids: &[Uuid],
) -> Result<Vec<Message>, Problem> {
    let rows = sqlx::query!(
        r#"SELECT m.id, m.thread_id, m.version, m.raw_hash, m.size,
                  to_char(m.received_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"') AS "received_at!",
                  -- RFC 3339 writes only years 1 to 9999; a Date header
                  -- outside them is left out.
                  CASE WHEN m.date >= timestamptz '0001-01-01T00:00:00Z'
                        AND m.date < timestamptz '10000-01-01T00:00:00Z'
                       THEN to_char(m.date AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"')
                  END AS date,
                  m.from_addresses AS "from_addresses: Jsonb<Vec<Person>>",
                  m.to_addresses AS "to_addresses: Jsonb<Vec<Person>>",
                  m.cc_addresses AS "cc_addresses: Jsonb<Vec<Person>>",
                  m.reply_to_addresses AS "reply_to_addresses: Jsonb<Vec<Person>>",
                  m.subject, m.message_id_header, m.snippet,
                  m.attachments AS "attachments: Jsonb<Vec<Attachment>>",
                  m.read, m.starred, m.answered,
                  coalesce(array_agg(l.label_id ORDER BY l.label_id)
                               FILTER (WHERE l.label_id IS NOT NULL), '{}') AS "labels!"
           FROM messages m
           LEFT JOIN message_labels l ON l.mailbox_id = m.mailbox_id AND l.message_id = m.id
           WHERE m.mailbox_id = $1 AND m.id = ANY($2)
           GROUP BY m.mailbox_id, m.id"#,
        mailbox_id,
        ids
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut messages: HashMap<Uuid, Message> = rows
        .into_iter()
        .map(|row| {
            let flags = [
                (row.read, Flag::Read),
                (row.starred, Flag::Starred),
                (row.answered, Flag::Answered),
            ]
            .into_iter()
            .filter_map(|(set, flag)| set.then_some(flag))
            .collect();
            let message = Message {
                id: row.id,
                thread_id: row.thread_id,
                version: row.version,
                raw: row
                    .raw_hash
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
                size: row.size,
                received_at: row.received_at,
                date: row.date,
                from: row.from_addresses.0,
                to: row.to_addresses.0,
                cc: row.cc_addresses.0,
                reply_to: row.reply_to_addresses.0,
                subject: row.subject,
                message_id: row.message_id_header,
                snippet: row.snippet,
                attachments: row.attachments.0,
                labels: row.labels,
                flags,
            };
            (message.id, message)
        })
        .collect();
    Ok(ids.iter().filter_map(|id| messages.remove(id)).collect())
}

/// First sync, step 1: every Label, and the version its changes start from.
pub async fn labels(
    State(state): State<AppState>,
    signed_in: SignedIn,
    Path(mailbox_id): Path<String>,
) -> Result<Json<Labels>, Problem> {
    // The version is read first: a Label changed after it is sent again in
    // the changes since it, which is harmless.
    let mut tx = snapshot(&state.db).await?;
    let mailbox = open(&mut tx, &signed_in, &mailbox_id).await?;
    let ids = sqlx::query_scalar!(
        "SELECT id FROM labels WHERE mailbox_id = $1 ORDER BY id",
        mailbox.id
    )
    .fetch_all(&mut *tx)
    .await?;
    Ok(Json(Labels {
        labels: load_labels(&mut tx, mailbox.id, &ids).await?,
        version: mailbox.version,
    }))
}

#[derive(Deserialize)]
pub struct MessagesQuery {
    cursor: Option<String>,
}

/// First sync, step 2: Messages, newest first, in pages. The cursor is where
/// the last page ended: its `received_at` in microseconds, and its ID.
pub async fn messages(
    State(state): State<AppState>,
    signed_in: SignedIn,
    Path(mailbox_id): Path<String>,
    ApiQuery(page): ApiQuery<MessagesQuery>,
) -> Result<Json<Messages>, Problem> {
    let mut tx = snapshot(&state.db).await?;
    let mailbox = open(&mut tx, &signed_in, &mailbox_id).await?;
    // The first page starts above every Message.
    let (micros, id) = match page.cursor {
        None => (LATEST_MICROS, Uuid::nil()),
        Some(cursor) => {
            let text = decode_cursor(&cursor)?;
            let (micros, id) = text.split_once(':').ok_or_else(Problem::bad_request)?;
            let micros = signed_number(micros)
                .filter(|micros| (EARLIEST_MICROS..=LATEST_MICROS).contains(micros))
                .ok_or_else(Problem::bad_request)?;
            let id = Uuid::parse_str(id).map_err(|_| Problem::bad_request())?;
            (micros, id)
        }
    };
    // `received_at <= $2` on its own lets Postgres start reading the index
    // where the last page ended.
    let rows = sqlx::query!(
        r#"WITH after AS (SELECT timestamptz 'epoch' + $2::bigint * interval '1 microsecond' AS at)
           SELECT id, (extract(epoch FROM received_at) * 1000000)::bigint AS "micros!"
           FROM messages, after
           WHERE mailbox_id = $1
             AND received_at <= after.at
             AND (received_at < after.at OR id > $3)
           ORDER BY received_at DESC, id
           LIMIT $4"#,
        mailbox.id,
        micros,
        id,
        (PAGE_SIZE + 1) as i64
    )
    .fetch_all(&mut *tx)
    .await?;
    let next_cursor = (rows.len() > PAGE_SIZE)
        .then(|| &rows[PAGE_SIZE - 1])
        .map(|last| encode_cursor(&format!("{}:{}", last.micros, last.id)));
    let ids: Vec<Uuid> = rows.iter().take(PAGE_SIZE).map(|row| row.id).collect();
    Ok(Json(Messages {
        messages: load_messages(&mut tx, mailbox.id, &ids).await?,
        next_cursor,
    }))
}

#[derive(Deserialize)]
pub struct ChangesQuery {
    since: Option<String>,
    cursor: Option<String>,
}

/// Where the next page of changes starts: still among the Labels, or past
/// them among Messages and deletion markers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Labels,
    Rest,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Phase::Labels => "labels",
            Phase::Rest => "rest",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [Phase::Labels, Phase::Rest]
            .into_iter()
            .find(|phase| phase.as_str() == text)
    }
}

/// A changes cursor: the Mailbox and `since` it was issued for, the version
/// the first page fixed as the end, and the version and ID of the last
/// object sent in the current phase.
struct ChangesCursor {
    mailbox_id: Uuid,
    since: i64,
    upto: i64,
    phase: Phase,
    after: (i64, Uuid),
}

impl ChangesCursor {
    /// Where a phase starts: before every object changed above `since`.
    fn start(since: i64) -> (i64, Uuid) {
        (since, Uuid::max())
    }

    fn encode(&self) -> String {
        let (version, id) = self.after;
        encode_cursor(&format!(
            "{}:{}:{}:{}:{version}:{id}",
            self.mailbox_id,
            self.since,
            self.upto,
            self.phase.as_str()
        ))
    }

    fn decode(cursor: &str) -> Option<Self> {
        let text = decode_cursor(cursor).ok()?;
        let mut parts = text.splitn(6, ':');
        Some(Self {
            mailbox_id: Uuid::parse_str(parts.next()?).ok()?,
            since: whole_number(parts.next()?)?,
            upto: whole_number(parts.next()?)?,
            phase: Phase::parse(parts.next()?)?,
            after: (
                whole_number(parts.next()?)?,
                Uuid::parse_str(parts.next()?).ok()?,
            ),
        })
    }
}

/// Changes since a version, in pages: changed Labels first, then Messages and
/// deletion markers together in version order. The first page fixes the
/// version `upto` the Messages and markers stop at, so nothing changed
/// meanwhile is half-sent; the Device's next request, since that version,
/// picks it up. Labels don't stop there, so a Label renamed while the Device
/// pages through them is sent all the same, and a Message never names a
/// Label the Device hasn't had.
pub async fn changes(
    State(state): State<AppState>,
    signed_in: SignedIn,
    Path(mailbox_id): Path<String>,
    ApiQuery(query): ApiQuery<ChangesQuery>,
) -> Result<Json<Changes>, Problem> {
    let mut tx = snapshot(&state.db).await?;
    let mailbox = open(&mut tx, &signed_in, &mailbox_id).await?;
    let since = query
        .since
        .as_deref()
        .and_then(whole_number)
        .ok_or_else(Problem::bad_request)?;
    // Checked on every page: deletion markers cleaned out while the Device
    // pages through would be missed.
    if since < mailbox.pruned_through {
        return Err(Problem::changes_expired(format!(
            "This Mailbox keeps changes back to version {}; resync it.",
            mailbox.pruned_through
        )));
    }
    let mut cursor = match query.cursor {
        None => ChangesCursor {
            mailbox_id: mailbox.id,
            since,
            upto: mailbox.version,
            phase: Phase::Labels,
            after: ChangesCursor::start(since),
        },
        Some(cursor) => ChangesCursor::decode(&cursor)
            .filter(|cursor| {
                cursor.mailbox_id == mailbox.id && cursor.since == since && cursor.upto >= since
            })
            .ok_or_else(Problem::bad_request)?,
    };
    // The Mailbox's data was restored to an earlier version than the
    // Device's copy, or the pages it is part-way through.
    if since > mailbox.version || cursor.upto > mailbox.version {
        return Err(Problem::changes_expired(format!(
            "This Mailbox is at version {}, behind the Device's copy; resync it.",
            mailbox.version
        )));
    }

    let mut room = PAGE_SIZE;
    let mut labels = Vec::new();
    if cursor.phase == Phase::Labels {
        let (version, id) = cursor.after;
        let rows = sqlx::query!(
            "SELECT id, version FROM labels
             WHERE mailbox_id = $1 AND version >= $2 AND (version, id) > ($2, $3)
             ORDER BY version, id LIMIT $4",
            mailbox.id,
            version,
            id,
            (room + 1) as i64
        )
        .fetch_all(&mut *tx)
        .await?;
        let more = rows.len() > room;
        let rows = &rows[..rows.len().min(room)];
        let ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
        labels = load_labels(&mut tx, mailbox.id, &ids).await?;
        room -= rows.len();
        if more {
            let last = rows.last().expect("a full page");
            cursor.after = (last.version, last.id);
            return Ok(Json(page(labels, vec![], vec![], &cursor)));
        }
        cursor.phase = Phase::Rest;
        cursor.after = ChangesCursor::start(since);
        if room == 0 {
            return Ok(Json(page(labels, vec![], vec![], &cursor)));
        }
    }

    // Live Messages come back as `changed`; deletion markers as the kind
    // of what they removed.
    let (version, id) = cursor.after;
    let rows = sqlx::query!(
        r#"SELECT kind AS "kind!", id AS "id!", version AS "version!" FROM (
               SELECT 'changed' AS kind, id, version FROM messages
               WHERE mailbox_id = $1 AND version >= $2 AND (version, id) > ($2, $3)
                 AND version <= $4
               UNION ALL
               SELECT kind, id, version FROM deletion_markers
               WHERE mailbox_id = $1 AND version >= $2 AND (version, id) > ($2, $3)
                 AND version <= $4
           ) everything
           ORDER BY version, id LIMIT $5"#,
        mailbox.id,
        version,
        id,
        cursor.upto,
        (room + 1) as i64
    )
    .fetch_all(&mut *tx)
    .await?;
    let more = rows.len() > room;
    let rows = &rows[..rows.len().min(room)];
    let mut message_ids = Vec::new();
    let mut deleted = Vec::new();
    for row in rows {
        let kind = match row.kind.as_str() {
            "changed" => {
                message_ids.push(row.id);
                continue;
            }
            "message" => DeletedKind::Message,
            "label" => DeletedKind::Label,
            other => return Err(Problem::internal(format!("unknown kind {other}"))),
        };
        deleted.push(Deleted {
            kind,
            id: row.id,
            version: row.version,
        });
    }
    let messages = load_messages(&mut tx, mailbox.id, &message_ids).await?;
    if more {
        let last = rows.last().expect("a full page");
        cursor.after = (last.version, last.id);
        return Ok(Json(page(labels, messages, deleted, &cursor)));
    }
    Ok(Json(Changes {
        labels,
        messages,
        deleted,
        next_cursor: None,
        version: Some(cursor.upto),
    }))
}

/// A page that is not the last: it carries where the next one starts, and no
/// version.
fn page(
    labels: Vec<Label>,
    messages: Vec<Message>,
    deleted: Vec<Deleted>,
    next: &ChangesCursor,
) -> Changes {
    Changes {
        labels,
        messages,
        deleted,
        next_cursor: Some(next.encode()),
        version: None,
    }
}

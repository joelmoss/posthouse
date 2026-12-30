//! The audit trail, newest first, filtered by Workspace, person, table and
//! time (docs/audit-trail.md).

use askama::Template;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jiff::civil::DateTime;
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::state::AppState;
use crate::web::{PageError, render};

/// How many entries a page holds.
const PAGE: usize = 50;

/// The tables whose entries are shown in full, with the columns shown. None
/// holds mail: no subject, content or recipient of a message. An entry about
/// any other table, or another column of these, says only that it changed, so
/// a table added later shows nothing until someone has checked it and added
/// it here.
const SHOWN: &[(&str, &[&str])] = &[
    (
        "workspaces",
        &[
            "id",
            "name",
            "created_at",
            "sending_allowed",
            "sending_first_allowed_at",
            "sending_paused_at",
            "daily_limit",
        ],
    ),
    (
        "workspace_members",
        &["workspace_id", "user_id", "created_at"],
    ),
    (
        "users",
        &[
            "id",
            "name",
            "sign_in_address",
            "password_hash",
            "created_at",
        ],
    ),
    (
        "passkeys",
        &[
            "id",
            "user_id",
            "credential_id",
            "credential",
            "name",
            "created_at",
            "last_used_at",
        ],
    ),
    (
        "devices",
        &[
            "id",
            "user_id",
            "name",
            "platform",
            "created_at",
            "last_seen_at",
        ],
    ),
    // Only events: a session's row isn't audited.
    ("web_sessions", &[]),
    (
        "domains",
        &[
            "id",
            "workspace_id",
            "name",
            "stage",
            "created_at",
            "ownership_token",
            "dbl_clean_at",
            "stage_changed_at",
            "last_check",
            "checked_at",
            "check_claimed_at",
            "failures_in_a_row",
            "unreachable_since",
            "dbl_checked_at",
            "dropped_from",
            "dropped_at",
            "dbl_unlisted_at",
        ],
    ),
    (
        "domain_reviews",
        &[
            "id",
            "workspace_id",
            "domain_id",
            "reason",
            "details",
            "raised_at",
            "state",
            "decided_at",
            "alerted_at",
        ],
    ),
    (
        "dkim_keys",
        &[
            "workspace_id",
            "domain_id",
            "selector",
            "public_key",
            "private_key",
            "nonce",
            "master_key_version",
            "created_at",
        ],
    ),
    (
        "addresses",
        &[
            "id",
            "workspace_id",
            "domain_id",
            "mailbox_id",
            "local_part",
            "is_primary",
            "required",
            "created_at",
        ],
    ),
    (
        "mailboxes",
        &[
            "id",
            "workspace_id",
            "name",
            "version",
            "pruned_through",
            "created_at",
        ],
    ),
    (
        "mailbox_access",
        &["workspace_id", "mailbox_id", "user_id", "created_at"],
    ),
    (
        "workspace_keys",
        &[
            "workspace_id",
            "key",
            "nonce",
            "master_key_version",
            "created_at",
        ],
    ),
    // Never whose address it is: somebody a message was to.
    (
        "suppressed_addresses",
        &["id", "workspace_id", "suppressed_at"],
    ),
    // A row says that sending was turned on (`sending::turn_on`).
    ("sending_histories", &["history_id", "turned_on_at"]),
    // Written when an operator settles an uncertain one (`deliver::settle`).
    // The rest of a Delivery's row holds its envelope, or is of no use here.
    ("deliveries", &["state", "handovers"]),
    // Written when a dead job is run again (`jobs::run_again`).
    ("jobs", &["kind", "attempts", "dead_at", "run_at"]),
];

/// The columns shown for a table, or nothing for one that isn't on the list.
fn shown(table: &str) -> Option<&'static [&'static str]> {
    SHOWN
        .iter()
        .find(|(name, _)| *name == table)
        .map(|(_, columns)| *columns)
}

/// What the form sends. Empty fields filter nothing.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Filter {
    workspace: String,
    person: String,
    table: String,
    from: String,
    until: String,
    /// The last entry of the page before.
    older_than: String,
}

impl Filter {
    /// The page's address with this filter, from `older_than` on.
    fn link(&self, older_than: &str) -> String {
        let fields = [
            ("workspace", self.workspace.as_str()),
            ("person", &self.person),
            ("table", &self.table),
            ("from", &self.from),
            ("until", &self.until),
            ("older_than", older_than),
        ];
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields.iter().filter(|(_, value)| !value.is_empty()))
            .finish();
        if query.is_empty() {
            "/audit".into()
        } else {
            format!("/audit?{query}")
        }
    }

    fn is_empty(&self) -> bool {
        [
            &self.workspace,
            &self.person,
            &self.table,
            &self.from,
            &self.until,
        ]
        .into_iter()
        .all(String::is_empty)
    }
}

/// What is wrong with each field of the form.
#[derive(Default)]
struct Errors {
    workspace: Option<&'static str>,
    person: Option<&'static str>,
    table: Option<&'static str>,
    from: Option<&'static str>,
    until: Option<&'static str>,
}

impl Errors {
    fn any(&self) -> bool {
        self.workspace.is_some()
            || self.person.is_some()
            || self.table.is_some()
            || self.from.is_some()
            || self.until.is_some()
    }
}

struct Change {
    column: String,
    before: Option<String>,
    after: Option<String>,
}

/// Someone or something an entry names, and the ID that filters by it.
struct Named {
    id: Uuid,
    name: String,
}

struct Entry {
    at: String,
    /// `at`, for machines.
    iso: String,
    did: &'static str,
    table: Option<String>,
    row: Option<String>,
    /// Who acted, in words, and as the trail has it when that differs.
    who: String,
    actor: Option<String>,
    workspace: Option<Named>,
    person: Option<Named>,
    ip: Option<String>,
    user_agent: Option<String>,
    changes: Vec<Change>,
    /// Whether only some columns changed, so they are shown at once.
    update: bool,
}

#[derive(Template)]
#[template(path = "admin/audit.html")]
struct AuditPage {
    filter: Filter,
    errors: Errors,
    tables: Vec<String>,
    entries: Vec<Entry>,
    /// The next page, when there is one.
    older: Option<String>,
    /// The first page, from any other.
    newest: Option<String>,
}

pub async fn page(
    State(state): State<AppState>,
    filter: Result<Query<Filter>, QueryRejection>,
) -> Result<Response, PageError> {
    let bad_address = || PageError::new(StatusCode::BAD_REQUEST, "That page address isn't right.");
    let Query(mut filter) = filter.map_err(|_| bad_address())?;
    for field in [
        &mut filter.workspace,
        &mut filter.person,
        &mut filter.table,
        &mut filter.from,
        &mut filter.until,
    ] {
        // Postgres can't take a NUL.
        *field = field.trim().replace('\0', "");
    }
    let older_than: Option<Uuid> = match filter.older_than.as_str() {
        "" => None,
        id => Some(id.parse().map_err(|_| bad_address())?),
    };
    let mut conn = state.db.acquire().await?;
    let tables = tables(&mut conn).await?;
    let mut errors = Errors::default();
    let workspaces = workspaces(&mut conn, &filter.workspace).await?;
    if workspaces.as_ref().is_some_and(Vec::is_empty) {
        errors.workspace = Some("There's no Workspace with that name.");
    }
    let people = people(&mut conn, &filter.person).await?;
    if people.as_ref().is_some_and(Vec::is_empty) {
        errors.person = Some("Nobody has signed up with that address.");
    }
    if !filter.table.is_empty() && !tables.contains(&filter.table) {
        errors.table = Some("The audit trail doesn't cover that table.");
    }
    let from = time(&filter.from);
    let until = time(&filter.until);
    const TIME: &str = "Give a date and time, such as 2026-12-22T09:30.";
    if from.is_err() {
        errors.from = Some(TIME);
    }
    if until.is_err() {
        errors.until = Some(TIME);
    }
    if let (Ok(Some(from)), Ok(Some(until))) = (from, until)
        && from >= until
    {
        errors.until = Some("This must be later than the first time.");
    }
    if errors.any() {
        let page = AuditPage {
            filter,
            errors,
            tables,
            entries: Vec::new(),
            older: None,
            newest: None,
        };
        return Ok((StatusCode::UNPROCESSABLE_ENTITY, render(&page)).into_response());
    }
    let mut entries = entries(
        &mut conn,
        &Wanted {
            workspaces,
            people,
            table: Some(filter.table.clone()).filter(|table| !table.is_empty()),
            from: from.ok().flatten(),
            until: until.ok().flatten(),
            older_than,
        },
    )
    .await?;
    // One more than a page holds was asked for, to know if there are more.
    let more = entries.len() > PAGE;
    entries.truncate(PAGE);
    let older = entries
        .last()
        .filter(|_| more)
        .map(|(id, _)| filter.link(&id.to_string()));
    let newest = older_than.map(|_| filter.link(""));
    Ok(render(&AuditPage {
        filter,
        errors,
        tables,
        entries: entries.into_iter().map(|(_, entry)| entry).collect(),
        older,
        newest,
    }))
}

/// A time from the form, in UTC, or nothing for an empty field.
fn time(value: &str) -> Result<Option<DateTime>, ()> {
    if value.is_empty() {
        return Ok(None);
    }
    let time: DateTime = value.parse().map_err(|_| ())?;
    // Postgres can't read a year before 1 as jiff writes it.
    (time.year() >= 1).then_some(Some(time)).ok_or(())
}

/// The tables an entry can be about: those with an audit trigger, and the
/// three the server records itself.
async fn tables(conn: &mut PgConnection) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar!(
        r#"SELECT c.relname::text AS "name!"
           FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid
           WHERE t.tgfoid = 'audit_row'::regproc AND c.relnamespace = 'public'::regnamespace
           UNION SELECT unnest(ARRAY['deliveries', 'jobs', 'web_sessions'])
           ORDER BY 1"#
    )
    .fetch_all(conn)
    .await
}

/// The Workspaces a name or ID means, deleted ones included, or nothing when
/// none was asked for.
async fn workspaces(conn: &mut PgConnection, asked: &str) -> sqlx::Result<Option<Vec<Uuid>>> {
    if asked.is_empty() {
        return Ok(None);
    }
    if let Ok(id) = asked.parse() {
        return Ok(Some(vec![id]));
    }
    sqlx::query_scalar!(
        r#"SELECT id AS "id!" FROM workspaces WHERE lower(name) = lower($1)
           UNION
           SELECT workspace_id FROM audit_entries
           WHERE table_name = 'workspaces' AND workspace_id IS NOT NULL
             AND lower($1) IN (lower(before ->> 'name'), lower(after ->> 'name'))"#,
        asked
    )
    .fetch_all(conn)
    .await
    .map(Some)
}

/// The Users a sign-in address or ID means, deleted ones included, or nothing
/// when nobody was asked for.
async fn people(conn: &mut PgConnection, asked: &str) -> sqlx::Result<Option<Vec<Uuid>>> {
    if asked.is_empty() {
        return Ok(None);
    }
    if let Ok(id) = asked.parse() {
        return Ok(Some(vec![id]));
    }
    sqlx::query_scalar!(
        r#"SELECT id AS "id!" FROM users WHERE sign_in_address = lower($1)
           UNION
           SELECT user_id FROM audit_entries
           WHERE table_name = 'users' AND user_id IS NOT NULL
             AND lower($1) IN (before ->> 'sign_in_address', after ->> 'sign_in_address')"#,
        asked
    )
    .fetch_all(conn)
    .await
    .map(Some)
}

struct Wanted {
    workspaces: Option<Vec<Uuid>>,
    people: Option<Vec<Uuid>>,
    table: Option<String>,
    from: Option<DateTime>,
    until: Option<DateTime>,
    older_than: Option<Uuid>,
}

/// The entries wanted, newest first, and one more than a page holds. Someone's
/// entries are those about them and those they made.
///
/// They are in the order of their IDs, which hold the time each was written,
/// so a page is read from the primary key, and entries written at one moment
/// keep their order from page to page.
async fn entries(conn: &mut PgConnection, wanted: &Wanted) -> sqlx::Result<Vec<(Uuid, Entry)>> {
    let acted: Option<Vec<String>> = wanted
        .people
        .as_ref()
        .map(|people| people.iter().map(|id| format!("user:{id} %")).collect());
    let utc = |time: Option<DateTime>| time.map(|time| format!("{time}Z"));
    let rows = sqlx::query!(
        r#"SELECT e.id AS "id!",
                  to_char(e.at AT TIME ZONE 'UTC', 'FMDD Mon YYYY, HH24:MI:SS') AS "at!",
                  to_char(e.at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"') AS "iso!",
                  e.actor AS "actor!", e.action AS "action!", e.table_name, e.row_id,
                  e.before, e.after, host(e.ip) AS ip, e.user_agent,
                  e.workspace_id, w.name AS "workspace?",
                  e.user_id, u.sign_in_address AS "person?",
                  a.sign_in_address AS "acted?"
           FROM audit_entries e
           LEFT JOIN workspaces w ON w.id = e.workspace_id
           LEFT JOIN users u ON u.id = e.user_id
           LEFT JOIN users a ON a.id = substring(e.actor FROM '^user:([0-9a-f-]{36}) ')::uuid
           WHERE ($1::uuid[] IS NULL OR e.workspace_id = ANY($1))
             AND ($2::uuid[] IS NULL OR e.user_id = ANY($2) OR e.actor LIKE ANY($3::text[]))
             AND ($4::text IS NULL OR e.table_name = $4)
             AND ($5::text IS NULL OR e.at >= $5::text::timestamptz)
             AND ($6::text IS NULL OR e.at < $6::text::timestamptz)
             AND ($7::uuid IS NULL OR e.id < $7)
           ORDER BY e.id DESC
           LIMIT $8"#,
        wanted.workspaces.as_deref(),
        wanted.people.as_deref(),
        acted.as_deref(),
        wanted.table,
        utc(wanted.from),
        utc(wanted.until),
        wanted.older_than,
        PAGE as i64 + 1
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let columns = row.table_name.as_deref().map(shown);
            let (who, raw) = who(&row.actor, row.acted);
            let entry = Entry {
                at: row.at,
                iso: row.iso,
                did: did(&row.action),
                // A row's ID can be made of its columns, so it is hidden with
                // them.
                row: match columns {
                    Some(Some(_)) => row.row_id,
                    _ => None,
                },
                table: row.table_name,
                who,
                actor: raw.then_some(row.actor),
                workspace: row.workspace_id.map(|id| Named {
                    id,
                    name: row.workspace.unwrap_or_else(|| format!("{id} (deleted)")),
                }),
                person: row.user_id.map(|id| Named {
                    id,
                    name: row.person.unwrap_or_else(|| format!("{id} (deleted)")),
                }),
                ip: row.ip,
                user_agent: row.user_agent,
                update: row.action == "update",
                changes: changes(columns.flatten().unwrap_or(&[]), row.before, row.after),
            };
            (row.id, entry)
        })
        .collect())
}

/// What an action says was done.
fn did(action: &str) -> &'static str {
    match action {
        "create" => "Created",
        "update" => "Changed",
        "delete" => "Deleted",
        "sign_in" => "Signed in",
        "sign_in_failed" => "Failed to sign in",
        "sign_out" => "Signed out",
        _ => "Something else",
    }
}

/// Who acted, in words, and whether the actor as recorded says more.
fn who(actor: &str, address: Option<String>) -> (String, bool) {
    let Some(rest) = actor.strip_prefix("user:") else {
        return (actor.to_owned(), false);
    };
    let how = if rest.contains(" device:") {
        "in an app"
    } else {
        "on the website"
    };
    let who = address.unwrap_or_else(|| "a deleted User".into());
    (format!("{who}, {how}"), true)
}

/// The changed columns, showing the values of those in `columns` only.
fn changes(columns: &[&str], before: Option<Value>, after: Option<Value>) -> Vec<Change> {
    let object = |value: Option<Value>| match value {
        Some(Value::Object(fields)) => fields,
        _ => Default::default(),
    };
    let (mut before, mut after) = (object(before), object(after));
    let mut names: Vec<String> = before.keys().chain(after.keys()).cloned().collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .map(|column| {
            let text = |value: Value| match columns.contains(&column.as_str()) {
                true => shown_value(value),
                false => "not shown".into(),
            };
            Change {
                before: before.remove(&column).map(text),
                after: after.remove(&column).map(text),
                column,
            }
        })
        .collect()
}

fn shown_value(value: Value) -> String {
    match value {
        Value::Null => "empty".into(),
        Value::String(text) => text,
        value => value.to_string(),
    }
}

//! Telling the sender when a Delivery fails (docs/sending-mail.md): a report
//! in their Inbox, in the Thread of the message it is about.
//!
//! There are two kinds. When the outbound Postfix gives up on a recipient, it
//! writes a report itself, which it brings to a listener of its own
//! ([`Reports`]). For a Delivery that fails before Postfix has it, the server
//! writes one, in the `report-failure` job.
//!
//! Either is filed in the same transaction as its row in `delivery_reports`,
//! so it is made once, wherever a run stops. Neither is ever answered: it is
//! put straight in the Mailbox, and is no Delivery itself.
//!
//! That transaction isn't the job's own, though other jobs write in theirs
//! (docs/adr/0017). Every write to a Mailbox goes through a [`MailboxWrite`],
//! which begins its own, and both kinds are filed by the same code, though
//! Postfix's have no job. So a report stays when the job that filed it then
//! fails. That is safe because the row stays with it: the next run finds the
//! row, and files nothing. The two can't wait for each other either, since the
//! job's own transaction locks nothing but the job.

use bytes::Bytes;
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use std::collections::{BTreeMap, HashMap};
use uuid::Uuid;

use crate::address::ignoring_case;
use crate::audit::Actor;
use crate::deliver;
use crate::ingest::{self, Filed, Outcome, TIME_LIMIT};
use crate::jobs::{self, Job, NewJob};
use crate::mailbox::MailboxWrite;
use crate::storage::Storage;
use crate::suppressed;

/// The job that writes the report for a Delivery that failed before Postfix
/// had it.
pub const REPORT_JOB: &str = "report-failure";

/// The `report-failure` job for a Delivery, queued in the transaction that
/// fails it.
pub(crate) fn job(delivery_id: Uuid) -> NewJob {
    NewJob::new(REPORT_JOB)
        .payload(json!({ "delivery_id": delivery_id }))
        .key(format!("{REPORT_JOB}:{delivery_id}"))
}

/// The same job, for a Delivery that failed since its Domain was decided
/// against (`reviews::decide`).
pub(crate) fn job_for_refused(delivery_id: Uuid) -> NewJob {
    job(delivery_id).payload(json!({ "delivery_id": delivery_id, "domain_refused": true }))
}

/// Runs the job: writes the report, and files it, unless that is done.
pub(crate) async fn run(
    conn: &mut PgConnection,
    job: &Job,
    db: &PgPool,
    storage: &Storage,
) -> Result<(), jobs::Error> {
    let delivery_id = deliver::delivery_of(job)?;
    let Some(row) = sqlx::query!(
        r#"SELECT d.workspace_id, d.mailbox_id, d.message_id, d.sender, d.recipients, d.handovers,
                  to_char(d.created_at AT TIME ZONE 'UTC',
                          'FMDD FMMonth YYYY "at" HH24:MI "UTC"') AS "sent!",
                  to_char(d.state_changed_at AT TIME ZONE 'UTC',
                          'Dy, DD Mon YYYY HH24:MI:SS "+0000"') AS "failed!",
                  m.subject AS "subject?"
           FROM deliveries d
           LEFT JOIN messages m ON m.mailbox_id = d.mailbox_id AND m.id = d.message_id
           WHERE d.id = $1 AND d.state = 'failed'"#,
        delivery_id
    )
    .fetch_optional(conn)
    .await?
    else {
        tracing::info!(%delivery_id, "a Delivery to report is gone");
        return Ok(());
    };
    let raw = Bytes::from(written(&Failure {
        delivery_id,
        sender: &row.sender,
        recipients: &row.recipients,
        certain: row.handovers == 0,
        domain_refused: job.payload["domain_refused"] == true,
        sent: &row.sent,
        failed: &row.failed,
        subject: row.subject.as_deref(),
    }));
    let about = About {
        delivery_id,
        workspace_id: row.workspace_id,
        mailbox_id: row.mailbox_id,
        message_id: row.message_id,
        sender: row.sender,
    };
    file(db, storage, &job.actor(), &about, raw, None).await
}

/// What the server's own report says.
struct Failure<'a> {
    delivery_id: Uuid,
    sender: &'a str,
    recipients: &'a [String],
    /// Whether Postfix was never given the message, so nobody can have it.
    certain: bool,
    /// Whether it failed since its Domain was decided against.
    domain_refused: bool,
    sent: &'a str,
    failed: &'a str,
    /// Nothing if the message has been deleted.
    subject: Option<&'a str>,
}

/// The server's own report, as a raw message.
///
/// One that Postfix was given, or began to be, may have been closed as not
/// sent with no log to check, or its answer may have come too late. So its
/// report never says for certain that nobody has the message.
fn written(failure: &Failure<'_>) -> String {
    let recipients: String = failure
        .recipients
        .iter()
        .map(|address| format!("    {address}\r\n"))
        .collect();
    let said = if failure.certain {
        "Your message wasn't sent. It didn't go to:"
    } else {
        "As far as we can tell, your message didn't reach:"
    };
    let advice = match (failure.domain_refused, failure.certain) {
        (true, _) => format!(
            "We looked at {domain}, and decided that {domain} can't send mail with Posthouse. So \
             we won't try again.\r\n\
             \r\n\
             If you think that is wrong, write to postmaster@posthouse.email from an address at \
             another domain.",
            domain = failure.sender.rsplit('@').next().unwrap_or_default(),
        ),
        (false, true) => {
            "We won't try again. If you still want them to have it, send it again.".to_owned()
        }
        (false, false) => "We won't try again. We can't be certain that nobody has it, so you may \
                           want to ask them before you send it again."
            .to_owned(),
    };
    let subject = failure
        .subject
        .map(|subject| subject.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|subject| !subject.is_empty())
        .map(|subject| format!(", with the subject \"{subject}\""))
        .unwrap_or_default();
    // The sender on a report's envelope is empty (RFC 3464), and it says that
    // no person wrote it, so nothing answers it (RFC 3834).
    format!(
        "Return-Path: <>\r\n\
         Date: {}\r\n\
         From: Posthouse <mailer-daemon@posthouse.email>\r\n\
         To: {}\r\n\
         Subject: Your message couldn't be delivered\r\n\
         Message-ID: <report.{}@posthouse.email>\r\n\
         Auto-Submitted: auto-replied\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Transfer-Encoding: 8bit\r\n\
         \r\n\
         {said}\r\n\
         \r\n\
         {recipients}\
         \r\n\
         It is the message you sent on {}{subject}.\r\n\
         \r\n\
         {advice}\r\n",
        failure.failed, failure.sender, failure.delivery_id, failure.sent,
    )
}

/// The Delivery a report is about, and the Message that Delivery sent.
struct About {
    delivery_id: Uuid,
    workspace_id: Uuid,
    mailbox_id: Uuid,
    message_id: Uuid,
    /// The From Address.
    sender: String,
}

/// Files a report under Inbox, in the Thread of the message it is about, or in
/// one of its own if that has been deleted or is in Junk. Does nothing if it is filed
/// already. `failed` is what Postfix's own report says of each recipient. Those that don't exist
/// become Suppressed addresses of the Workspace.
async fn file(
    db: &PgPool,
    storage: &Storage,
    actor: &Actor,
    about: &About,
    raw: Bytes,
    failed: Option<&BTreeMap<String, Why>>,
) -> Result<(), jobs::Error> {
    let delivery_id = about.delivery_id;
    let key = storage
        .key_for_delivery(db, actor, about.workspace_id)
        .await?;
    let stored = storage
        .store(db, &key, about.mailbox_id, raw.clone())
        .await?;
    let write = MailboxWrite::begin(db, about.mailbox_id, actor).await?;
    let (Some(hash), Some(mut write)) = (stored, write) else {
        tracing::info!(%delivery_id, "a report's Mailbox is gone");
        return Ok(());
    };
    let new = sqlx::query!(
        "INSERT INTO delivery_reports (delivery_id, raw_hash, from_postfix) VALUES ($1, $2, $3)
         ON CONFLICT DO NOTHING",
        delivery_id,
        &hash[..],
        failed.is_some()
    )
    .execute(&mut *write)
    .await?;
    if new.rows_affected() == 0 {
        tracing::info!(%delivery_id, "a report was filed already");
        return Ok(());
    }
    for (recipient, why) in failed.into_iter().flatten() {
        sqlx::query!(
            "INSERT INTO failed_recipients (delivery_id, raw_hash, recipient, status, reply_code)
             VALUES ($1, $2, $3, $4, $5)",
            delivery_id,
            &hash[..],
            recipient,
            why.status,
            why.reply_code
        )
        .execute(&mut *write)
        .await?;
    }
    let gone: Vec<String> = failed
        .into_iter()
        .flatten()
        .filter(|(_, why)| {
            why.refused_by_name && suppressed::doesnt_exist(&why.status, why.reply_code)
        })
        .map(|(recipient, _)| recipient.clone())
        .collect();
    if !gone.is_empty() {
        suppressed::add(&mut write, about.workspace_id, &gone).await?;
    }
    let parsed = ingest::read(&raw);
    // Not by ingest's rules: a report's subject isn't the message's, and what
    // it says of the message could have been written by a recipient.
    let thread_id = match thread_about(&mut write, about.mailbox_id, about.message_id).await? {
        Some(id) => id,
        None => {
            ingest::start_thread(&mut write, about.mailbox_id, &parsed.subject_key, false).await?
        }
    };
    let message_id = ingest::file(
        &mut write,
        &parsed,
        &hash,
        raw.len(),
        Filed::Inbox,
        &[about.sender.to_lowercase()],
        Some(thread_id),
    )
    .await?;
    write.commit().await?;
    tracing::info!(
        %delivery_id,
        mailbox_id = %about.mailbox_id,
        %message_id,
        from_postfix = failed.is_some(),
        "told the sender that a Delivery failed"
    );
    Ok(())
}

/// The Thread a report about this Message goes in: the Message's own, unless it has gone or is in
/// Junk.
async fn thread_about(
    held: &mut PgConnection,
    mailbox_id: Uuid,
    message_id: Uuid,
) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar!(
        "SELECT m.thread_id FROM messages m
         JOIN threads t ON t.mailbox_id = m.mailbox_id AND t.id = m.thread_id
         WHERE m.mailbox_id = $1 AND m.id = $2 AND NOT t.junk",
        mailbox_id,
        message_id
    )
    .fetch_optional(held)
    .await
}

/// The Thread that a report filed here goes back to when it is taken out of Junk, by the rule that
/// filed it. Nothing if the message with this hash isn't a report, whatever it looks like.
pub(crate) async fn thread_of_report(
    held: &mut PgConnection,
    mailbox_id: Uuid,
    raw_hash: &[u8],
) -> sqlx::Result<Option<Uuid>> {
    let about = sqlx::query_scalar!(
        "SELECT d.message_id FROM delivery_reports r JOIN deliveries d ON d.id = r.delivery_id
         WHERE r.raw_hash = $2 AND d.mailbox_id = $1",
        mailbox_id,
        raw_hash
    )
    .fetch_optional(&mut *held)
    .await?;
    match about {
        Some(message_id) => thread_about(held, mailbox_id, message_id).await,
        None => Ok(None),
    }
}

/// Takes the reports the outbound Postfix writes, on a listener that nothing
/// else is told of (`edge/postfix-outbound/main.cf`).
#[derive(Clone)]
pub struct Reports {
    db: PgPool,
    storage: Storage,
}

impl Reports {
    pub fn new(db: PgPool, storage: Storage) -> Self {
        Self { db, storage }
    }

    /// Files one report. Postfix keeps it, and tries again, on
    /// [`Outcome::TryLater`].
    pub(crate) async fn take(&self, raw: Bytes) -> Outcome {
        let Some(status) = Status::read(&raw) else {
            // Every message is handed over with its Delivery's ID, so this is
            // a fault of ours, and Postfix keeps the report while it is fixed.
            tracing::error!("a report from the outbound Postfix names no Delivery");
            return Outcome::TryLater;
        };
        let delivery_id = status.delivery_id;
        match tokio::time::timeout(TIME_LIMIT, self.file(status, raw)).await {
            Ok(Ok(())) => Outcome::Delivered,
            Ok(Err(error)) => {
                tracing::warn!(%delivery_id, %error, "couldn't file a report");
                Outcome::TryLater
            }
            Err(_) => {
                tracing::warn!(%delivery_id, "filing a report took too long");
                Outcome::TryLater
            }
        }
    }

    async fn file(&self, status: Status, raw: Bytes) -> Result<(), jobs::Error> {
        let delivery_id = status.delivery_id;
        let row = sqlx::query!(
            "SELECT workspace_id, mailbox_id, message_id, sender, recipients
             FROM deliveries WHERE id = $1",
            delivery_id
        )
        .fetch_optional(&self.db)
        .await?;
        let Some(row) = row else {
            // Deleted with its Mailbox, or made after the backup that a
            // restore used.
            tracing::warn!(%delivery_id, "a report is about a Delivery that is gone");
            return Ok(());
        };
        // Postfix can't give up on a message it doesn't have, so the report
        // settles a Delivery that isn't settled yet. Left so, it could go again,
        // or be closed as sent to nobody, when only some of them failed.
        deliver::handed_over(&self.db, delivery_id, status.handover).await?;
        let mut failed = BTreeMap::new();
        for (address, why) in status.failed {
            let lower = ignoring_case(&address);
            match row.recipients.iter().find(|r| ignoring_case(r) == lower) {
                Some(recipient) => {
                    failed.insert(recipient.clone(), why);
                }
                None => tracing::warn!(
                    %delivery_id,
                    "a report names a recipient that its Delivery doesn't have"
                ),
            }
        }
        let about = About {
            delivery_id,
            workspace_id: row.workspace_id,
            mailbox_id: row.mailbox_id,
            message_id: row.message_id,
            sender: row.sender,
        };
        let actor = Actor::ingest(None);
        file(&self.db, &self.storage, &actor, &about, raw, Some(&failed)).await
    }
}

/// Why Postfix gave up on a recipient: codes alone, never what was said.
#[derive(Debug, PartialEq, Eq)]
struct Why {
    status: String,
    /// The other server's reply, if one is why.
    reply_code: Option<i16>,
    /// Whether that was certainly to this recipient's own `RCPT TO`. If it was to the message, the
    /// server has taken every recipient, and any of them may be why.
    refused_by_name: bool,
}

/// What a report from the outbound Postfix says, in the part of it that is for
/// programs (RFC 3464), and which recipients were refused by name, which it says only to people.
#[derive(Debug, PartialEq, Eq)]
struct Status {
    delivery_id: Uuid,
    handover: i32,
    failed: Vec<(String, Why)>,
}

impl Status {
    /// Nothing if it isn't such a report, or names no Delivery.
    ///
    /// The Delivery is the one Postfix was told of with the envelope (`ENVID`,
    /// RFC 3461), which it gives back among its fields about the whole message.
    /// The message itself, which is in the report too, isn't asked. Nor is what
    /// another server said, which is only ever in a field about one recipient,
    /// and which Postfix keeps from starting a line.
    fn read(raw: &[u8]) -> Option<Self> {
        let part = posthouse_mime::decode_part(raw, "2").filter(|part| {
            // The second when an address isn't ASCII (RFC 6533).
            ["message/delivery-status", "message/global-delivery-status"]
                .iter()
                .any(|kind| part.content_type.eq_ignore_ascii_case(kind))
        })?;
        let for_people = posthouse_mime::decode_part(raw, "1")
            .filter(|part| part.content_type.eq_ignore_ascii_case("text/plain"));
        let refusals = for_people
            .map(|part| refusals(&String::from_utf8_lossy(&part.body)))
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&part.body);
        let mut groups = groups(&text).into_iter();
        let id = groups.next()?.remove("original-envelope-id")?;
        let (delivery_id, handover) = id.split_once(':')?;
        Some(Self {
            delivery_id: delivery_id.parse().ok()?,
            handover: handover.parse().ok()?,
            failed: groups
                .filter_map(|group| failed(group, &refusals))
                .collect(),
        })
    }
}

/// The fields of each group in a delivery status, by name in lower case. An
/// empty line ends a group, and a line that starts with a space goes on with
/// the field before it.
fn groups(text: &str) -> Vec<BTreeMap<String, String>> {
    let mut groups = Vec::new();
    let mut group: BTreeMap<String, String> = BTreeMap::new();
    let mut last: Option<String> = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            if !group.is_empty() {
                groups.push(std::mem::take(&mut group));
            }
            last = None;
        } else if line.starts_with([' ', '\t']) {
            if let Some(value) = last.as_ref().and_then(|name| group.get_mut(name)) {
                value.push(' ');
                value.push_str(line.trim());
            }
        } else if let Some((name, value)) = line.split_once(':') {
            let name = name.to_ascii_lowercase();
            group.insert(name.clone(), value.trim().to_owned());
            last = Some(name);
        }
    }
    if !group.is_empty() {
        groups.push(group);
    }
    groups
}

/// What another server replied to each recipient's own `RCPT TO`, as Postfix tells people of it,
/// and `None` for any it says something else of. An address is as Postfix has it, and a reply has
/// one space for each run of them.
///
/// Postfix writes a paragraph for each recipient (`bounce_recipient_log` in its source), between
/// empty lines:
///
/// ```text
/// <ann@example.org>: host mx.example.org[192.0.2.1] said: 550 5.1.1 No such user
///     (in reply to RCPT TO command)
/// ```
///
/// Only the first line of one isn't indented, and what the other server said has no line endings by
/// then. So a reply can't begin a paragraph about anybody else. Nor can it say which command it is
/// to, since Postfix's own words come after it. Whatever isn't just so is no evidence.
fn refusals(text: &str) -> HashMap<String, Option<String>> {
    let mut paragraphs: Vec<Vec<&str>> = Vec::new();
    let mut after_empty = false;
    let mut is_open = false;
    for line in text.lines() {
        let is_empty = line.trim().is_empty();
        if after_empty && line.starts_with('<') {
            paragraphs.push(line.split_whitespace().collect());
            is_open = true;
        } else if is_open && !is_empty && line.starts_with(' ') {
            let paragraph = paragraphs.last_mut().expect("one is open");
            paragraph.extend(line.split_whitespace());
        } else {
            is_open = false;
        }
        after_empty = is_empty;
    }
    let mut refusals = HashMap::new();
    for paragraph in paragraphs {
        let paragraph = paragraph.join(" ");
        let Some((address, said)) = paragraph[1..].split_once(">: ") else {
            continue;
        };
        let reply = reply_to_rcpt(said).map(str::to_owned);
        // Told of twice, both must say the same.
        refusals
            .entry(address.to_owned())
            .and_modify(|known| {
                if *known != reply {
                    *known = None;
                }
            })
            .or_insert(reply);
    }
    refusals
}

/// The other server's reply, if Postfix says it was to `RCPT TO`.
fn reply_to_rcpt(said: &str) -> Option<&str> {
    // Not `refused to talk to me`, after which the server's own words are the last.
    let (host, said) = said.strip_prefix("host ")?.split_once(" said: ")?;
    if host.contains(' ') {
        return None;
    }
    said.strip_suffix(" (in reply to RCPT TO command)")
}

/// The recipient a group is about, and why Postfix gave up on it, if it did.
fn failed(
    group: BTreeMap<String, String>,
    refusals: &HashMap<String, Option<String>>,
) -> Option<(String, Why)> {
    if !group.get("action")?.eq_ignore_ascii_case("failed") {
        return None;
    }
    let (_, address) = group.get("final-recipient")?.split_once(';')?;
    let status = group.get("status")?.split_whitespace().next()?;
    if !crate::outbound::is_status(status) {
        return None;
    }
    // `smtp; 550 5.1.1 …` is what another server replied. Postfix's own
    // reasons are `X-Postfix; …`.
    let reply = group.get("diagnostic-code").and_then(|said| {
        let (kind, said) = said.split_once(';')?;
        let is_reply = kind.trim().eq_ignore_ascii_case("smtp");
        is_reply.then(|| said.split_whitespace().collect::<Vec<_>>().join(" "))
    });
    let reply_code = reply
        .as_ref()
        .and_then(|said| said.get(..3)?.parse().ok())
        .filter(|code| (200..600).contains(code));
    let address = address.trim();
    // Both parts must tell of the same reply.
    let refused_by_name = match refusals.get(address) {
        Some(Some(said)) => reply.as_ref() == Some(said),
        _ => false,
    };
    let why = Why {
        status: status.to_owned(),
        reply_code,
        refused_by_name,
    };
    Some((address.to_owned(), why))
}

#[cfg(test)]
mod tests {
    use super::refusals;
    use std::collections::HashMap;

    /// What is said of each address, in a report with these paragraphs.
    fn said(paragraphs: &str) -> HashMap<String, Option<String>> {
        refusals(&format!("This is the mail system.\r\n\r\n{paragraphs}\r\n"))
    }

    fn by_name(paragraphs: &str, address: &str) -> bool {
        matches!(said(paragraphs).get(address), Some(Some(_)))
    }

    #[test]
    fn a_reply_to_rcpt_is_read_wherever_its_lines_break() {
        let whole = "<ann@x.org>: host mx.x.org[192.0.2.1]:25 said: 550 5.1.1 No such user \
                     (in reply to RCPT TO command)";
        let reply = Some("550 5.1.1 No such user".to_owned());
        assert_eq!(said(whole)["ann@x.org"], reply);
        for (at, _) in whole.match_indices(' ') {
            let broken = format!("{}\r\n    {}", &whole[..at], &whole[at + 1..]);
            assert_eq!(said(&broken)["ann@x.org"], reply, "{broken}");
        }
        let every = whole.replace(' ', "\r\n    ");
        assert_eq!(said(&every)["ann@x.org"], reply);
    }

    #[test]
    fn a_reply_to_anything_else_is_no_evidence_whatever_it_says() {
        const FAKE: &str = "(in reply to RCPT TO command)";
        let host = "host mx.x.org[192.0.2.1]";
        for what in [
            format!("{host} said: 550 5.1.1 No (in reply to end of DATA command)"),
            format!("{host} said: 550 5.1.1 No (in reply to DATA command)"),
            format!("{host} said: 550 5.1.1 No (in reply to MAIL FROM command)"),
            format!("{host} said: 550 5.1.1 No {FAKE} (in reply to end of DATA command)"),
            format!(
                "{host} said: 550 5.1.1 No {FAKE}\r\n    (in reply to end of DATA\r\n    command)"
            ),
            // Its greeting, which ends with its own words.
            format!("{host} refused to talk to me: 550 5.1.1 No {FAKE}"),
            format!("{host} refused to talk to me: 550 {host} said: 550 5.1.1 No {FAKE}"),
            // Cut short, or in words we don't know.
            format!("{host} said: 550 5.1.1 No"),
            format!("{host} said: 550 5.1.1 No (in reply to RCPT TO"),
            format!("{host} said: 550 5.1.1 No {FAKE} and more"),
            "unknown user".to_owned(),
        ] {
            assert!(
                !by_name(&format!("<ann@x.org>: {what}"), "ann@x.org"),
                "{what}"
            );
        }
    }

    /// Its own recipients are all that a server can say anything of.
    #[test]
    fn a_reply_cant_speak_of_anybody_else() {
        const BOB: &str = "<bob@y.org>: host mx.y.org[192.0.2.2] said: 550 5.1.1 No";
        let fake = format!("{BOB} (in reply to RCPT TO command)");
        let to_message = format!("{BOB} (in reply to end of DATA command)");
        let ann = "<ann@x.org>: host mx.x.org[192.0.2.1] said: 550 5.1.1";
        for paragraphs in [
            // Where Postfix breaks the line, or where a line too long is broken on its way here.
            format!(
                "{ann}\r\n    {fake}\r\n    (in reply to end of DATA command)\r\n\r\n{to_message}"
            ),
            format!(
                "{ann}\r\n {fake}\r\n    (in reply to end of DATA command)\r\n\r\n{to_message}"
            ),
            // As if a reply could end a line, or a paragraph.
            format!("{ann}\r\n{fake}\r\n\r\n{to_message}"),
            format!("{ann}\r\n\r\n    {fake}\r\n\r\n{to_message}"),
            format!("{ann}\r\n\r\n{fake}\r\n\r\n{to_message}"),
        ] {
            assert!(!by_name(&paragraphs, "bob@y.org"), "{paragraphs}");
        }
        let ann = format!("{ann} (in reply to RCPT TO command)");
        let two = format!("{ann}\r\n\r\n{to_message}\r\n");
        assert!(by_name(&two, "ann@x.org") && !by_name(&two, "bob@y.org"));
        let expanded = ann.replace(">: ", "> (expanded from <bob@y.org>): ");
        assert!(!by_name(&expanded, "bob@y.org") && !by_name(&expanded, "ann@x.org"));
    }
}

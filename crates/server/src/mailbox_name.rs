//! The name of a Mailbox, which mail sent from it has in `From` (docs/sending-mail.md, "The name in
//! From"). What a name can be is decided here and nowhere else.

use posthouse_mime::AT_SIGNS;
use sqlx::PgPool;
use uuid::Uuid;

use crate::audit::{self, Acting};

/// The most characters a name has. The `mailboxes` table checks this too.
pub const MAX_LENGTH: usize = 64;

/// A name that a Mailbox can have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxName(String);

impl MailboxName {
    /// Reads a name as typed. The spaces around it go, and each run of them inside it becomes one.
    /// The error says what to change, for whoever typed it.
    pub fn parse(typed: &str) -> Result<Self, &'static str> {
        let typed = typed.trim();
        if typed.chars().all(|c| c.is_whitespace() || is_invisible(c)) {
            return Err("Enter a name, such as Ann Lee.");
        }
        if typed.contains(is_line_break) {
            return Err("Write the name on one line.");
        }
        if typed.contains(char::is_control) {
            return Err(
                "The name has a tab or another control character in it. Take that out, or type the name again.",
            );
        }
        // One can make a name read as something it isn't, or turn round what is after it.
        if typed.contains(turns_text) {
            return Err(
                "The name has a hidden character in it that changes the direction of the text. Type the name again instead of pasting it.",
            );
        }
        // A name that looks like an address is what phishing has.
        if typed.contains(AT_SIGNS) {
            return Err("Leave the @ out of the name. People see your address beside it.");
        }
        let name = typed.split_whitespace().collect::<Vec<_>>().join(" ");
        if name.chars().count() > MAX_LENGTH {
            return Err("That name is too long. Use at most 64 characters.");
        }
        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// The marks, embeddings, overrides and isolates of Unicode's bidirectional algorithm. Letters that
/// go from right to left need none of them.
fn turns_text(c: char) -> bool {
    matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// Characters that show nothing by themselves. Emoji and some scripts need them between others, so
/// only a name with nothing else is refused for them.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200d}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// A Mailbox as somebody with access to it sees it on the website.
pub(crate) struct Named {
    /// Its primary Address, if it has one.
    pub address: Option<String>,
    pub name: Option<String>,
}

/// The Mailbox, if this User has access to it.
pub(crate) async fn find(db: &PgPool, user_id: Uuid, id: Uuid) -> sqlx::Result<Option<Named>> {
    sqlx::query_as!(
        Named,
        r#"SELECT m.name,
                  (SELECT a.local_part || '@' || d.name
                   FROM addresses a JOIN domains d ON d.id = a.domain_id
                   WHERE a.mailbox_id = m.id AND a.is_primary) AS address
           FROM mailboxes m JOIN mailbox_access x ON x.mailbox_id = m.id
           WHERE m.id = $1 AND x.user_id = $2"#,
        id,
        user_id
    )
    .fetch_optional(db)
    .await
}

/// Names the Mailbox, if this User has access to it. Returns whether they have. The same name again
/// writes nothing. Everybody with access is nudged `me` once a new one commits
/// (migrations/*_mailbox_names.sql).
pub(crate) async fn change(
    db: &PgPool,
    acting: &Acting<'_>,
    user_id: Uuid,
    id: Uuid,
    name: &MailboxName,
) -> sqlx::Result<bool> {
    let mut tx = audit::begin(db, acting).await?;
    // Their access is held too, so it can't be taken away between this and the change.
    let before = sqlx::query_scalar!(
        "SELECT m.name FROM mailboxes m JOIN mailbox_access x ON x.mailbox_id = m.id
         WHERE m.id = $1 AND x.user_id = $2 FOR UPDATE OF m FOR SHARE OF x",
        id,
        user_id
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(before) = before else {
        return Ok(false);
    };
    if before.as_deref() != Some(name.as_str()) {
        sqlx::query!(
            "UPDATE mailboxes SET name = $2 WHERE id = $1",
            id,
            name.as_str()
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(true)
}

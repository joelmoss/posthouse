//! Signing up: someone's name, the Address they want and a password make their
//! User, Workspace, Domain, Mailbox and Address in one go (docs/build-plan.md,
//! step 4).
//!
//! Nothing is sent: the new Address can't receive mail until its MX record
//! points at Posthouse, so the Domain starts Unverified and its TXT record
//! proves ownership later.
//!
//! The domain checks (step 6) come first: Spamhaus's blocklist is looked up
//! before the sign-up's transaction, and a listing refuses it. The sign-up
//! then queues the lookup of its domain's age, a retry of a blocklist
//! lookup that failed, and the Domain's first background Check.

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::audit::{self, Actor};
use crate::checks::dbl::{self, Dbl};
use crate::checks::{checker, rdap, registered_domain};
use crate::jobs;
use crate::mailbox_name::MailboxName;

/// The shortest and longest passwords allowed, in characters.
pub const PASSWORD_LENGTHS: std::ops::RangeInclusive<usize> = 12..=256;

/// The one of our own domains that has mail, added by an operator's command
/// (`own_domain`).
pub const MAIL_DOMAIN: &str = "posthouse.email";

/// The domains that are Posthouse's own, which no one can sign up at.
const OWN_DOMAINS: [&str; 2] = [MAIL_DOMAIN, "posthousemail.net"];

/// An Address someone asked for, lowercased and checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WantedAddress {
    pub local_part: String,
    pub domain: String,
}

/// The longest Address mail can be delivered to, as `users` also checks.
const MAX_ADDRESS_LENGTH: usize = 254;

impl WantedAddress {
    /// Reads the Address someone signs up with, as typed. The error says what
    /// is wrong with it, for the person who typed it.
    pub fn parse(typed: &str) -> Result<Self, &'static str> {
        let address = Self::read(typed)?;
        if OWN_DOMAINS
            .iter()
            .any(|own| address.domain == *own || address.domain.ends_with(&format!(".{own}")))
        {
            return Err("Use an address at your own domain.");
        }
        Ok(address)
    }

    /// Reads an Address at the one of our own domains that has mail, as an
    /// operator typed it.
    pub fn parse_own(typed: &str) -> Result<Self, &'static str> {
        let address = Self::read(typed)?;
        if address.domain != MAIL_DOMAIN {
            return Err("Only an address at posthouse.email can be added this way.");
        }
        Ok(address)
    }

    fn read(typed: &str) -> Result<Self, &'static str> {
        // ASCII only: full lowercasing would turn some other letters, such
        // as the Kelvin sign, into ASCII ones the person never typed.
        let address = typed.trim().to_ascii_lowercase();
        let Some((local_part, domain)) = address.rsplit_once('@') else {
            return Err("Enter the whole address, such as you@example.com.");
        };
        // Mail can't be delivered to a longer one.
        if address.len() > MAX_ADDRESS_LENGTH {
            return Err("That address is too long. Use at most 254 characters.");
        }
        // Mail to joel+anything@ reaches joel@ (docs/adr/0019).
        if local_part.contains('+') {
            return Err(
                "Enter your address without the + and what follows it. Mail to you+anything@ will still reach you.",
            );
        }
        if !is_local_part(local_part) {
            return Err(
                "The part before the @ can use letters, digits, dots, hyphens and underscores, and can't start or end with a dot.",
            );
        }
        if !is_domain(domain) {
            return Err("The part after the @ isn't a domain name, such as example.com.");
        }
        // Such as co.uk or github.io, under which anyone can register a name.
        if registered_domain(domain).is_none() {
            return Err(
                "Anyone can register a name under that domain, so it can't be yours alone. Use an address at your own domain, such as you@example.co.uk.",
            );
        }
        Ok(Self {
            local_part: local_part.to_owned(),
            domain: domain.to_owned(),
        })
    }

    pub fn address(&self) -> String {
        format!("{}@{}", self.local_part, self.domain)
    }
}

fn is_local_part(part: &str) -> bool {
    (1..=64).contains(&part.len())
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && !part.starts_with('.')
        && !part.ends_with('.')
        && !part.contains("..")
}

/// A domain name of two or more labels, in letters, digits and hyphens.
/// International names wait until later.
fn is_domain(domain: &str) -> bool {
    let labels: Vec<&str> = domain.split('.').collect();
    domain.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|label| {
            (1..=63).contains(&label.len())
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
        // A top-level domain is never all digits, so this isn't an IP address.
        && !labels[labels.len() - 1].bytes().all(|b| b.is_ascii_digit())
}

/// Checks a password's length, the only rule (NIST SP 800-63B).
pub fn check_password(password: &str) -> Result<(), &'static str> {
    let length = password.chars().count();
    if length < *PASSWORD_LENGTHS.start() {
        return Err("Use at least 12 characters.");
    }
    if length > *PASSWORD_LENGTHS.end() {
        return Err("Use at most 256 characters.");
    }
    Ok(())
}

/// The labels every Mailbox has (docs/specs/sync-protocol.md, section 3).
const SYSTEM_LABELS: [(&str, &str); 6] = [
    ("Inbox", "inbox"),
    ("Archive", "archive"),
    ("Sent", "sent"),
    ("Drafts", "drafts"),
    ("Junk", "junk"),
    ("Trash", "trash"),
];

/// Why a sign-up can't go ahead.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// The domain is Verified in a Workspace already, so its Addresses are
    /// its owner's to give.
    DomainTaken,
    /// This name, the domain or its registered domain, is on Spamhaus's
    /// domain blocklist as spam, phishing, malware or botnet.
    Blocklisted(String),
}

/// Signs someone up, on the connection's transaction, which acts as their
/// sign-up: the User and everything their sign-up makes. Returns the User.
///
/// The name is their Mailbox's. `dbl` is what the blocklist said about the
/// domain, looked up before the transaction began.
///
/// An Unverified Domain claims nothing, so a sign-up for an address someone
/// else already signed up with replaces their User, and the Workspaces they
/// belong to, while those hold no Domain past Unverified. That way, someone
/// who signs up with another person's address can't keep its real owner out.
pub async fn sign_up(
    conn: &mut PgConnection,
    name: &MailboxName,
    address: &WantedAddress,
    password_hash: &str,
    dbl: &Dbl,
) -> sqlx::Result<Result<Uuid, Refused>> {
    if let Dbl::Listed(listings) = dbl {
        return Ok(Err(Refused::Blocklisted(listings.first.name.clone())));
    }
    let wanted = address.address();
    // Sign-ups for one address take turns, so two can't both replace the
    // same User, or both find no User and collide.
    take_turns(conn, &wanted).await?;
    let verified = sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM domains WHERE name = $1 AND stage <> 'unverified') AS "verified!""#,
        address.domain
    )
    .fetch_one(&mut *conn)
    .await?;
    if verified {
        return Ok(Err(Refused::DomainTaken));
    }
    if let Some(earlier) = find_user(conn, &wanted).await? {
        if earlier.proven {
            return Ok(Err(Refused::DomainTaken));
        }
        if let Err(refused) = replace(conn, earlier.id).await? {
            return Ok(Err(refused));
        }
    }
    let user_id = sqlx::query_scalar!(
        "INSERT INTO users (sign_in_address, password_hash) VALUES ($1, $2) RETURNING id",
        wanted,
        password_hash
    )
    .fetch_one(&mut *conn)
    .await?;
    create_workspace(conn, name, address, user_id, dbl).await?;
    Ok(Ok(user_id))
}

/// Waits for any other transaction that took a turn for this name to end.
pub(crate) async fn take_turns(conn: &mut PgConnection, name: &str) -> sqlx::Result<()> {
    sqlx::query!(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        name
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// A User, as a Sign-in address finds them.
pub(crate) struct FoundUser {
    pub id: Uuid,
    /// Whether they belong to a Workspace with a Domain past Unverified, so
    /// no sign-up can replace them.
    pub proven: bool,
}

pub(crate) async fn find_user(
    conn: &mut PgConnection,
    sign_in_address: &str,
) -> sqlx::Result<Option<FoundUser>> {
    sqlx::query_as!(
        FoundUser,
        r#"SELECT u.id,
                  EXISTS (SELECT 1 FROM workspace_members m
                          JOIN domains d ON d.workspace_id = m.workspace_id
                          WHERE m.user_id = u.id AND d.stage <> 'unverified') AS "proven!"
           FROM users u WHERE u.sign_in_address = $1"#,
        sign_in_address
    )
    .fetch_optional(conn)
    .await
}

/// Deletes a User and every Workspace they belong to, while those have no
/// Domain past Unverified, so hold no mail. If one does, it is refused and
/// deletes nothing.
async fn replace(conn: &mut PgConnection, user_id: Uuid) -> sqlx::Result<Result<(), Refused>> {
    let workspaces = sqlx::query_scalar!(
        "SELECT workspace_id FROM workspace_members WHERE user_id = $1 ORDER BY workspace_id",
        user_id
    )
    .fetch_all(&mut *conn)
    .await?;
    // A Domain may have been verified since the sign-up first looked.
    for &workspace_id in &workspaces {
        if lock_domains(conn, workspace_id).await? == WorkspaceDomains::Proven {
            return Ok(Err(Refused::DomainTaken));
        }
    }
    for workspace_id in workspaces {
        delete_workspace(conn, workspace_id).await?;
    }
    // Their Devices and Website sessions are ended first, so each is
    // recorded; their passkeys go with them.
    audit::end_every_session(conn, &[user_id]).await?;
    sqlx::query!("DELETE FROM users WHERE id = $1", user_id)
        .execute(&mut *conn)
        .await?;
    Ok(Ok(()))
}

/// What a Workspace's Domains say about deleting it.
#[derive(Debug, PartialEq, Eq)]
enum WorkspaceDomains {
    NoDomains,
    Unverified,
    /// One is past Unverified, so the Workspace stays.
    Proven,
}

/// Locks a Workspace's Domains and checks their stage again while they are
/// held. A Check can verify one in the moment after an earlier look, and
/// nothing can verify one while it is locked. They are locked in order of
/// id, so two callers can't each hold one the other is waiting for.
async fn lock_domains(
    conn: &mut PgConnection,
    workspace_id: Uuid,
) -> sqlx::Result<WorkspaceDomains> {
    let proven = sqlx::query_scalar!(
        r#"SELECT stage <> 'unverified' AS "proven!" FROM domains
           WHERE workspace_id = $1 ORDER BY id FOR UPDATE"#,
        workspace_id
    )
    .fetch_all(&mut *conn)
    .await?;
    Ok(if proven.is_empty() {
        WorkspaceDomains::NoDomains
    } else if proven.contains(&true) {
        WorkspaceDomains::Proven
    } else {
        WorkspaceDomains::Unverified
    })
}

/// How long a sign-up's Domain can stay Unverified before the sign-up is
/// deleted.
pub const UNVERIFIED_DAYS: i32 = 14;

/// Deletes the Workspaces whose Domains are all still Unverified 14 days
/// after they were made, and the Users who belong to no Workspace once they
/// go.
pub async fn delete_unverified(db: &PgPool) -> sqlx::Result<()> {
    let workspaces = sqlx::query_scalar!(
        "SELECT w.id FROM workspaces w
         WHERE w.created_at < now() - make_interval(days => $1)
           AND EXISTS (SELECT 1 FROM domains d WHERE d.workspace_id = w.id)
           AND NOT EXISTS (SELECT 1 FROM domains d
                           WHERE d.workspace_id = w.id AND d.stage <> 'unverified')",
        UNVERIFIED_DAYS
    )
    .fetch_all(db)
    .await?;
    for workspace_id in workspaces {
        // One Workspace that can't be deleted now, say because a sign-up is
        // replacing it, mustn't stop the rest of the clean-up.
        if let Err(error) = delete_if_unverified(db, workspace_id).await {
            tracing::warn!(%workspace_id, %error, "couldn't delete an unverified sign-up");
        }
    }
    Ok(())
}

async fn delete_if_unverified(db: &PgPool, workspace_id: Uuid) -> sqlx::Result<()> {
    let mut tx = audit::begin(db, &Actor::CleanUp.into()).await?;
    if lock_domains(&mut tx, workspace_id).await? != WorkspaceDomains::Unverified {
        return Ok(());
    }
    let members = sqlx::query_scalar!(
        "SELECT user_id FROM workspace_members WHERE workspace_id = $1",
        workspace_id
    )
    .fetch_all(&mut *tx)
    .await?;
    delete_workspace(&mut tx, workspace_id).await?;
    let leaving = sqlx::query_scalar!(
        "SELECT u.id FROM users u WHERE u.id = ANY($1)
         AND NOT EXISTS (SELECT 1 FROM workspace_members m WHERE m.user_id = u.id)
         FOR UPDATE",
        &members
    )
    .fetch_all(&mut *tx)
    .await?;
    audit::end_every_session(&mut tx, &leaving).await?;
    sqlx::query!("DELETE FROM users WHERE id = ANY($1)", &leaving)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// Deletes a Workspace and everything it owns: its key, so its stored mail
/// can't be read, its Addresses, Mailboxes and the mail in them, Domains
/// and their Reviews, and memberships. Its Users stay. Deleting the key
/// queues the job that removes its stored mail.
pub(crate) async fn delete_workspace(
    conn: &mut PgConnection,
    workspace_id: Uuid,
) -> sqlx::Result<()> {
    // Its Domains are locked first, as the clean-up locks them, so the two
    // can't each hold rows the other is waiting for.
    sqlx::query!(
        "SELECT id FROM domains WHERE workspace_id = $1 FOR UPDATE",
        workspace_id
    )
    .fetch_all(&mut *conn)
    .await?;
    // Its key first: its stored mail is unreadable from here on.
    sqlx::query!(
        "DELETE FROM workspace_keys WHERE workspace_id = $1",
        workspace_id
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        "DELETE FROM addresses WHERE workspace_id = $1",
        workspace_id
    )
    .execute(&mut *conn)
    .await?;
    // Their labels, messages, threads and access go with them.
    sqlx::query!(
        "DELETE FROM mailboxes WHERE workspace_id = $1",
        workspace_id
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        "DELETE FROM workspace_members WHERE workspace_id = $1",
        workspace_id
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        "DELETE FROM domain_reviews WHERE workspace_id = $1",
        workspace_id
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!("DELETE FROM domains WHERE workspace_id = $1", workspace_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query!("DELETE FROM workspaces WHERE id = $1", workspace_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// A Domain just made, and the code its Ownership record needs.
pub(crate) struct NewDomain {
    pub id: Uuid,
    pub ownership_token: String,
}

/// Creates a Workspace for the User, with the Address, its Domain and its
/// Mailbox, of this name, which they can open, and queues the Domain's
/// checks.
pub(crate) async fn create_workspace(
    conn: &mut PgConnection,
    name: &MailboxName,
    address: &WantedAddress,
    user_id: Uuid,
    dbl: &Dbl,
) -> sqlx::Result<NewDomain> {
    let workspace_id = sqlx::query_scalar!(
        "INSERT INTO workspaces (name) VALUES ($1) RETURNING id",
        address.domain
    )
    .fetch_one(&mut *conn)
    .await?;
    let domain = sqlx::query_as!(
        NewDomain,
        "INSERT INTO domains (workspace_id, name, dbl_clean_at, dbl_checked_at)
         VALUES ($1, $2, CASE WHEN $3 THEN now() END, CASE WHEN $3 THEN now() END)
         RETURNING id, ownership_token",
        workspace_id,
        address.domain,
        dbl.clean_enough()
    )
    .fetch_one(&mut *conn)
    .await?;
    dbl::record(&mut *conn, domain.id, dbl).await?;
    jobs::queue(&mut *conn, rdap::job(domain.id)).await?;
    jobs::queue(&mut *conn, checker::first(domain.id)).await?;
    // Its system labels are its first change, at version 1.
    let mailbox_id = sqlx::query_scalar!(
        "INSERT INTO mailboxes (workspace_id, name, version) VALUES ($1, $2, 1) RETURNING id",
        workspace_id,
        name.as_str()
    )
    .fetch_one(&mut *conn)
    .await?;
    let (names, roles): (Vec<&str>, Vec<&str>) = SYSTEM_LABELS.iter().copied().unzip();
    sqlx::query!(
        "INSERT INTO labels (mailbox_id, version, name, role)
         SELECT $1, 1, name, role FROM unnest($2::text[], $3::text[]) AS l(name, role)",
        mailbox_id,
        &names as &[&str],
        &roles as &[&str]
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        "INSERT INTO addresses (workspace_id, domain_id, mailbox_id, local_part, is_primary)
         VALUES ($1, $2, $3, $4, true)",
        workspace_id,
        domain.id,
        mailbox_id,
        address.local_part
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        "INSERT INTO workspace_members (workspace_id, user_id) VALUES ($1, $2)",
        workspace_id,
        user_id
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        "INSERT INTO mailbox_access (workspace_id, mailbox_id, user_id) VALUES ($1, $2, $3)",
        workspace_id,
        mailbox_id,
        user_id
    )
    .execute(&mut *conn)
    .await?;
    Ok(domain)
}

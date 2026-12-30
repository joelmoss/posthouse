//! Posthouse's own mail at `posthouse.email` (docs/build-plan.md, "Sending
//! setup", step 5). Sign-up refuses our own domains, so an operator's command
//! adds this one, to a User who is here already. It makes a second Workspace
//! for them with sign-up's own code, so everything after it, the Checks, the
//! clean-up and sending, treats it as any other.

use std::fmt;

use sqlx::PgPool;
use uuid::Uuid;

use crate::audit::{self, Actor};
use crate::checks::Checks;
use crate::checks::dbl::{self, Dbl};
use crate::checks::records::Stage;
use crate::mailbox_name::MailboxName;
use crate::sign_up::{self, MAIL_DOMAIN, UNVERIFIED_DAYS, WantedAddress};

/// What `infra/dns/dnsconfig.js` needs to publish the Domain's records. It
/// shows as the entry the private addresses file takes, inside its braces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DnsEntry {
    pub domain_id: Uuid,
    pub ownership_token: String,
}

impl fmt::Display for DnsEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            domain_id,
            ownership_token,
        } = self;
        write!(
            f,
            "  \"{MAIL_DOMAIN}\": {{\n    \"domain_id\": \"{domain_id}\",\n    \
             \"ownership_token\": \"{ownership_token}\"\n  }}"
        )
    }
}

/// The Domain that was added, as the operator is told of it.
#[derive(Debug)]
pub struct Added {
    pub address: String,
    pub name: MailboxName,
    pub sign_in_address: String,
    pub dns: DnsEntry,
}

impl fmt::Display for Added {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} is added with the name \"{}\", in a new Workspace for the User who signs in as \
             {}.\n\n\
             Put this in posthouse-ops' dns/addresses.json, inside its braces, with a comma \
             between it and what is there:\n\n{}\n\n\
             Then run bin/dns --apply. If the Domain isn't Verified within {UNVERIFIED_DAYS} days, \
             the clean-up deletes this Workspace, but not the User or their other Workspaces. \
             It can't send until allow-sending says so.",
            self.address,
            self.name.as_str(),
            self.sign_in_address,
            self.dns
        )
    }
}

/// Why the Domain wasn't added. Nothing changed.
#[derive(Debug)]
pub enum Refused {
    /// What is wrong with the address, or the name.
    Typed(&'static str),
    /// The Domain is here, at this stage.
    AlreadyHere {
        stage: Stage,
        dns: DnsEntry,
    },
    /// This name is on Spamhaus's domain blocklist.
    Blocklisted(String),
    NoSuchUser,
    /// None of the User's Domains is past Unverified, so nobody knows whose
    /// the Sign-in address is, and a sign-up for it would replace the User
    /// and delete this Workspace with them.
    UnprovenUser,
    Failed(sqlx::Error),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Typed(problem) => f.write_str(problem),
            Self::AlreadyHere { stage, dns } => write!(
                f,
                "{MAIL_DOMAIN} is here already, and is {}, so nothing changed. \
                 Its entry in dns/addresses.json is:\n\n{dns}",
                stage.name()
            ),
            Self::Blocklisted(name) => write!(
                f,
                "nothing changed: {name} is on Spamhaus's domain blocklist. \
                 See https://check.spamhaus.org/"
            ),
            Self::NoSuchUser => f.write_str("nothing changed: no User has that Sign-in address"),
            Self::UnprovenUser => f.write_str(
                "nothing changed: that User has no Domain past Unverified, so anyone could have \
                 signed up with their address",
            ),
            Self::Failed(error) => write!(f, "nothing changed: {error}"),
        }
    }
}

impl std::error::Error for Refused {}

impl From<sqlx::Error> for Refused {
    fn from(error: sqlx::Error) -> Self {
        Self::Failed(error)
    }
}

/// Adds our own Domain, with this Address and a Mailbox of this name, in a new
/// Workspace for the User with this Sign-in address, for this reason. The User
/// doesn't change.
pub async fn add(
    db: &PgPool,
    checks: &Checks,
    address: &str,
    sign_in_address: &str,
    name: &str,
    reason: &str,
) -> Result<Added, Refused> {
    let address = WantedAddress::parse_own(address).map_err(Refused::Typed)?;
    let name = MailboxName::parse(name).map_err(Refused::Typed)?;
    let sign_in_address = sign_in_address.trim().to_ascii_lowercase();
    // Before the transaction, as in a sign-up, so a slow lookup holds no lock.
    let dbl = dbl::look_up(checks, &address.domain).await;

    let mut tx = audit::begin(db, &Actor::Operator(reason.to_owned()).into()).await?;
    // Two commands at once take turns, so the second finds the first's Domain.
    sign_up::take_turns(&mut tx, &address.domain).await?;
    let here = sqlx::query!(
        "SELECT id, ownership_token, stage FROM domains WHERE name = $1
         ORDER BY stage = 'unverified' LIMIT 1",
        address.domain
    )
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(here) = here {
        let stage = Stage::parse(&here.stage)
            .ok_or_else(|| sqlx::Error::Protocol(format!("unknown Domain stage {}", here.stage)))?;
        let dns = DnsEntry {
            domain_id: here.id,
            ownership_token: here.ownership_token,
        };
        return Err(Refused::AlreadyHere { stage, dns });
    }
    if let Dbl::Listed(listings) = dbl {
        return Err(Refused::Blocklisted(listings.first.name));
    }
    let user = sign_up::find_user(&mut tx, &sign_in_address)
        .await?
        .ok_or(Refused::NoSuchUser)?;
    if !user.proven {
        return Err(Refused::UnprovenUser);
    }
    let made = sign_up::create_workspace(&mut tx, &name, &address, user.id, &dbl).await?;
    tx.commit().await?;
    Ok(Added {
        address: address.address(),
        name,
        sign_in_address,
        dns: DnsEntry {
            domain_id: made.id,
            ownership_token: made.ownership_token,
        },
    })
}

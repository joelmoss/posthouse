//! What every request handler shares, and the settings it is built from.

use crate::auth::limits::{Limiter, Limits};
use crate::checks::checker::Nameservers;
use crate::checks::{Checks, dns, rdap};
use crate::daily_limit::DailyLimits;
use crate::dkim::cloudflare::{self, Cloudflare};
use crate::dkim::{Dkim, MasterKey};
use crate::storage::Storage;
use crate::storage::blobs::{S3, S3Settings};
use crate::storage::partials::{Limits as PartialLimits, Partials};
use crate::uploads::Finishing;
use sqlx::PgPool;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::watch;
use url::Url;
use webauthn_rs::prelude::{Webauthn, WebauthnBuilder};

/// Where Spamhaus's blocklist is looked up.
#[derive(Clone, PartialEq, Eq)]
pub enum DblSource {
    /// Spamhaus's Data Query Service, with this key, through the server's
    /// own resolver.
    Spamhaus { key: String },
    /// A DNS server serving a fake blocklist at [`LOCAL_DBL_ZONE`], such as
    /// the local stack's CoreDNS.
    Local(SocketAddr),
}

/// Never shows the key, which is a secret.
impl std::fmt::Debug for DblSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spamhaus { .. } => f.write_str("Spamhaus { key: [secret] }"),
            Self::Local(server) => f.debug_tuple("Local").field(server).finish(),
        }
    }
}

/// The zone the local stack's fake blocklist is served at.
pub const LOCAL_DBL_ZONE: &str = "dbl.posthouse.test";

/// Where domains' ages are looked up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RdapSource {
    /// The registries, through IANA's list.
    Registries,
    /// The stand-in, with its test names (`checks::rdap::StandIn`).
    StandIn,
}

/// Where DKIM keys are published.
#[derive(Clone, PartialEq, Eq)]
pub enum DkimPublishing {
    /// Cloudflare's API, editing this zone with this token.
    Cloudflare { token: String, zone_id: String },
    /// Only logged, on the local stack.
    Log,
}

/// Never shows the token, which is a secret.
impl std::fmt::Debug for DkimPublishing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cloudflare { zone_id, .. } => {
                write!(f, "Cloudflare {{ token: [secret], zone_id: {zone_id:?} }}")
            }
            Self::Log => f.write_str("Log"),
        }
    }
}

/// Settings that differ between the local stack and production.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The passkey domain: `posthouse.email` in production.
    pub rp_id: String,
    /// The website's own address, which passkeys made in a browser carry.
    pub origin: Url,
    /// How many failed sign-ins are allowed before the server makes callers wait.
    pub limits: Limits,
    pub dbl: DblSource,
    pub rdap: RdapSource,
    /// A DNS server every Check of a Domain's records asks, in place of the
    /// domain's own nameservers, such as the local stack's CoreDNS.
    pub checker_dns: Option<SocketAddr>,
    /// What DKIM private keys and Workspace keys are encrypted with.
    pub master_key: MasterKey,
    pub dkim: DkimPublishing,
    /// Where stored mail lives.
    pub s3: S3Settings,
    /// How many recipients a Workspace can send to in a day.
    pub daily_limits: DailyLimits,
    /// The folder on this machine that holds unfinished uploads (docs/adr/0039). Only `serve` needs
    /// it.
    pub uploads_folder: Option<PathBuf>,
}

impl Default for Settings {
    /// The local stack, behind the Mac's Caddy at `posthouse.localhost`.
    fn default() -> Self {
        Self {
            rp_id: "posthouse.localhost".into(),
            origin: Url::parse("https://posthouse.localhost").expect("a valid URL"),
            limits: Limits::default(),
            dbl: DblSource::Local(SocketAddr::from(([127, 0, 0, 1], 5354))),
            rdap: RdapSource::StandIn,
            checker_dns: Some(SocketAddr::from(([127, 0, 0, 1], 5354))),
            master_key: MasterKey::local(),
            dkim: DkimPublishing::Log,
            s3: S3Settings::local(),
            daily_limits: DailyLimits::LOCAL,
            uploads_folder: Some(std::env::temp_dir().join("posthouse-uploads")),
        }
    }
}

impl Settings {
    /// `POSTHOUSE_RP_ID`, `POSTHOUSE_ORIGIN`, and the failed sign-ins allowed
    /// in 15 minutes, `POSTHOUSE_GUESSES_PER_SIGN_IN_ADDRESS` and
    /// `POSTHOUSE_GUESSES_PER_IP`. Each falls back to the local stack's value.
    ///
    /// The domain checks don't: Checks ask each domain's own nameservers
    /// unless `POSTHOUSE_CHECKER_DNS` names a DNS server to ask instead, and
    /// the blocklist is Spamhaus's, which needs
    /// `POSTHOUSE_DQS_KEY`, unless `POSTHOUSE_DBL_SERVER` names a DNS server
    /// with a fake one, and ages come from the registries unless
    /// `POSTHOUSE_RDAP` is `stand-in`. So a server missing its key refuses
    /// to start, rather than sign anyone up unchecked.
    ///
    /// Nor do DKIM keys: they need `POSTHOUSE_MASTER_KEY`, and are published
    /// through Cloudflare, with `POSTHOUSE_CLOUDFLARE_TOKEN` and
    /// `POSTHOUSE_CLOUDFLARE_ZONE_ID`, unless `POSTHOUSE_DKIM_PUBLISH` is
    /// `log`, the local stack's.
    ///
    /// Nor does object storage: stored mail needs `POSTHOUSE_S3_ENDPOINT`,
    /// `POSTHOUSE_S3_REGION`, `POSTHOUSE_S3_BUCKET`,
    /// `POSTHOUSE_S3_ACCESS_KEY` and `POSTHOUSE_S3_SECRET_KEY`.
    ///
    /// Nor do the daily limits, `POSTHOUSE_INITIAL_DAILY_LIMIT` and
    /// `POSTHOUSE_DAILY_LIMIT`.
    ///
    /// `serve` needs `POSTHOUSE_UPLOADS_FOLDER` too, the folder for unfinished
    /// uploads ([`AppState::new`]). Other commands pass over it.
    pub fn from_env() -> Result<Self, Box<dyn std::error::Error>> {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    /// As [`Settings::from_env`], reading each variable through `var`.
    pub fn from_vars(
        var: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let dbl = match (var("POSTHOUSE_DBL_SERVER"), var("POSTHOUSE_DQS_KEY")) {
            // Both is a mistake that would turn Spamhaus off unseen.
            (Some(_), Some(_)) => {
                return Err("Both POSTHOUSE_DBL_SERVER and POSTHOUSE_DQS_KEY are set. Set POSTHOUSE_DQS_KEY alone for Spamhaus, or POSTHOUSE_DBL_SERVER alone for a local stand-in.".into());
            }
            (Some(server), None) => DblSource::Local(address("POSTHOUSE_DBL_SERVER", &server)?),
            (None, Some(key)) if !key.trim().is_empty() => DblSource::Spamhaus {
                key: key.trim().to_owned(),
            },
            (None, _) => {
                return Err("POSTHOUSE_DQS_KEY is not set, so sign-ups can't be checked against Spamhaus's domain blocklist. Set it, or POSTHOUSE_DBL_SERVER for a local stand-in.".into());
            }
        };
        let rdap = match var("POSTHOUSE_RDAP").as_deref() {
            None | Some("registries") => RdapSource::Registries,
            Some("stand-in") => RdapSource::StandIn,
            Some(other) => {
                return Err(
                    format!("POSTHOUSE_RDAP is {other:?}: use registries or stand-in").into(),
                );
            }
        };
        let checker_dns = var("POSTHOUSE_CHECKER_DNS")
            .map(|server| address("POSTHOUSE_CHECKER_DNS", &server))
            .transpose()?;
        let master_key = match var("POSTHOUSE_MASTER_KEY") {
            Some(value) => MasterKey::parse(&value)?,
            None => {
                return Err("POSTHOUSE_MASTER_KEY is not set, so DKIM and Workspace keys can't be encrypted. Set it to <version>:<base64 of 32 random bytes>.".into());
            }
        };
        let dkim = dkim_publishing(&var)?;
        let s3 = s3(&var)?;
        let daily_limits = daily_limits(&var)?;
        let mut settings = Self {
            dbl,
            rdap,
            checker_dns,
            master_key,
            dkim,
            s3,
            daily_limits,
            uploads_folder: var("POSTHOUSE_UPLOADS_FOLDER").map(PathBuf::from),
            ..Self::default()
        };
        match var("POSTHOUSE_RP_ID") {
            Some(rp_id) => settings.rp_id = rp_id,
            None => tracing::warn!(
                "POSTHOUSE_RP_ID is not set: using {}, so passkeys only work locally",
                settings.rp_id
            ),
        }
        match var("POSTHOUSE_ORIGIN") {
            Some(origin) => settings.origin = Url::parse(&origin)?,
            None => tracing::warn!(
                "POSTHOUSE_ORIGIN is not set: using {}, so passkeys only work locally",
                settings.origin
            ),
        }
        if let Some(count) = var("POSTHOUSE_GUESSES_PER_SIGN_IN_ADDRESS") {
            settings.limits.per_sign_in_address = count.parse()?;
        }
        if let Some(count) = var("POSTHOUSE_GUESSES_PER_IP") {
            settings.limits.per_ip = count.parse()?;
        }
        Ok(settings)
    }

    /// Stored mail, where these settings say it lives.
    pub fn storage(&self) -> Result<Storage, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Storage {
            blobs: Arc::new(S3::new(&self.s3)?),
            master_key: self.master_key.clone(),
        })
    }
}

/// Where DKIM keys are published: Cloudflare, which needs its token and
/// zone, or the log, never both.
fn dkim_publishing(
    var: &impl Fn(&str) -> Option<String>,
) -> Result<DkimPublishing, Box<dyn std::error::Error>> {
    let set = |name: &str| var(name).filter(|value| !value.trim().is_empty());
    let token = set("POSTHOUSE_CLOUDFLARE_TOKEN");
    let zone_id = set("POSTHOUSE_CLOUDFLARE_ZONE_ID");
    let publish = set("POSTHOUSE_DKIM_PUBLISH").map(|value| value.trim().to_owned());
    match (publish.as_deref(), token, zone_id) {
        (Some("log"), None, None) => Ok(DkimPublishing::Log),
        (Some("log"), _, _) => Err("Both POSTHOUSE_DKIM_PUBLISH=log and Cloudflare's settings are set. Set POSTHOUSE_CLOUDFLARE_TOKEN and POSTHOUSE_CLOUDFLARE_ZONE_ID alone to publish DKIM keys, or POSTHOUSE_DKIM_PUBLISH=log alone to only log them.".into()),
        (Some(other), _, _) => {
            Err(format!("POSTHOUSE_DKIM_PUBLISH is {other:?}: use log, or leave it unset to publish through Cloudflare").into())
        }
        (None, Some(token), Some(zone_id)) => Ok(DkimPublishing::Cloudflare {
            token: token.trim().to_owned(),
            zone_id: zone_id.trim().to_owned(),
        }),
        (None, _, _) => Err("POSTHOUSE_CLOUDFLARE_TOKEN and POSTHOUSE_CLOUDFLARE_ZONE_ID are not both set, so DKIM keys can't be published. Set them, or POSTHOUSE_DKIM_PUBLISH=log for the local stack.".into()),
    }
}

/// Where stored mail lives: every one of the object storage's settings is
/// needed.
fn s3(var: &impl Fn(&str) -> Option<String>) -> Result<S3Settings, Box<dyn std::error::Error>> {
    let names = [
        "POSTHOUSE_S3_ENDPOINT",
        "POSTHOUSE_S3_REGION",
        "POSTHOUSE_S3_BUCKET",
        "POSTHOUSE_S3_ACCESS_KEY",
        "POSTHOUSE_S3_SECRET_KEY",
    ];
    let values: Vec<String> = names
        .iter()
        .map(|name| {
            var(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .collect::<Option<_>>()
        .ok_or_else(|| {
            format!(
                "Object storage isn't set up, so mail can't be stored. Set all of {}.",
                names.join(", ")
            )
        })?;
    let [endpoint, region, bucket, access_key, secret_key] =
        <[String; 5]>::try_from(values).expect("five settings");
    Url::parse(&endpoint).map_err(|_| format!("POSTHOUSE_S3_ENDPOINT is {endpoint:?}: give a URL, such as https://fsn1.your-objectstorage.com"))?;
    Ok(S3Settings {
        endpoint,
        region,
        bucket,
        access_key,
        secret_key,
    })
}

/// How many recipients a Workspace can send to in a day, in its first 14 days
/// of sending and after them. Both are needed.
fn daily_limits(
    var: &impl Fn(&str) -> Option<String>,
) -> Result<DailyLimits, Box<dyn std::error::Error>> {
    let limit = |name: &str| {
        let value = var(name).unwrap_or_default();
        let value = value.trim();
        if value.is_empty() {
            return Err(format!(
                "{name} is not set, so how much a Workspace can send isn't limited. Set it to a number of recipients a day."
            ));
        }
        value.parse::<NonZeroU32>().map_err(|_| {
            format!("{name} is {value:?}: give a whole number of recipients a day, 1 or more")
        })
    };
    let new = limit("POSTHOUSE_INITIAL_DAILY_LIMIT")?;
    let normal = limit("POSTHOUSE_DAILY_LIMIT")?;
    if new > normal {
        return Err(format!("POSTHOUSE_INITIAL_DAILY_LIMIT is {new}, more than POSTHOUSE_DAILY_LIMIT, {normal}. A Workspace's limit rises after its first 14 days of sending.").into());
    }
    Ok(DailyLimits { new, normal })
}

/// A setting's DNS server address, such as `127.0.0.1:5354`.
fn address(variable: &str, value: &str) -> Result<SocketAddr, Box<dyn std::error::Error>> {
    value.parse().map_err(|_| {
        format!("{variable} is {value:?}: give an address and port, such as 127.0.0.1:5354").into()
    })
}

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    /// Signed in as `posthouse_audit_prune`, the only role that may add and
    /// drop the audit trail's month partitions. The same as `db` on the local
    /// stack, whose role is a superuser.
    pub audit_db: PgPool,
    pub webauthn: Arc<Webauthn>,
    pub limiter: Arc<Limiter>,
    /// The website's origin, such as `https://posthouse.email`, which its own
    /// pages send with every post.
    pub website_origin: Arc<str>,
    /// What the domain checks look things up through.
    pub checks: Checks,
    /// Stored mail.
    pub storage: Storage,
    /// How many recipients a Workspace can send to in a day.
    pub daily_limits: DailyLimits,
    /// What there is of uploads that aren't finished.
    pub partials: Partials,
    /// How many whole messages uploads and Actions may have in memory at once.
    pub finishing: Finishing,
    /// Turns true as the server stops, and uploads under way then end. Nothing
    /// ever stops it unless `main` puts its own here.
    pub stopping: watch::Receiver<bool>,
    /// The open live connections.
    pub live: Arc<crate::live::Live>,
}

impl AppState {
    pub fn new(
        db: PgPool,
        settings: Settings,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        crate::auth::password::prepare();
        let checks = checks(&settings)?;
        let storage = settings.storage()?;
        let uploads_folder = settings
            .uploads_folder
            .as_deref()
            .filter(|folder| folder.is_absolute())
            .ok_or("POSTHOUSE_UPLOADS_FOLDER isn't set to a full path, so uploads can't be taken. Set it to a folder of the server's own, such as /var/cache/posthouse.")?;
        let partials = Partials::open(uploads_folder, PartialLimits::default())
            .map_err(|error| format!("couldn't make the folder for unfinished uploads: {error}"))?;
        let webauthn = WebauthnBuilder::new(&settings.rp_id, &settings.origin)?
            .rp_name("Posthouse")
            .build()?;
        Ok(Self {
            audit_db: db.clone(),
            db,
            webauthn: Arc::new(webauthn),
            limiter: Arc::new(Limiter::new(settings.limits)),
            website_origin: settings.origin.origin().ascii_serialization().into(),
            storage,
            daily_limits: settings.daily_limits,
            partials,
            finishing: Finishing::default(),
            stopping: watch::channel(false).1,
            checks,
            live: Arc::default(),
        })
    }
}

/// What the domain checks look things up through, as these settings say.
pub(crate) fn checks(
    settings: &Settings,
) -> Result<Checks, Box<dyn std::error::Error + Send + Sync>> {
    let (dns, dbl_zone): (Arc<dyn crate::checks::Dns>, String) = match &settings.dbl {
        DblSource::Spamhaus { key } => (
            Arc::new(dns::Resolved::system()?),
            format!("{key}.dbl.dq.spamhaus.net"),
        ),
        DblSource::Local(server) => (Arc::new(dns::Resolved::at(*server)?), LOCAL_DBL_ZONE.into()),
    };
    let rdap: Arc<dyn crate::checks::Rdap> = match settings.rdap {
        RdapSource::Registries => Arc::new(rdap::Registries::new(
            Url::parse(rdap::IANA_BOOTSTRAP).expect("a valid URL"),
        )?),
        RdapSource::StandIn => Arc::new(rdap::StandIn),
    };
    let (records, nameservers): (Arc<dyn crate::checks::RecordDns>, _) = match settings.checker_dns
    {
        Some(server) => (
            Arc::new(dns::Resolved::at(server)?),
            Nameservers::Pinned(server),
        ),
        None => (Arc::new(dns::Resolved::system()?), Nameservers::Own),
    };
    let publisher: Arc<dyn crate::dkim::Publisher> = match &settings.dkim {
        DkimPublishing::Cloudflare { token, zone_id } => Arc::new(Cloudflare::new(
            Url::parse(cloudflare::API).expect("a valid URL"),
            token.clone(),
            zone_id.clone(),
        )?),
        DkimPublishing::Log => Arc::new(crate::dkim::Logged),
    };
    Ok(Checks {
        dns,
        dbl_zone: dbl_zone.into(),
        rdap,
        records,
        nameservers,
        dkim: Dkim {
            publisher,
            master_key: settings.master_key.clone(),
        },
    })
}

//! Signing a message on its way out (docs/sending-mail.md), with its
//! Domain's `ph1` key. Whoever gets it can then tell that the Domain sent
//! it, and that nothing signed has changed since.
//!
//! The signature is made by `mail-auth`, over AWS-LC, whose signing takes
//! the same time whatever the key.

use mail_auth::crypto::{RsaKey, Sha256};
use mail_auth::dkim::DkimSigner;
use mail_auth::headers::HeaderWriter;
use mail_auth::signer::Ready;
use rustls_pki_types::PrivateKeyDer;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{MasterKey, SELECTORS, private_key};
use crate::deliver::ID_HEADER;
use crate::jobs;

/// The selector whose key signs.
pub const SIGNING: &str = SELECTORS[0];

/// The headers a signature covers: what a reader sees, what a thread is made
/// from, and how the body is read. Those Postfix or a receiving server adds
/// or takes out, such as `Received`, aren't among them.
const SIGNED: [&str; 13] = [
    "From",
    "Sender",
    "Reply-To",
    "To",
    "Cc",
    "Subject",
    "Date",
    "Message-ID",
    "In-Reply-To",
    "References",
    "MIME-Version",
    "Content-Type",
    "Content-Transfer-Encoding",
];

/// Signs messages as one Domain.
pub struct Signer {
    /// The public half of the key it signs with, which says whether that is
    /// still the Domain's key.
    pub public_key: String,
    signer: DkimSigner<RsaKey<Sha256>, Ready>,
}

impl Signer {
    /// With the Workspace's Domain's key, or nothing if it has none. A key is
    /// stored only once it is published, so one that is here is published.
    pub async fn of(
        conn: &mut PgConnection,
        master: &MasterKey,
        workspace_id: Uuid,
        domain: &str,
    ) -> Result<Option<Self>, jobs::Error> {
        let domain_id = sqlx::query_scalar!(
            "SELECT id FROM domains WHERE workspace_id = $1 AND name = $2",
            workspace_id,
            domain
        )
        .fetch_optional(&mut *conn)
        .await?;
        let Some(domain_id) = domain_id else {
            return Ok(None);
        };
        let Some(key) = private_key(conn, master, domain_id, SIGNING).await? else {
            return Ok(None);
        };
        let private = RsaKey::from_key_der(PrivateKeyDer::Pkcs8(key.pkcs8.into()))?;
        Ok(Some(Self {
            public_key: key.public_key,
            // Each name is given twice. The second stands for one more than
            // the message has, so nobody can add another `Subject`, say, and
            // have the signature still hold (RFC 6376, section 8.15).
            signer: DkimSigner::from_key(private)
                .domain(domain)
                .selector(SIGNING)
                .headers(
                    SIGNED
                        .into_iter()
                        .chain([ID_HEADER])
                        .cycle()
                        .take(2 * (SIGNED.len() + 1)),
                ),
        }))
    }

    /// The `DKIM-Signature` header for this message, which must be as it will
    /// be sent: every line ends in CRLF, the last one too.
    pub fn sign(&self, message: &[u8]) -> Result<String, jobs::Error> {
        Ok(self.signer.sign(message)?.to_header())
    }
}

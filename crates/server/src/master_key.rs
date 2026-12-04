//! The master key, which the secrets the server keeps in Postgres are
//! encrypted under: DKIM private keys (docs/build-plan.md, step 6) and
//! Workspace keys (docs/adr/0018).

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use std::fmt;

/// The master key that secrets are encrypted with, and its version, kept
/// with each secret so the master key can be rotated later. It
/// reaches the server as `POSTHOUSE_MASTER_KEY`, `<version>:<base64 of 32
/// bytes>`, from Secret Manager (docs/adr/0005).
#[derive(Clone)]
pub struct MasterKey {
    version: i32,
    key: [u8; 32],
}

/// Never shows the key.
impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "MasterKey {{ version: {}, key: [secret] }}",
            self.version
        )
    }
}

/// The local stack's master key, which `bin/dev serve` also sets: version
/// 1, and no secret.
pub const LOCAL_MASTER_KEY: &str = "1:cG9zdGhvdXNlLWxvY2FsLW1hc3Rlci1rZXktMDAwMDE=";

impl MasterKey {
    /// The local stack's, and the tests'.
    pub fn local() -> Self {
        Self::parse(LOCAL_MASTER_KEY).expect("a valid local master key")
    }

    /// `<version>:<base64 of 32 bytes>`, such as `1:…`.
    pub fn parse(value: &str) -> Result<Self, String> {
        let shape = "give <version>:<base64 of 32 random bytes>, such as 1:…";
        let (version, key) = value
            .trim()
            .split_once(':')
            .ok_or_else(|| format!("POSTHOUSE_MASTER_KEY isn't in the right form: {shape}"))?;
        let version: i32 = version
            .parse()
            .ok()
            .filter(|version| *version > 0)
            .ok_or_else(|| {
                format!("POSTHOUSE_MASTER_KEY's version isn't a whole number above 0: {shape}")
            })?;
        let key: [u8; 32] = STANDARD
            .decode(key)
            .ok()
            .and_then(|key| key.try_into().ok())
            .ok_or_else(|| {
                format!("POSTHOUSE_MASTER_KEY's key isn't 32 bytes in base64: {shape}")
            })?;
        Ok(Self { version, key })
    }

    pub fn version(&self) -> i32 {
        self.version
    }

    fn cipher(&self) -> Aes256Gcm {
        Aes256Gcm::new_from_slice(&self.key).expect("a 32-byte key")
    }

    /// Encrypts `secret`, binding `bound` to it: the ciphertext and nonce.
    pub(crate) fn seal(&self, secret: &[u8], bound: &[u8]) -> (Vec<u8>, [u8; 12]) {
        let mut nonce = [0u8; 12];
        getrandom::fill(&mut nonce).expect("the operating system's random source");
        let sealed = self
            .cipher()
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: secret,
                    aad: bound,
                },
            )
            .expect("AES-GCM encrypts any key's length");
        (sealed, nonce)
    }

    /// Decrypts what [`MasterKey::seal`] encrypted with the same `bound`.
    pub(crate) fn open(
        &self,
        sealed: &[u8],
        nonce: &[u8],
        bound: &[u8],
    ) -> Result<Vec<u8>, String> {
        let nonce: [u8; 12] = nonce
            .try_into()
            .map_err(|_| "a nonce isn't 12 bytes".to_owned())?;
        self.cipher()
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: sealed,
                    aad: bound,
                },
            )
            .map_err(|_| "a secret didn't decrypt under the master key".to_owned())
    }
}

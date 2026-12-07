//! Encryption at rest for secrets the portal has to store in a usable form
//! (a Discord webhook URL is itself the credential, so it cannot be hashed).
//!
//! AES-256-GCM with a key from `PORTAL_SECRETS_KEY` (32 bytes, base64). A
//! sealed value is `version (1 byte) || nonce (12) || ciphertext || tag`.
//! Each value is bound to its row through the associated data, so a sealed
//! value copied into another row does not open.
//!
//! Without a key the portal stores such secrets in plaintext, as it did
//! before (development, tests). Losing the key makes stored values
//! unreadable: organisers have to paste their webhooks again.

use base64::Engine as _;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};

/// Environment variable holding the key.
pub const SECRETS_KEY_ENV: &str = "PORTAL_SECRETS_KEY";

const VERSION: u8 = 1;

/// Seals and opens secrets with one key.
pub struct SecretBox {
    key: LessSafeKey,
    rng: SystemRandom,
}

impl std::fmt::Debug for SecretBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretBox(..)")
    }
}

impl SecretBox {
    /// A box over a base64-encoded 32-byte key.
    ///
    /// # Errors
    ///
    /// When the value is not base64 or not 32 bytes long. The message never
    /// contains the value.
    pub fn from_base64(encoded: &str) -> Result<Self, String> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .map_err(|_| format!("{SECRETS_KEY_ENV} is not valid base64"))?;
        if bytes.len() != 32 {
            return Err(format!(
                "{SECRETS_KEY_ENV} must decode to 32 bytes (openssl rand -base64 32), got {}",
                bytes.len()
            ));
        }
        let key = UnboundKey::new(&AES_256_GCM, &bytes)
            .map_err(|_| format!("{SECRETS_KEY_ENV} is not a usable AES-256 key"))?;
        Ok(Self {
            key: LessSafeKey::new(key),
            rng: SystemRandom::new(),
        })
    }

    /// The box configured by `PORTAL_SECRETS_KEY`, or `None` when it is
    /// unset or empty.
    ///
    /// # Errors
    ///
    /// When it is set but unusable.
    pub fn from_env() -> Result<Option<Self>, String> {
        match std::env::var(SECRETS_KEY_ENV) {
            Ok(v) if !v.trim().is_empty() => Self::from_base64(&v).map(Some),
            _ => Ok(None),
        }
    }

    /// Encrypt `plaintext`, bound to `context` (e.g. the row it is stored in).
    ///
    /// # Panics
    ///
    /// Never in practice: only if the system random source fails.
    #[must_use]
    pub fn seal(&self, plaintext: &str, context: &str) -> Vec<u8> {
        let mut nonce = [0u8; NONCE_LEN];
        self.rng
            .fill(&mut nonce)
            .expect("the system random source failed");
        let mut buf = plaintext.as_bytes().to_vec();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(context.as_bytes()),
                &mut buf,
            )
            .expect("AES-GCM sealing cannot fail for in-memory buffers");
        let mut out = Vec::with_capacity(1 + NONCE_LEN + buf.len());
        out.push(VERSION);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&buf);
        out
    }

    /// Decrypt a value from [`seal`](Self::seal) with the same `context`.
    /// `None` when it was sealed with another key or context, or is damaged.
    #[must_use]
    pub fn open(&self, sealed: &[u8], context: &str) -> Option<String> {
        let (&version, rest) = sealed.split_first()?;
        if version != VERSION || rest.len() < NONCE_LEN {
            return None;
        }
        let (nonce, ct) = rest.split_at(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let mut buf = ct.to_vec();
        let plain = self
            .key
            .open_in_place(nonce, Aad::from(context.as_bytes()), &mut buf)
            .ok()?;
        String::from_utf8(plain.to_vec()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::SecretBox;

    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const OTHER: &str = "HwECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

    #[test]
    fn round_trips_and_binds_to_context() {
        let sb = SecretBox::from_base64(KEY).unwrap();
        let sealed = sb.seal("https://discord.com/api/webhooks/1/tok", "row-a");
        assert!(
            !String::from_utf8_lossy(&sealed).contains("discord.com"),
            "ciphertext leaks the plaintext"
        );
        assert_eq!(
            sb.open(&sealed, "row-a").as_deref(),
            Some("https://discord.com/api/webhooks/1/tok")
        );
        assert_eq!(sb.open(&sealed, "row-b"), None, "moved to another row");
        // A fresh nonce every time.
        assert_ne!(
            sealed,
            sb.seal("https://discord.com/api/webhooks/1/tok", "row-a")
        );
    }

    #[test]
    fn another_key_or_damage_does_not_open() {
        let sb = SecretBox::from_base64(KEY).unwrap();
        let sealed = sb.seal("secret", "ctx");
        assert_eq!(
            SecretBox::from_base64(OTHER).unwrap().open(&sealed, "ctx"),
            None
        );
        let mut damaged = sealed;
        *damaged.last_mut().unwrap() ^= 1;
        assert_eq!(sb.open(&damaged, "ctx"), None);
        assert_eq!(sb.open(&[], "ctx"), None);
        assert_eq!(sb.open(&[9, 1, 2], "ctx"), None);
    }

    #[test]
    fn rejects_bad_keys_without_echoing_them() {
        let err = SecretBox::from_base64("not base64!!").unwrap_err();
        assert!(!err.contains("not base64!!"));
        assert!(SecretBox::from_base64("AAAA").is_err());
    }
}

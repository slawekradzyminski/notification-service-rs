//! Signing secrets (`whsec_` plus 32 random bytes, base64url) and their encryption at rest.
//!
//! The format is Spring Security's `Encryptors.delux(password, salt)`, so rows written by the Java
//! service decrypt here and the other way round: a 256-bit AES key derived with
//! PBKDF2-HMAC-SHA1 (1024 iterations) from the password and the hex-decoded salt, AES-GCM with a
//! random 16-byte nonce and a 128-bit tag, stored as lower-case hex of `nonce || ciphertext+tag`.

use aes_gcm::aead::consts::U16;
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::aes::Aes256;
use aes_gcm::{AesGcm, Nonce};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngExt;

pub const PREFIX: &str = "whsec_";
const SECRET_BYTES: usize = 32;
const NONCE_BYTES: usize = 16;
const ITERATIONS: u32 = 1024;

type Cipher = AesGcm<Aes256, U16>;

/// A misconfigured encryption key, or a stored secret that does not decrypt with it.
#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("WEBHOOKS_SECRET_ENCRYPTION_PASSWORD must be configured")]
    MissingPassword,
    #[error("WEBHOOKS_SECRET_ENCRYPTION_SALT must be at least 8 bytes in hexadecimal")]
    InvalidSalt,
    #[error("the derived key does not fit AES-256")]
    InvalidKey,
    #[error("stored secret is not hex")]
    NotHex(#[source] hex::FromHexError),
    #[error("stored secret is too short")]
    TooShort,
    #[error("bad nonce")]
    BadNonce,
    #[error("Unable to decrypt the stored secret (wrong key?)")]
    Decrypt,
    #[error("stored secret is not UTF-8")]
    NotUtf8(#[source] std::string::FromUtf8Error),
}

pub struct Secrets {
    cipher: Cipher,
}

impl Secrets {
    /// # Errors
    ///
    /// A blank password, or a salt that is not at least 8 bytes of hex.
    pub fn new(password: &str, salt: &str) -> Result<Self, SecretError> {
        if password.trim().is_empty() {
            return Err(SecretError::MissingPassword);
        }
        let salt_ok = salt.len() >= 16
            && salt.len().is_multiple_of(2)
            && salt.bytes().all(|b| b.is_ascii_hexdigit());
        let salt_bytes = hex::decode(salt)
            .ok()
            .filter(|_| salt_ok)
            .ok_or(SecretError::InvalidSalt)?;
        let mut key = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), &salt_bytes, ITERATIONS, &mut key);
        let cipher = Cipher::new_from_slice(&key).map_err(|_| SecretError::InvalidKey)?;
        Ok(Self { cipher })
    }

    pub fn generate(&self) -> String {
        format!("{PREFIX}{}", random_token(SECRET_BYTES))
    }

    /// The encrypted form stored in `webhook_subscriptions.secret`.
    pub fn protect(&self, secret: &str) -> String {
        let nonce_bytes: [u8; NONCE_BYTES] = rand::rng().random();
        let nonce = Nonce::<U16>::from(nonce_bytes);
        let encrypted = self
            .cipher
            .encrypt(&nonce, secret.as_bytes())
            .expect("AES-GCM encryption of a short secret cannot fail");
        let mut stored = nonce_bytes.to_vec();
        stored.extend_from_slice(&encrypted);
        hex::encode(stored)
    }

    /// # Errors
    ///
    /// A value that is not hex, too short, or was encrypted with another key.
    pub fn reveal(&self, stored: &str) -> Result<String, SecretError> {
        let bytes = hex::decode(stored).map_err(SecretError::NotHex)?;
        if bytes.len() < NONCE_BYTES + 16 {
            return Err(SecretError::TooShort);
        }
        let (nonce, encrypted) = bytes.split_at(NONCE_BYTES);
        let nonce = Nonce::<U16>::try_from(nonce).map_err(|_| SecretError::BadNonce)?;
        let plain = self
            .cipher
            .decrypt(&nonce, encrypted)
            .map_err(|_| SecretError::Decrypt)?;
        String::from_utf8(plain).map_err(SecretError::NotUtf8)
    }
}

/// `bytes` random bytes, base64url without padding (inbox tokens, secrets).
pub fn random_token(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    rand::rng().fill(buffer.as_mut_slice());
    URL_SAFE_NO_PAD.encode(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SALT: &str = "5c0e2a7d9b13f4e8a6c1d0b2e3f49a7c";

    #[test]
    fn the_key_must_be_configured() {
        assert!(Secrets::new(" ", SALT).is_err());
        assert!(Secrets::new("pw", "abc").is_err());
        assert!(Secrets::new("pw", "zz0e2a7d9b13f4e8").is_err());
        assert!(Secrets::new("pw", "5c0e2a7d9b13f4e8").is_ok());
    }

    #[test]
    fn secrets_round_trip_and_never_repeat() {
        let secrets = Secrets::new("local-development-webhook-key-change-me", SALT).unwrap();
        let secret = secrets.generate();
        assert!(secret.starts_with(PREFIX));
        assert_eq!(secret.len(), PREFIX.len() + 43);
        let (a, b) = (secrets.protect(&secret), secrets.protect(&secret));
        assert_ne!(a, b);
        assert_eq!(a.len(), (16 + secret.len() + 16) * 2);
        assert_eq!(secrets.reveal(&a).unwrap(), secret);
        let other = Secrets::new("another-password", SALT).unwrap();
        assert!(other.reveal(&a).is_err());
    }

    #[test]
    fn decrypts_a_secret_stored_by_release_1_1_0() {
        // Captured from release 1.1.0 (aes-gcm 0.11, pbkdf2 0.13, sha1 0.11) before the
        // dependency bumps: rows already in the database must keep decrypting.
        let stored = "1fd7e99bd800089574a1862966d8e680a4f454c8f11f19f6fc4f77a5c9c72134dfea0fc865855c\
                      16883d355e65cb393d2182f12511edc84bba151b2562cbdf274c71a095db6cf1c3a6bae6d7ca\
                      4235dfa0";
        let secrets = Secrets::new("local-development-webhook-key-change-me", SALT).unwrap();
        assert_eq!(
            secrets.reveal(stored).unwrap(),
            "whsec_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"
        );
    }

    #[test]
    fn tokens_are_unpadded_base64url() {
        let bytes: Vec<u8> = (0..32).collect();
        assert_eq!(
            URL_SAFE_NO_PAD.encode(bytes),
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"
        );
        assert_eq!(URL_SAFE_NO_PAD.encode([0xfb, 0xff]), "-_8");
    }
}

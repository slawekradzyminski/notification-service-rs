//! Signing secrets (`whsec_` plus 32 random bytes, base64url) and their encryption at rest.
//!
//! The stored format is fixed, because existing rows must keep decrypting (it is the layout of
//! Spring Security's `Encryptors.delux(password, salt)`): a 256-bit AES key derived with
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

    fn secrets() -> Secrets {
        Secrets::new("local-development-webhook-key-change-me", SALT).unwrap()
    }

    #[test]
    fn salts_must_be_even_length_hex_of_at_least_8_bytes() {
        assert!(Secrets::new("pw", "5C0E2A7D9B13F4E8").is_ok(), "upper case");
        assert!(Secrets::new("pw", "5c0e2a7d9b13f4e").is_err(), "odd length");
        assert!(Secrets::new("pw", "5c0e2a7d9b13f4").is_err(), "7 bytes");
        assert!(Secrets::new("pw", "").is_err());
        assert!(
            Secrets::new("pw", " 5c0e2a7d9b13f4e8").is_err(),
            "no trimming"
        );
        assert!(Secrets::new("", SALT).is_err());
    }

    #[test]
    fn configuration_errors_name_the_variable() {
        assert_eq!(
            Secrets::new("\t", SALT).err().unwrap().to_string(),
            "WEBHOOKS_SECRET_ENCRYPTION_PASSWORD must be configured"
        );
        assert_eq!(
            Secrets::new("pw", "x").err().unwrap().to_string(),
            "WEBHOOKS_SECRET_ENCRYPTION_SALT must be at least 8 bytes in hexadecimal"
        );
    }

    #[test]
    fn unusable_stored_values_are_errors() {
        let secrets = secrets();
        assert!(matches!(secrets.reveal("zz"), Err(SecretError::NotHex(_))));
        assert!(matches!(secrets.reveal("abc"), Err(SecretError::NotHex(_))));
        assert!(matches!(secrets.reveal(""), Err(SecretError::TooShort)));
        assert!(matches!(
            secrets.reveal(&"00".repeat(31)),
            Err(SecretError::TooShort)
        ));
        assert!(matches!(
            secrets.reveal(&"00".repeat(32)),
            Err(SecretError::Decrypt)
        ));
    }

    #[test]
    fn a_tampered_ciphertext_does_not_decrypt() {
        let secrets = secrets();
        let stored = secrets.protect("whsec_x");
        let mut bytes = hex::decode(&stored).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        assert!(matches!(
            secrets.reveal(&hex::encode(&bytes)),
            Err(SecretError::Decrypt)
        ));
        let mut nonce = hex::decode(&stored).unwrap();
        nonce[0] ^= 1;
        assert!(secrets.reveal(&hex::encode(nonce)).is_err());
    }

    #[test]
    fn stored_values_are_lower_case_hex_and_upper_case_also_decrypts() {
        let secrets = secrets();
        let stored = secrets.protect("whsec_ü😀");
        assert!(
            stored
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert_eq!(secrets.reveal(&stored.to_uppercase()).unwrap(), "whsec_ü😀");
        assert_eq!(secrets.reveal(&secrets.protect("")).unwrap(), "");
    }

    #[test]
    fn the_salt_is_part_of_the_key() {
        let stored = secrets().protect("whsec_x");
        let other_salt = Secrets::new(
            "local-development-webhook-key-change-me",
            "0123456789abcdef",
        )
        .unwrap();
        assert!(other_salt.reveal(&stored).is_err());
    }

    #[test]
    fn random_tokens_have_the_base64url_length_of_their_bytes() {
        for (bytes, length) in [(0, 0), (1, 2), (3, 4), (24, 32), (32, 43)] {
            let token = random_token(bytes);
            assert_eq!(token.len(), length, "{bytes}");
            assert!(
                token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            );
        }
        assert_ne!(random_token(24), random_token(24));
    }

    #[test]
    fn generated_secrets_decode_to_32_bytes() {
        let secret = secrets().generate();
        let decoded = URL_SAFE_NO_PAD
            .decode(secret.strip_prefix(PREFIX).unwrap())
            .unwrap();
        assert_eq!(decoded.len(), 32);
    }
}

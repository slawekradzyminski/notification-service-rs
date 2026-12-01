//! `X-Webhook-Signature: t=<epochSeconds>,v1=<hex>`, the hex HMAC-SHA256 keyed with the whole
//! secret string (UTF-8, `whsec_` prefix included) over `t + "." + body`.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

pub fn signature(secret: &str, epoch_seconds: i64, body: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(format!("{epoch_seconds}.{body}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

pub fn signature_header(secret: &str, epoch_seconds: i64, body: &str) -> String {
    format!(
        "t={epoch_seconds},v1={}",
        signature(secret, epoch_seconds, body)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_depends_on_secret_timestamp_and_body() {
        // Reference value: printf '1794346833.{"a":1}' | openssl dgst -sha256 -hmac whsec_test
        let header = signature_header("whsec_test", 1_794_346_833, r#"{"a":1}"#);
        assert_eq!(
            header,
            "t=1794346833,v1=9b45e1b0ef3e933c8d9e8d94394d6543a723cb5dfaa9ccbaa17af0f8869d370b"
        );
        let base = signature("whsec_test", 1, "body");
        assert_ne!(base, signature("whsec_other", 1, "body"));
        assert_ne!(base, signature("whsec_test", 2, "body"));
        assert_ne!(base, signature("whsec_test", 1, "body2"));
    }

    #[test]
    fn matches_the_rfc_4231_hmac_sha256_vector() {
        let mut mac = Hmac::<Sha256>::new_from_slice(b"Jefe").unwrap();
        mac.update(b"what do ya want for nothing?");
        assert_eq!(
            hex::encode(mac.finalize().into_bytes()),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn signatures_are_64_lower_case_hex_digits() {
        for (secret, body) in [("", ""), ("whsec_ü", "😀"), ("k", &"x".repeat(10_000))] {
            let value = signature(secret, 0, body);
            assert_eq!(value.len(), 64);
            assert!(
                value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            );
        }
    }

    #[test]
    fn the_header_carries_negative_and_large_timestamps_verbatim() {
        assert!(signature_header("k", -1, "b").starts_with("t=-1,v1="));
        assert!(signature_header("k", i64::MAX, "b").starts_with("t=9223372036854775807,v1="));
    }

    #[test]
    fn the_timestamp_is_part_of_the_signed_text() {
        // "1" + "." + "2.x" and "12" + "." + "x" are different texts.
        assert_ne!(signature("k", 1, "2.x"), signature("k", 12, "x"));
        assert_eq!(signature("k", 1, "2.x"), signature("k", 1, "2.x"));
    }
}

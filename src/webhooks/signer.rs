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
}

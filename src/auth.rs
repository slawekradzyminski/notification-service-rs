//! The backend's RS256 access tokens, verified with the keys it publishes at
//! `/internal/v1/jwks.json`; this service holds no signing key. Keys are cached by `kid`; an
//! unknown `kid` refetches them at most once per `JWT_JWKS_REFRESH_INTERVAL`, and concurrent
//! requests with a kid not cached yet wait for that one refetch. Roles come from the `auth` claim,
//! `[{"authority": "ROLE_..."}]` (plain strings are accepted too).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::backend::{BackendClient, BackendError, JwkSet};

pub const INVALID_TOKEN: &str = "Invalid or expired token";
pub const ROLE_ADMIN: &str = "ROLE_ADMIN";

/// The caller, from the token: there is no user lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    pub username: String,
    pub roles: Vec<String>,
}

impl Principal {
    pub fn is_admin(&self) -> bool {
        self.roles.iter().any(|role| role == ROLE_ADMIN)
    }
}

/// Why a token was not accepted: 401 for the token itself, 503 when the keys cannot be fetched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthError {
    pub status: StatusCode,
    pub message: String,
}

impl AuthError {
    fn invalid() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: INVALID_TOKEN.into(),
        }
    }
}

impl From<BackendError> for AuthError {
    fn from(error: BackendError) -> Self {
        Self {
            status: error.status,
            message: error.message,
        }
    }
}

/// Where the verification keys come from (the backend, or a fixed set in tests).
pub trait KeySource: Send + Sync {
    fn fetch(&self) -> futures_util::future::BoxFuture<'_, Result<JwkSet, BackendError>>;
}

impl KeySource for BackendClient {
    fn fetch(&self) -> futures_util::future::BoxFuture<'_, Result<JwkSet, BackendError>> {
        Box::pin(self.jwks())
    }
}

pub struct TokenValidator {
    source: Arc<dyn KeySource>,
    refresh_interval: Duration,
    keys: RwLock<Arc<HashMap<String, DecodingKey>>>,
    last_refresh: Mutex<Option<Instant>>,
}

/// The raw token of an `Authorization: Bearer ...` header (case-sensitive prefix, as Spring).
pub fn extract_token(header: Option<&str>) -> Option<&str> {
    header?.strip_prefix("Bearer ")
}

impl TokenValidator {
    pub fn new(source: Arc<dyn KeySource>, refresh_interval: Duration) -> Self {
        Self {
            source,
            refresh_interval,
            keys: RwLock::new(Arc::new(HashMap::new())),
            last_refresh: Mutex::new(None),
        }
    }

    fn cached(&self, kid: &str) -> Option<DecodingKey> {
        self.keys
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(kid)
            .cloned()
    }

    async fn key(&self, kid: &str) -> Result<Option<DecodingKey>, AuthError> {
        if let Some(key) = self.cached(kid) {
            return Ok(Some(key));
        }
        // Serialised: a request that waited while another refetched finds the kid in the fresh
        // cache instead of being throttled.
        let mut last = self.last_refresh.lock().await;
        if let Some(key) = self.cached(kid) {
            return Ok(Some(key));
        }
        let now = Instant::now();
        if last.is_some_and(|at| now < at + self.refresh_interval) {
            return Ok(None);
        }
        *last = Some(now);
        let set = self.source.fetch().await?;
        let mut fresh = HashMap::new();
        for jwk in set.keys {
            let rsa = jwk.kty.as_deref() == Some("RSA");
            let rs256 = jwk.alg.as_deref().is_none_or(|alg| alg == "RS256");
            if let (true, true, Some(kid), Some(n), Some(e)) = (rsa, rs256, jwk.kid, jwk.n, jwk.e)
                && let Ok(key) = DecodingKey::from_rsa_components(&n, &e)
            {
                fresh.insert(kid, key);
            }
        }
        tracing::info!(
            "Loaded {} access-token verification key(s) from the backend",
            fresh.len()
        );
        let found = fresh.get(kid).cloned();
        *self
            .keys
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(fresh);
        Ok(found)
    }

    /// Verifies signature and expiry and returns the caller.
    ///
    /// # Errors
    ///
    /// 401 "Invalid or expired token" for a bad token or one without subject or roles; the
    /// backend's 503 when the keys cannot be fetched.
    pub async fn authenticate(&self, token: &str) -> Result<Principal, AuthError> {
        let header = jsonwebtoken::decode_header(token).map_err(|_| AuthError::invalid())?;
        if header.alg != Algorithm::RS256 {
            return Err(AuthError::invalid());
        }
        let kid = header
            .kid
            .filter(|kid| !kid.trim().is_empty())
            .ok_or_else(AuthError::invalid)?;
        let key = self.key(&kid).await?.ok_or_else(AuthError::invalid)?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.required_spec_claims.clear();
        validation.leeway = 0;
        validation.validate_nbf = true;
        validation.validate_aud = false;
        let claims = jsonwebtoken::decode::<Value>(token, &key, &validation)
            .map_err(|_| AuthError::invalid())?
            .claims;
        let username = claims
            .get("sub")
            .and_then(Value::as_str)
            .filter(|sub| !sub.trim().is_empty())
            .ok_or_else(AuthError::invalid)?
            .to_string();
        let roles = roles(claims.get("auth"));
        if roles.is_empty() {
            return Err(AuthError::invalid());
        }
        Ok(Principal { username, roles })
    }
}

/// `[{"authority": "ROLE_X"}]` or `["ROLE_X"]`; entries without the `ROLE_` prefix are ignored.
pub fn roles(claim: Option<&Value>) -> Vec<String> {
    let mut roles: Vec<String> = Vec::new();
    if let Some(Value::Array(entries)) = claim {
        for entry in entries {
            let role = match entry {
                Value::Object(map) => map.get("authority"),
                other => Some(other),
            };
            if let Some(Value::String(name)) = role
                && name.starts_with("ROLE_")
                && !roles.contains(name)
            {
                roles.push(name.clone());
            }
        }
    }
    roles
}

/// A JWK for an RSA public key given as big-endian modulus and exponent (tests and tools).
pub fn rsa_jwk(kid: &str, modulus: &[u8], exponent: &[u8]) -> Value {
    serde_json::json!({
        "kty": "RSA", "use": "sig", "alg": "RS256", "kid": kid,
        "n": URL_SAFE_NO_PAD.encode(modulus), "e": URL_SAFE_NO_PAD.encode(exponent),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plain_string_roles_are_accepted_and_non_roles_ignored() {
        assert_eq!(
            roles(Some(
                &json!([{"authority": "ROLE_CLIENT"}, "ROLE_ADMIN", "WRITE", 3, {"x": 1}])
            )),
            vec!["ROLE_CLIENT".to_string(), "ROLE_ADMIN".to_string()]
        );
        assert_eq!(
            roles(Some(&json!("ROLE_ADMIN"))),
            [] as [std::string::String; 0]
        );
        assert_eq!(roles(None), [] as [std::string::String; 0]);
    }

    #[test]
    fn bearer_token_is_extracted_from_the_header() {
        assert_eq!(extract_token(Some("Bearer abc")), Some("abc"));
        assert_eq!(extract_token(Some("bearer abc")), None);
        assert_eq!(extract_token(Some("Basic abc")), None);
        assert_eq!(extract_token(None), None);
    }

    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use jsonwebtoken::{EncodingKey, Header};
    use rsa::pkcs1::EncodeRsaPrivateKey;
    use rsa::traits::PublicKeyParts;

    use crate::backend::Jwk;

    struct Key {
        encoding: EncodingKey,
        jwk: Jwk,
    }

    fn generate(kid: &str) -> Key {
        let private = rsa::PrivateKey::new(&mut rand::rng(), 2048).expect("RSA key");
        let der = private.to_pkcs1_der().expect("DER");
        let public = private.to_public_key();
        let jwk = serde_json::from_value(rsa_jwk(
            kid,
            &public.n().to_be_bytes_trimmed_vartime(),
            &public.e().to_be_bytes_trimmed_vartime(),
        ))
        .unwrap();
        Key {
            encoding: EncodingKey::from_rsa_der(der.as_bytes()),
            jwk,
        }
    }

    fn key() -> &'static Key {
        static KEY: OnceLock<Key> = OnceLock::new();
        KEY.get_or_init(|| generate("k1"))
    }

    fn other_key() -> &'static Key {
        static KEY: OnceLock<Key> = OnceLock::new();
        KEY.get_or_init(|| generate("k1"))
    }

    /// Serves a fixed key set and counts the fetches.
    struct Keys {
        result: Result<Vec<Jwk>, BackendError>,
        fetches: AtomicUsize,
    }

    impl KeySource for Keys {
        fn fetch(&self) -> futures_util::future::BoxFuture<'_, Result<JwkSet, BackendError>> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            let result = self.result.clone().map(|keys| JwkSet { keys });
            Box::pin(async move { result })
        }
    }

    fn validator(keys: Vec<Jwk>, refresh: Duration) -> (TokenValidator, Arc<Keys>) {
        let source = Arc::new(Keys {
            result: Ok(keys),
            fetches: AtomicUsize::new(0),
        });
        (TokenValidator::new(source.clone(), refresh), source)
    }

    fn sign(claims: &Value, kid: Option<&str>, signer: &Key) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = kid.map(str::to_string);
        jsonwebtoken::encode(&header, claims, &signer.encoding).unwrap()
    }

    fn claims(extra: &Value) -> Value {
        let now = chrono::Utc::now().timestamp();
        let mut claims = json!({"sub": "client", "auth": [{"authority": "ROLE_CLIENT"}],
                                "iat": now, "exp": now + 600});
        for (name, value) in extra.as_object().unwrap() {
            claims[name] = value.clone();
        }
        claims
    }

    fn invalid() -> AuthError {
        AuthError {
            status: StatusCode::UNAUTHORIZED,
            message: INVALID_TOKEN.into(),
        }
    }

    #[tokio::test]
    async fn a_valid_token_names_the_caller_and_roles() {
        let (validator, _) = validator(vec![key().jwk.clone()], Duration::from_secs(10));
        let token = sign(
            &claims(&json!({"auth": ["ROLE_CLIENT", {"authority": "ROLE_ADMIN"}]})),
            Some("k1"),
            key(),
        );
        let principal = validator.authenticate(&token).await.unwrap();
        assert_eq!(principal.username, "client");
        assert_eq!(principal.roles, ["ROLE_CLIENT", "ROLE_ADMIN"]);
        assert!(principal.is_admin());
    }

    #[tokio::test]
    async fn tokens_without_subject_or_roles_are_invalid() {
        let (validator, _) = validator(vec![key().jwk.clone()], Duration::from_secs(10));
        for extra in [
            json!({"sub": null}),
            json!({"sub": " "}),
            json!({"sub": 5}),
            json!({"auth": []}),
            json!({"auth": ["WRITE"]}),
            json!({"auth": null}),
        ] {
            let token = sign(&claims(&extra), Some("k1"), key());
            assert_eq!(
                validator.authenticate(&token).await,
                Err(invalid()),
                "{extra}"
            );
        }
    }

    #[tokio::test]
    async fn expired_and_not_yet_valid_tokens_are_invalid() {
        let (validator, _) = validator(vec![key().jwk.clone()], Duration::from_secs(10));
        let now = chrono::Utc::now().timestamp();
        for extra in [json!({"exp": now - 1}), json!({"nbf": now + 600})] {
            let token = sign(&claims(&extra), Some("k1"), key());
            assert_eq!(
                validator.authenticate(&token).await,
                Err(invalid()),
                "{extra}"
            );
        }
        let no_expiry = claims(&json!({}));
        let mut no_expiry = no_expiry.as_object().unwrap().clone();
        no_expiry.remove("exp");
        let token = sign(&Value::Object(no_expiry), Some("k1"), key());
        assert!(
            validator.authenticate(&token).await.is_ok(),
            "exp is optional"
        );
    }

    #[tokio::test]
    async fn malformed_tokens_and_other_algorithms_are_invalid() {
        let (validator, source) = validator(vec![key().jwk.clone()], Duration::from_secs(10));
        let hs256 = jsonwebtoken::encode(
            &Header {
                kid: Some("k1".into()),
                ..Header::new(Algorithm::HS256)
            },
            &claims(&json!({})),
            &EncodingKey::from_secret(b"secret").unwrap(),
        )
        .unwrap();
        for token in ["", "garbage", "a.b.c", hs256.as_str()] {
            assert_eq!(
                validator.authenticate(token).await,
                Err(invalid()),
                "{token}"
            );
        }
        assert_eq!(
            source.fetches.load(Ordering::SeqCst),
            0,
            "no key was needed"
        );
    }

    #[tokio::test]
    async fn tokens_need_a_kid() {
        let (validator, _) = validator(vec![key().jwk.clone()], Duration::from_secs(10));
        for kid in [None, Some(""), Some("  ")] {
            let token = sign(&claims(&json!({})), kid, key());
            assert_eq!(
                validator.authenticate(&token).await,
                Err(invalid()),
                "{kid:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_token_signed_by_another_key_is_invalid() {
        let (validator, _) = validator(vec![key().jwk.clone()], Duration::from_secs(10));
        let forged = sign(&claims(&json!({})), Some("k1"), other_key());
        assert_eq!(validator.authenticate(&forged).await, Err(invalid()));
        let mut tampered = sign(&claims(&json!({})), Some("k1"), key());
        tampered.push('A');
        assert_eq!(validator.authenticate(&tampered).await, Err(invalid()));
    }

    #[tokio::test]
    async fn keys_are_cached_and_unknown_kids_refetch_at_most_once_per_interval() {
        let (validator, source) = validator(vec![key().jwk.clone()], Duration::from_hours(1));
        let token = sign(&claims(&json!({})), Some("k1"), key());
        for _ in 0..3 {
            validator.authenticate(&token).await.unwrap();
        }
        assert_eq!(source.fetches.load(Ordering::SeqCst), 1);
        let unknown = sign(&claims(&json!({})), Some("k2"), key());
        assert_eq!(validator.authenticate(&unknown).await, Err(invalid()));
        assert_eq!(validator.authenticate(&unknown).await, Err(invalid()));
        assert_eq!(
            source.fetches.load(Ordering::SeqCst),
            1,
            "throttled within the interval"
        );
    }

    #[tokio::test]
    async fn without_an_interval_every_unknown_kid_refetches() {
        let (validator, source) = validator(vec![key().jwk.clone()], Duration::ZERO);
        let unknown = sign(&claims(&json!({})), Some("k2"), key());
        for _ in 0..2 {
            assert_eq!(validator.authenticate(&unknown).await, Err(invalid()));
        }
        assert_eq!(source.fetches.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn only_rsa_rs256_keys_with_a_kid_are_used() {
        let usable = |mutate: fn(&mut Jwk)| {
            let mut jwk = key().jwk.clone();
            mutate(&mut jwk);
            jwk
        };
        let token = sign(&claims(&json!({})), Some("k1"), key());
        for jwk in [
            usable(|jwk| jwk.kty = Some("EC".into())),
            usable(|jwk| jwk.kty = None),
            usable(|jwk| jwk.alg = Some("RS512".into())),
            usable(|jwk| jwk.kid = None),
            usable(|jwk| jwk.n = None),
            usable(|jwk| jwk.e = Some("!!".into())),
        ] {
            let (validator, _) = validator(vec![jwk], Duration::ZERO);
            assert_eq!(validator.authenticate(&token).await, Err(invalid()));
        }
        let (validator, _) = validator(vec![usable(|jwk| jwk.alg = None)], Duration::ZERO);
        assert!(
            validator.authenticate(&token).await.is_ok(),
            "alg is optional"
        );
    }

    #[tokio::test]
    async fn an_unavailable_backend_is_503() {
        let source = Arc::new(Keys {
            result: Err(BackendError {
                message: crate::backend::BACKEND_UNAVAILABLE.into(),
                status: StatusCode::SERVICE_UNAVAILABLE,
                backend_status: 0,
            }),
            fetches: AtomicUsize::new(0),
        });
        let validator = TokenValidator::new(source, Duration::ZERO);
        let token = sign(&claims(&json!({})), Some("k1"), key());
        assert_eq!(
            validator.authenticate(&token).await,
            Err(AuthError {
                status: StatusCode::SERVICE_UNAVAILABLE,
                message: "Backend unavailable".into(),
            })
        );
    }

    #[test]
    fn duplicate_roles_are_listed_once_in_order() {
        assert_eq!(
            roles(Some(
                &json!(["ROLE_B", {"authority": "ROLE_A"}, "ROLE_B", {"authority": 1}])
            )),
            vec!["ROLE_B".to_string(), "ROLE_A".to_string()]
        );
        assert_eq!(roles(Some(&json!(["role_admin"]))), [] as [String; 0]);
    }

    #[test]
    fn only_role_admin_is_admin() {
        let principal = |roles: &[&str]| Principal {
            username: "u".into(),
            roles: roles.iter().map(|r| (*r).to_string()).collect(),
        };
        assert!(principal(&["ROLE_CLIENT", "ROLE_ADMIN"]).is_admin());
        assert!(!principal(&["ROLE_CLIENT"]).is_admin());
        assert!(!principal(&["ROLE_ADMINISTRATOR", "role_admin"]).is_admin());
    }

    #[test]
    fn bearer_tokens_keep_everything_after_one_space() {
        assert_eq!(extract_token(Some("Bearer ")), Some(""));
        assert_eq!(extract_token(Some("Bearer  a")), Some(" a"));
        assert_eq!(extract_token(Some("Bearer")), None);
    }

    #[test]
    fn rsa_jwks_are_unpadded_base64url() {
        let jwk = rsa_jwk("k", &[0xfb, 0xff], &[1, 0, 1]);
        assert_eq!(
            jwk,
            json!({"kty": "RSA", "use": "sig", "alg": "RS256", "kid": "k", "n": "-_8", "e": "AQAB"})
        );
    }

    #[test]
    fn backend_errors_keep_status_and_message() {
        let error = AuthError::from(BackendError::from_response(403, br#"{"message":"no"}"#));
        assert_eq!(error.status, StatusCode::FORBIDDEN);
        assert_eq!(error.message, "no");
    }
}

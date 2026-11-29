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
}

//! The endpoints. Parameters convert in the order the Java controller declared them, before any
//! role check, as Spring resolved arguments before method security ran.

use axum::Json;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::auth::Principal;
use crate::config::EmailTransport;
use crate::error::ApiError;
use crate::http::{AppState, Endpoint, actuator, openapi, params};
use crate::webhooks::event_types;
use crate::webhooks::model::DELIVERY_STATUSES;

pub const OUTBOX_KEY_HEADER: &str = "X-Local-Outbox-Key";

pub struct Call<'a> {
    pub state: &'a AppState,
    pub principal: Option<&'a Principal>,
    pub params: &'a [(&'static str, String)],
    pub query: &'a [(String, String)],
    pub headers: &'a HeaderMap,
    pub body: &'a Bytes,
}

impl Call<'_> {
    fn param(&self, name: &str) -> &str {
        self.params
            .iter()
            .find(|(key, _)| *key == name)
            .map_or("", |(_, value)| value.as_str())
    }

    fn id(&self) -> Result<i64, ApiError> {
        params::whole("id", self.param("id"))
    }

    fn user(&self) -> Result<&Principal, ApiError> {
        self.principal
            .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "Unauthorized"))
    }

    fn admin(&self) -> Result<&Principal, ApiError> {
        let principal = self.user()?;
        if principal.is_admin() {
            Ok(principal)
        } else {
            Err(ApiError::access_denied())
        }
    }
}

fn json<T: Serialize>(status: StatusCode, body: &T) -> Response {
    let mut response = (status, Json(body)).into_response();
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    response
}

fn ok<T: Serialize>(body: &T) -> Response {
    json(StatusCode::OK, body)
}

fn empty(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}

#[expect(
    clippy::too_many_lines,
    reason = "one arm per endpoint, the route table's counterpart"
)]
pub async fn dispatch(endpoint: Endpoint, call: Call<'_>) -> Result<Response, ApiError> {
    let state = call.state;
    let webhooks = &state.webhooks;
    match endpoint {
        Endpoint::EventTypes => Ok(ok(&event_types::all())),
        Endpoint::ListWebhooks => Ok(ok(&webhooks.list(&call.user()?.username).await?)),
        Endpoint::CreateWebhook => {
            let user = call.user()?;
            let body = params::json_body(call.headers, call.body)?;
            let request = params::subscription_request(&body, false)?;
            Ok(json(
                StatusCode::CREATED,
                &webhooks.create(&user.username, &request).await?,
            ))
        }
        Endpoint::GetWebhook => {
            let id = call.id()?;
            Ok(ok(&webhooks.get(&call.user()?.username, id).await?))
        }
        Endpoint::UpdateWebhook => {
            let id = call.id()?;
            let user = call.user()?;
            let body = params::json_body(call.headers, call.body)?;
            let request = params::subscription_request(&body, true)?;
            Ok(ok(&webhooks.update(&user.username, id, &request).await?))
        }
        Endpoint::DeleteWebhook => {
            let id = call.id()?;
            webhooks.delete(&call.user()?.username, id).await?;
            Ok(empty(StatusCode::NO_CONTENT))
        }
        Endpoint::RotateSecret => {
            let id = call.id()?;
            Ok(ok(&webhooks
                .rotate_secret(&call.user()?.username, id)
                .await?))
        }
        Endpoint::TestWebhook => {
            let id = call.id()?;
            let user = call.user()?;
            state.rate_limiter.check_test(&user.username)?;
            Ok(json(
                StatusCode::CREATED,
                &webhooks.test(&user.username, id).await?,
            ))
        }
        Endpoint::Deliveries => {
            let id = call.id()?;
            let status = params::enum_param(call.query, "status", DELIVERY_STATUSES)?;
            let page = params::int_param(call.query, "page", 0)?;
            let size = params::int_param(call.query, "size", 20)?;
            Ok(ok(&webhooks
                .deliveries(&call.user()?.username, id, status, page, size)
                .await?))
        }
        Endpoint::Delivery => {
            let id = call.id()?;
            let delivery_id = params::uuid("deliveryId", call.param("deliveryId"))?;
            Ok(ok(&webhooks
                .delivery(&call.user()?.username, id, delivery_id)
                .await?))
        }
        Endpoint::Redeliver => {
            let id = call.id()?;
            let delivery_id = params::uuid("deliveryId", call.param("deliveryId"))?;
            let user = call.user()?;
            state.rate_limiter.check_redeliver(&user.username)?;
            Ok(json(
                StatusCode::CREATED,
                &webhooks.redeliver(&user.username, id, delivery_id).await?,
            ))
        }
        Endpoint::CreateInbox => Ok(json(
            StatusCode::CREATED,
            &webhooks.create_inbox(&call.user()?.username).await?,
        )),
        Endpoint::ListInboxes => Ok(ok(&webhooks.list_inboxes(&call.user()?.username).await?)),
        Endpoint::InboxRequests => Ok(ok(&webhooks
            .inbox_requests(&call.user()?.username, call.param("token"))
            .await?)),
        Endpoint::DeleteInbox => {
            webhooks
                .delete_inbox(&call.user()?.username, call.param("token"))
                .await?;
            Ok(empty(StatusCode::NO_CONTENT))
        }
        Endpoint::AdminWebhooks => {
            let username = params::first(call.query, "username");
            let page = params::int_param(call.query, "page", 0)?;
            let size = params::int_param(call.query, "size", 20)?;
            call.admin()?;
            Ok(ok(&webhooks.admin_list(username, page, size).await?))
        }
        Endpoint::NotificationEmails => {
            let username = params::first(call.query, "username");
            let page = params::int_param(call.query, "page", 0)?;
            let size = params::int_param(call.query, "size", 20)?;
            Ok(ok(&state
                .emails
                .list(call.user()?, username, page, size)
                .await?))
        }
        Endpoint::GetOutbox => {
            call.admin()?;
            require_outbox_access(&call)?;
            Ok(ok(&state.emails.local_outbox.all()))
        }
        Endpoint::ClearOutbox => {
            call.admin()?;
            require_outbox_access(&call)?;
            state.emails.local_outbox.clear();
            Ok(empty(StatusCode::OK))
        }
        Endpoint::ApiDocs => Ok(openapi::json_response(state, call.headers)),
        Endpoint::ApiDocsYaml => Ok(openapi::yaml_response(state, call.headers)),
        Endpoint::Health => Ok(actuator::health(state, None).await),
        Endpoint::HealthGroup => Ok(actuator::health(state, Some(call.param("group"))).await),
        Endpoint::Prometheus => Ok(actuator::prometheus(state).await),
        Endpoint::ActuatorIndex => Ok(actuator::index(state, call.headers)),
    }
}

/// The local outbox: 404 with the JMS transport; with a configured key, `X-Local-Outbox-Key`
/// must match (compared in constant time).
fn require_outbox_access(call: &Call<'_>) -> Result<(), ApiError> {
    let config = &call.state.config.email;
    if config.transport != EmailTransport::LocalOutbox {
        return Err(ApiError::not_found("Resource not found"));
    }
    let expected = config.local_outbox_access_key.as_bytes();
    if expected.iter().all(u8::is_ascii_whitespace) {
        return Ok(());
    }
    let supplied = call
        .headers
        .get(OUTBOX_KEY_HEADER)
        .map_or_default(axum::http::HeaderValue::as_bytes);
    if constant_time_eq(expected, supplied) {
        Ok(())
    } else {
        Err(ApiError::access_denied())
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut difference = a.len() ^ b.len();
    for (index, byte) in a.iter().enumerate() {
        difference |= usize::from(byte ^ b.get(index).copied().unwrap_or(0));
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_compared_in_full() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secre"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b""));
    }

    #[test]
    fn empty_and_longer_keys_are_compared_by_length_too() {
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(!constant_time_eq(b"secret", b"secret2"));
        assert!(!constant_time_eq(b"secret\0", b"secret"));
        assert!(constant_time_eq("klucz-ż".as_bytes(), "klucz-ż".as_bytes()));
    }
}

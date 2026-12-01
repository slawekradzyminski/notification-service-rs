//! Built-in webhook receivers. A subscription whose URL is `inbox://<token>` is delivered
//! in-process: the signed request is stored here instead of being sent over HTTP, and its owner
//! reads it back through the API. Only the newest `WEBHOOKS_INBOX_REQUEST_LIMIT` requests stay.

use serde_json::{Map, Value};

use crate::error::ApiError;
use crate::webhooks::Webhooks;
use crate::webhooks::model::{Inbox, InboxDto, InboxRequest, InboxRequestDto};
use crate::webhooks::secrets::random_token;

pub const MAX_BODY_BYTES: usize = 16 * 1024;
const TOKEN_BYTES: usize = 24;
const NOT_FOUND: &str = "Webhook inbox not found";

/// At most 16 KB of UTF-8, never splitting a character.
pub fn limit(body: &str) -> &str {
    if body.len() <= MAX_BODY_BYTES {
        return body;
    }
    let mut end = MAX_BODY_BYTES;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    &body[..end]
}

impl Webhooks {
    pub async fn create_inbox(&self, username: &str) -> Result<InboxDto, ApiError> {
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM webhook_inboxes WHERE username = $1")
                .bind(username)
                .fetch_one(&self.pool)
                .await?;
        if count >= self.config.max_inboxes_per_user {
            return Err(ApiError::conflict(format!(
                "You can have at most {} webhook inboxes",
                self.config.max_inboxes_per_user
            )));
        }
        let inbox: Inbox = sqlx::query_as(
            "INSERT INTO webhook_inboxes (token, username, created_at) VALUES ($1, $2, $3) RETURNING *",
        )
        .bind(random_token(TOKEN_BYTES))
        .bind(username)
        .bind(self.clock.now())
        .fetch_one(&self.pool)
        .await?;
        Ok(InboxDto::from(&inbox))
    }

    pub async fn list_inboxes(&self, username: &str) -> Result<Vec<InboxDto>, ApiError> {
        let inboxes: Vec<Inbox> =
            sqlx::query_as("SELECT * FROM webhook_inboxes WHERE username = $1 ORDER BY id")
                .bind(username)
                .fetch_all(&self.pool)
                .await?;
        Ok(inboxes.iter().map(InboxDto::from).collect())
    }

    async fn owned_inbox(&self, username: &str, token: &str) -> Result<Inbox, ApiError> {
        let inbox: Option<Inbox> = sqlx::query_as("SELECT * FROM webhook_inboxes WHERE token = $1")
            .bind(token)
            .fetch_optional(&self.pool)
            .await?;
        inbox
            .filter(|inbox| inbox.username == username)
            .ok_or_else(|| ApiError::not_found(NOT_FOUND))
    }

    pub async fn delete_inbox(&self, username: &str, token: &str) -> Result<(), ApiError> {
        let inbox = self.owned_inbox(username, token).await?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM webhook_inbox_requests WHERE inbox_id = $1")
            .bind(inbox.id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM webhook_inboxes WHERE id = $1")
            .bind(inbox.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn inbox_requests(
        &self,
        username: &str,
        token: &str,
    ) -> Result<Vec<InboxRequestDto>, ApiError> {
        let inbox = self.owned_inbox(username, token).await?;
        let requests: Vec<InboxRequest> = sqlx::query_as(
            "SELECT * FROM webhook_inbox_requests WHERE inbox_id = $1 ORDER BY id DESC LIMIT $2",
        )
        .bind(inbox.id)
        .bind(self.config.inbox_request_limit.max(0))
        .fetch_all(&self.pool)
        .await?;
        Ok(requests
            .into_iter()
            .map(|request| InboxRequestDto {
                id: request.id,
                received_at: request.received_at,
                headers: read_headers(&request.headers),
                body: request.body,
            })
            .collect())
    }

    pub async fn inbox_owned_by(&self, token: &str, username: &str) -> Result<bool, sqlx::Error> {
        let owner: Option<String> =
            sqlx::query_scalar("SELECT username FROM webhook_inboxes WHERE token = $1")
                .bind(token)
                .fetch_optional(&self.pool)
                .await?;
        Ok(owner.as_deref() == Some(username))
    }

    /// Stores a delivered request when the inbox exists and belongs to `owner`, keeping only the
    /// newest requests. `false` otherwise.
    pub async fn receive(
        &self,
        token: &str,
        owner: &str,
        headers: &[(String, String)],
        body: &str,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let inbox: Option<Inbox> = sqlx::query_as("SELECT * FROM webhook_inboxes WHERE token = $1")
            .bind(token)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(inbox) = inbox.filter(|inbox| inbox.username == owner) else {
            return Ok(false);
        };
        let header_map: Map<String, Value> = headers
            .iter()
            .map(|(name, value)| (name.clone(), Value::String(value.clone())))
            .collect();
        sqlx::query(
            "INSERT INTO webhook_inbox_requests (inbox_id, received_at, headers, body) VALUES ($1, $2, $3, $4)",
        )
        .bind(inbox.id)
        .bind(self.clock.now())
        .bind(Value::Object(header_map).to_string())
        .bind(limit(body))
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM webhook_inbox_requests WHERE inbox_id = $1 AND id NOT IN \
             (SELECT id FROM webhook_inbox_requests WHERE inbox_id = $1 ORDER BY id DESC LIMIT $2)",
        )
        .bind(inbox.id)
        .bind(self.config.inbox_request_limit.max(0))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}

/// The stored header map, every value as text.
fn read_headers(json: &str) -> Map<String, Value> {
    match serde_json::from_str::<Value>(json) {
        Ok(Value::Object(entries)) => entries
            .into_iter()
            .map(|(name, value)| {
                let text = match value {
                    Value::String(text) => text,
                    other => other.to_string(),
                };
                (name, Value::String(text))
            })
            .collect(),
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_are_cut_at_16_kb_without_splitting_a_character() {
        assert_eq!(limit("short"), "short");
        let long = format!("{}é", "a".repeat(MAX_BODY_BYTES - 1));
        assert_eq!(limit(&long).len(), MAX_BODY_BYTES - 1);
        assert_eq!(
            limit(&"b".repeat(MAX_BODY_BYTES + 10)).len(),
            MAX_BODY_BYTES
        );
    }

    #[test]
    fn stored_headers_keep_their_order() {
        let headers =
            read_headers(r#"{"Content-Type":"application/json","X-Webhook-Event":"webhook.ping"}"#);
        assert_eq!(
            headers.keys().cloned().collect::<Vec<_>>(),
            ["Content-Type", "X-Webhook-Event"]
        );
    }

    #[test]
    fn bodies_at_the_limit_are_kept_whole() {
        let exact = "c".repeat(MAX_BODY_BYTES);
        assert_eq!(limit(&exact), exact);
        assert_eq!(limit(""), "");
    }

    #[test]
    fn a_four_byte_character_across_the_limit_is_dropped() {
        let long = format!("{}😀tail", "a".repeat(MAX_BODY_BYTES - 2));
        assert_eq!(limit(&long), "a".repeat(MAX_BODY_BYTES - 2));
    }

    #[test]
    fn stored_header_values_are_always_text() {
        let headers = read_headers(r#"{"A":1,"B":true,"C":null,"D":["x"],"E":"e"}"#);
        assert_eq!(
            Value::Object(headers).to_string(),
            r#"{"A":"1","B":"true","C":"null","D":"[\"x\"]","E":"e"}"#
        );
    }

    #[test]
    fn unreadable_header_json_is_an_empty_map() {
        for json in ["", "[]", "nope", "\"x\""] {
            assert!(read_headers(json).is_empty(), "{json}");
        }
    }
}

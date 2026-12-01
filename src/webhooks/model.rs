//! Rows of the webhook tables and the JSON shapes of the API (field order and null handling as
//! Jackson wrote the Java DTOs).

use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use crate::json::{ser_instant, ser_opt_instant};

pub const PENDING: &str = "PENDING";
pub const DELIVERED: &str = "DELIVERED";
pub const FAILED: &str = "FAILED";
pub const DELIVERY_STATUSES: &[&str] = &[PENDING, DELIVERED, FAILED];
pub const INBOX_SCHEME: &str = "inbox://";

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Subscription {
    pub id: i64,
    pub username: String,
    pub url: String,
    pub description: Option<String>,
    pub events: String,
    pub secret: String,
    pub active: bool,
    pub consecutive_failures: i32,
    pub disabled_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Subscription {
    /// The comma-separated wire names as a list.
    pub fn event_list(&self) -> Vec<String> {
        self.events
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect()
    }

    pub fn subscribes_to(&self, event_type: &str) -> bool {
        self.event_list().iter().any(|name| name == event_type)
    }
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Delivery {
    pub id: Uuid,
    pub subscription_id: i64,
    pub event_id: Uuid,
    pub event_type: String,
    pub payload: String,
    pub status: String,
    pub attempts: i32,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub last_status_code: Option<i32>,
    pub last_error: Option<String>,
    pub response_snippet: Option<String>,
    pub duration_ms: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub request_id: Option<String>,
    pub traceparent: Option<String>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Inbox {
    pub id: i64,
    pub token: String,
    pub username: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct InboxRequest {
    pub id: i64,
    pub inbox_id: i64,
    pub received_at: DateTime<Utc>,
    pub headers: String,
    pub body: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionDto {
    pub id: i64,
    pub username: String,
    pub url: String,
    pub description: Option<String>,
    pub events: Vec<String>,
    pub active: bool,
    pub consecutive_failures: i32,
    pub disabled_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    #[serde(serialize_with = "ser_instant")]
    pub created_at: DateTime<Utc>,
    #[serde(serialize_with = "ser_instant")]
    pub updated_at: DateTime<Utc>,
}

impl SubscriptionDto {
    pub fn from(subscription: &Subscription, revealed_secret: Option<String>) -> Self {
        Self {
            id: subscription.id,
            username: subscription.username.clone(),
            url: subscription.url.clone(),
            description: subscription.description.clone(),
            events: subscription.event_list(),
            active: subscription.active,
            consecutive_failures: subscription.consecutive_failures,
            disabled_reason: subscription.disabled_reason.clone(),
            secret: revealed_secret,
            created_at: subscription.created_at,
            updated_at: subscription.updated_at,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryDto {
    pub id: Uuid,
    pub subscription_id: i64,
    pub event_id: Uuid,
    pub event_type: String,
    pub status: String,
    pub attempts: i32,
    #[serde(serialize_with = "ser_opt_instant")]
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub last_status_code: Option<i32>,
    pub last_error: Option<String>,
    pub response_snippet: Option<String>,
    pub duration_ms: Option<i64>,
    pub payload: String,
    #[serde(serialize_with = "ser_instant")]
    pub created_at: DateTime<Utc>,
    #[serde(serialize_with = "ser_opt_instant")]
    pub delivered_at: Option<DateTime<Utc>>,
}

impl From<&Delivery> for DeliveryDto {
    fn from(delivery: &Delivery) -> Self {
        Self {
            id: delivery.id,
            subscription_id: delivery.subscription_id,
            event_id: delivery.event_id,
            event_type: delivery.event_type.clone(),
            status: delivery.status.clone(),
            attempts: delivery.attempts,
            next_attempt_at: delivery.next_attempt_at,
            last_status_code: delivery.last_status_code,
            last_error: delivery.last_error.clone(),
            response_snippet: delivery.response_snippet.clone(),
            duration_ms: delivery.duration_ms,
            payload: delivery.payload.clone(),
            created_at: delivery.created_at,
            delivered_at: delivery.delivered_at,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InboxDto {
    pub token: String,
    pub url: String,
    #[serde(serialize_with = "ser_instant")]
    pub created_at: DateTime<Utc>,
}

impl From<&Inbox> for InboxDto {
    fn from(inbox: &Inbox) -> Self {
        Self {
            token: inbox.token.clone(),
            url: format!("{INBOX_SCHEME}{}", inbox.token),
            created_at: inbox.created_at,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InboxRequestDto {
    pub id: i64,
    #[serde(serialize_with = "ser_instant")]
    pub received_at: DateTime<Utc>,
    pub headers: serde_json::Map<String, serde_json::Value>,
    pub body: String,
}

/// `PageDto`: the content of one page and the paging numbers.
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Page<T> {
    pub content: Vec<T>,
    pub page_number: i64,
    pub page_size: i64,
    pub total_elements: i64,
    pub total_pages: i64,
}

/// Page number (negative clamped to 0) and size (clamped to 1-100), as the Java services clamp.
pub fn paging(page: i32, size: i32) -> (i64, i64) {
    (i64::from(page.max(0)), i64::from(size.clamp(1, 100)))
}

impl<T> Page<T> {
    pub fn new(content: Vec<T>, page: i64, size: i64, total: i64) -> Self {
        let total_pages = if size == 0 {
            1
        } else {
            (total + size - 1) / size
        };
        Self {
            content,
            page_number: page,
            page_size: size,
            total_elements: total,
            total_pages,
        }
    }
}

/// The token of an `inbox://` URL (case-insensitive scheme), or `None` for any other URL.
pub fn inbox_token(url: &str) -> Option<&str> {
    let prefix = url.get(..INBOX_SCHEME.len())?;
    prefix
        .eq_ignore_ascii_case(INBOX_SCHEME)
        .then(|| &url[INBOX_SCHEME.len()..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_tokens_are_read_case_insensitively() {
        assert_eq!(inbox_token("inbox://abc"), Some("abc"));
        assert_eq!(inbox_token("INBOX://abc"), Some("abc"));
        assert_eq!(inbox_token("https://abc"), None);
        assert_eq!(inbox_token("inbox:/"), None);
    }

    #[test]
    fn pages_count_their_totals() {
        let page = Page::new(vec![1, 2], 0, 2, 5);
        assert_eq!(page.total_pages, 3);
        assert_eq!(Page::<i32>::new(vec![], 0, 20, 0).total_pages, 0);
        assert_eq!(paging(-3, 500), (0, 100));
        assert_eq!(paging(2, 0), (2, 1));
    }

    use chrono::TimeZone;

    fn subscription(events: &str) -> Subscription {
        let at = Utc.with_ymd_and_hms(2026, 11, 10, 12, 0, 0).unwrap();
        Subscription {
            id: 7,
            username: "client".into(),
            url: "https://example.com/hook".into(),
            description: None,
            events: events.into(),
            secret: "enc".into(),
            active: true,
            consecutive_failures: 0,
            disabled_reason: None,
            created_at: at,
            updated_at: at + chrono::Duration::milliseconds(5),
        }
    }

    #[test]
    fn event_lists_are_trimmed_and_skip_blanks() {
        let subscription = subscription(" order.paid, ,order.created,");
        assert_eq!(subscription.event_list(), ["order.paid", "order.created"]);
        assert!(subscription.subscribes_to("order.created"));
        assert!(!subscription.subscribes_to("order"));
        assert!(!subscription.subscribes_to(""));
        assert_eq!(self::subscription("").event_list(), [] as [String; 0]);
    }

    #[test]
    fn subscription_json_hides_the_secret_unless_revealed() {
        let hidden =
            serde_json::to_string(&SubscriptionDto::from(&subscription("order.paid"), None))
                .unwrap();
        assert_eq!(
            hidden,
            r#"{"id":7,"username":"client","url":"https://example.com/hook","description":null,"events":["order.paid"],"active":true,"consecutiveFailures":0,"disabledReason":null,"createdAt":"2026-11-10T12:00:00Z","updatedAt":"2026-11-10T12:00:00.005Z"}"#
        );
        let revealed = SubscriptionDto::from(&subscription("order.paid"), Some("whsec_x".into()));
        let json = serde_json::to_value(&revealed).unwrap();
        assert_eq!(json["secret"], "whsec_x");
        assert!(!hidden.contains("enc"), "the stored secret never leaks");
    }

    #[test]
    fn delivery_json_writes_missing_values_as_null() {
        let at = Utc.with_ymd_and_hms(2026, 11, 10, 12, 0, 0).unwrap();
        let delivery = Delivery {
            id: uuid::Uuid::nil(),
            subscription_id: 7,
            event_id: uuid::Uuid::nil(),
            event_type: "order.paid".into(),
            payload: "{}".into(),
            status: PENDING.into(),
            attempts: 0,
            next_attempt_at: None,
            last_status_code: None,
            last_error: None,
            response_snippet: None,
            duration_ms: None,
            created_at: at,
            delivered_at: None,
            request_id: Some("r".into()),
            traceparent: None,
        };
        let json = serde_json::to_string(&DeliveryDto::from(&delivery)).unwrap();
        assert_eq!(
            json,
            r#"{"id":"00000000-0000-0000-0000-000000000000","subscriptionId":7,"eventId":"00000000-0000-0000-0000-000000000000","eventType":"order.paid","status":"PENDING","attempts":0,"nextAttemptAt":null,"lastStatusCode":null,"lastError":null,"responseSnippet":null,"durationMs":null,"payload":"{}","createdAt":"2026-11-10T12:00:00Z","deliveredAt":null}"#
        );
    }

    #[test]
    fn inboxes_are_shown_with_their_inbox_url() {
        let at = Utc.with_ymd_and_hms(2026, 11, 10, 12, 0, 0).unwrap();
        let inbox = Inbox {
            id: 1,
            token: "tok".into(),
            username: "client".into(),
            created_at: at,
        };
        assert_eq!(
            serde_json::to_string(&InboxDto::from(&inbox)).unwrap(),
            r#"{"token":"tok","url":"inbox://tok","createdAt":"2026-11-10T12:00:00Z"}"#
        );
    }

    #[test]
    fn pages_serialize_in_camel_case() {
        assert_eq!(
            serde_json::to_string(&Page::new(vec!["a"], 1, 1, 3)).unwrap(),
            r#"{"content":["a"],"pageNumber":1,"pageSize":1,"totalElements":3,"totalPages":3}"#
        );
    }

    #[test]
    fn page_totals_round_up() {
        assert_eq!(Page::<i32>::new(vec![], 0, 1, 1).total_pages, 1);
        assert_eq!(Page::<i32>::new(vec![], 0, 100, 100).total_pages, 1);
        assert_eq!(Page::<i32>::new(vec![], 0, 100, 101).total_pages, 2);
        assert_eq!(Page::<i32>::new(vec![], 0, 0, 5).total_pages, 1);
    }

    #[test]
    fn paging_clamps_extremes() {
        assert_eq!(paging(i32::MIN, i32::MIN), (0, 1));
        assert_eq!(paging(i32::MAX, i32::MAX), (i64::from(i32::MAX), 100));
        assert_eq!(paging(5, 50), (5, 50));
        assert_eq!(paging(0, 100), (0, 100));
        assert_eq!(paging(0, 1), (0, 1));
    }

    #[test]
    fn inbox_tokens_handle_short_and_multibyte_urls() {
        assert_eq!(inbox_token("inbox://"), Some(""));
        assert_eq!(inbox_token(""), None);
        assert_eq!(inbox_token("inbøx://x"), None);
        assert_eq!(inbox_token("ïnbox://x"), None);
        assert_eq!(inbox_token("InBoX://tök"), Some("tök"));
        assert_eq!(inbox_token(" inbox://x"), None);
    }

    #[test]
    fn delivery_statuses_are_the_three_states() {
        assert_eq!(DELIVERY_STATUSES, ["PENDING", "DELIVERED", "FAILED"]);
    }
}

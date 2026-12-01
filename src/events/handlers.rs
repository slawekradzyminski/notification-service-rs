//! The feed event handlers. They run inside the per-event transaction and register sends as
//! after-commit work. A malformed event is a [`EventError::Poison`].

use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::backend::FeedEvent;
use crate::emails::renderer::{self, Properties};
use crate::events::{AfterCommit, EventError, Events};
use crate::json;
use crate::webhooks::delivery_log::RecordError;
use crate::webhooks::event_types;

pub const NOTIFICATION_REQUESTED: &str = "notification.requested";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handler {
    Webhook,
    NotificationRequested,
}

/// Every wire name a handler consumes (sent as the feed's `types` filter).
pub fn types() -> Vec<String> {
    let mut types = event_types::wire_names();
    types.push(NOTIFICATION_REQUESTED.to_string());
    types
}

pub fn handler_for(event_type: &str) -> Option<Handler> {
    if event_type == NOTIFICATION_REQUESTED {
        Some(Handler::NotificationRequested)
    } else if event_types::FEED_TYPES
        .iter()
        .any(|(name, _)| *name == event_type)
    {
        Some(Handler::Webhook)
    } else {
        None
    }
}

pub async fn handle(
    handler: Handler,
    events: &Events,
    conn: &mut PgConnection,
    event: &FeedEvent,
) -> Result<AfterCommit, EventError> {
    match handler {
        Handler::Webhook => {
            let deliveries = events
                .webhooks
                .record_event(conn, event)
                .await
                .map_err(|error| match error {
                    RecordError::Database(error) => EventError::from(error),
                    RecordError::Malformed(message) => EventError::Poison(message),
                })?;
            Ok(AfterCommit {
                deliveries,
                emails: Vec::new(),
            })
        }
        Handler::NotificationRequested => notification_requested(events, conn, event).await,
    }
}

/// The parsed `notification.requested` data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub request_id: Uuid,
    pub template: String,
    pub recipient_email: String,
    pub recipient_name: Option<String>,
    pub properties: Properties,
}

fn poison(message: impl Into<String>) -> EventError {
    EventError::Poison(message.into())
}

fn text<'a>(data: &'a serde_json::Map<String, Value>, field: &str) -> Result<&'a str, EventError> {
    match data.get(field) {
        Some(Value::String(value)) => Ok(value),
        _ => Err(poison(format!(
            "notification.requested event has no {field}"
        ))),
    }
}

/// Jackson's `asString()`: strings as they are, numbers and booleans as text, containers empty.
fn as_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => json::plain_number(&number.to_string()),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => "null".into(),
        Value::Array(_) | Value::Object(_) => String::new(),
    }
}

/// `{requestId, template, recipientEmail, recipientName, properties{...}}`.
///
/// # Errors
///
/// A poison error naming what is missing or malformed.
pub fn request(event: &FeedEvent) -> Result<Request, EventError> {
    let Some(Value::Object(data)) = &event.data else {
        return Err(poison("notification.requested event has no data"));
    };
    let request_id = text(data, "requestId")?;
    let request_id = Uuid::parse_str(request_id)
        .map_err(|_| poison(format!("Invalid UUID string: {request_id}")))?;
    let template = text(data, "template")?;
    if !renderer::TEMPLATES.contains(&template) {
        return Err(poison(format!(
            "notification.requested has an unknown template {template}"
        )));
    }
    let recipient_email = text(data, "recipientEmail")?;
    if recipient_email.trim().is_empty() {
        return Err(poison("notification.requested event has no recipientEmail"));
    }
    let recipient_name = match data.get("recipientName") {
        None | Some(Value::Null) => None,
        Some(value) => Some(as_text(value)),
    };
    let properties = match data.get("properties") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Object(entries)) => entries
            .iter()
            .filter(|(_, value)| !value.is_null())
            .map(|(key, value)| (key.clone(), as_text(value)))
            .collect(),
        Some(_) => return Err(poison("notification.requested properties is not an object")),
    };
    Ok(Request {
        request_id,
        template: template.to_string(),
        recipient_email: recipient_email.to_string(),
        recipient_name,
        properties,
    })
}

/// Renders the email for the event's `username` (the recipient's full name is only the fallback
/// owner), records it QUEUED and sends it after the commit.
async fn notification_requested(
    events: &Events,
    conn: &mut PgConnection,
    event: &FeedEvent,
) -> Result<AfterCommit, EventError> {
    let request = request(event)?;
    let owner = event
        .username
        .clone()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| request.recipient_name.clone())
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| {
            poison("notification.requested event has neither username nor recipientName")
        })?;
    let email = renderer::render(
        &owner,
        &request.recipient_email,
        &request.template,
        &request.properties,
    )
    .map_err(EventError::Poison)?;
    let event_id = event
        .id
        .ok_or_else(|| poison("notification.requested event has no id"))?;
    let recorded = events
        .emails
        .record(conn, request.request_id, event_id, &owner, &email)
        .await?;
    let Some(id) = recorded else {
        tracing::info!(
            "{} email {} was already recorded",
            request.template,
            request.request_id
        );
        return Ok(AfterCommit::default());
    };
    tracing::info!("Queued {} email {id} for {owner}", request.template);
    Ok(AfterCommit {
        deliveries: Vec::new(),
        emails: vec![id],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(data: Value, username: Option<&str>) -> FeedEvent {
        FeedEvent {
            sequence: 2,
            id: Some(Uuid::nil()),
            event_type: Some(NOTIFICATION_REQUESTED.into()),
            occurred_at: Some("2026-11-10T12:00:01Z".into()),
            order_id: Some(101),
            username: username.map(str::to_string),
            data: Some(data),
            request_id: None,
            trace_id: None,
            span_id: None,
        }
    }

    #[test]
    fn the_handlers_consume_the_contract_types() {
        let mut sorted = types();
        sorted.sort();
        assert_eq!(
            sorted.join(","),
            "notification.requested,order.cancelled,order.created,order.paid,order.reservation-expired,\
             payment.failed,refund.booked,shipment.delivered,shipment.shipped"
        );
        assert_eq!(handler_for("card-refund.requested"), None);
    }

    #[test]
    fn a_request_is_parsed_with_plain_numbers_and_without_nulls() {
        // Parsed from text: the json! macro would turn 40.00 into the float 40.0.
        let data: Value = serde_json::from_str(
            r#"{"requestId": "00000000-0000-0000-0000-00000000a002", "template": "PAYMENT_RECEIVED",
                "recipientEmail": "c@x.io", "recipientName": "Client",
                "properties": {"amount": 40.00, "orderId": 101, "skip": null, "flag": true}}"#,
        )
        .unwrap();
        let parsed = request(&event(data, Some("client"))).unwrap();
        assert_eq!(parsed.template, "PAYMENT_RECEIVED");
        assert_eq!(
            parsed.properties,
            vec![
                ("amount".to_string(), "40.00".to_string()),
                ("orderId".to_string(), "101".to_string()),
                ("flag".to_string(), "true".to_string()),
            ]
        );
    }

    #[test]
    fn malformed_requests_are_poison() {
        let base = json!({"requestId": "00000000-0000-0000-0000-00000000a002", "template": "PAYMENT_RECEIVED",
                          "recipientEmail": "c@x.io"});
        let cases = [
            (json!(null), "notification.requested event has no data"),
            (
                json!({"template": "X"}),
                "notification.requested event has no requestId",
            ),
            (
                json!({"requestId": "nope", "template": "X"}),
                "Invalid UUID string: nope",
            ),
            (
                json!({"requestId": "00000000-0000-0000-0000-00000000a002", "template": "PASSWORD_RESET_REQUESTED", "recipientEmail": "c@x.io"}),
                "notification.requested has an unknown template PASSWORD_RESET_REQUESTED",
            ),
            (
                json!({"requestId": "00000000-0000-0000-0000-00000000a002", "template": "PAYMENT_RECEIVED", "recipientEmail": " "}),
                "notification.requested event has no recipientEmail",
            ),
        ];
        for (data, message) in cases {
            assert_eq!(
                request(&event(data, Some("c"))),
                Err(EventError::Poison(message.into()))
            );
        }
        let mut bad_properties = base;
        bad_properties["properties"] = json!([1]);
        assert_eq!(
            request(&event(bad_properties, Some("c"))),
            Err(EventError::Poison(
                "notification.requested properties is not an object".into()
            ))
        );
    }

    const REQUEST_ID: &str = "00000000-0000-0000-0000-00000000a002";

    fn valid(extra: &Value) -> Value {
        let mut data = json!({"requestId": REQUEST_ID, "template": "ORDER_DELIVERED",
                              "recipientEmail": "c@x.io"});
        for (key, value) in extra.as_object().unwrap() {
            data[key] = value.clone();
        }
        data
    }

    #[test]
    fn every_feed_type_goes_to_the_webhook_handler() {
        for (name, _) in event_types::FEED_TYPES {
            assert_eq!(handler_for(name), Some(Handler::Webhook), "{name}");
        }
        assert_eq!(
            handler_for(NOTIFICATION_REQUESTED),
            Some(Handler::NotificationRequested)
        );
        assert_eq!(handler_for("webhook.ping"), None);
        assert_eq!(handler_for(""), None);
        assert_eq!(handler_for("ORDER.PAID"), None);
    }

    #[test]
    fn a_minimal_request_has_no_name_and_no_properties() {
        let parsed = request(&event(valid(&json!({})), None)).unwrap();
        assert_eq!(parsed.request_id, Uuid::parse_str(REQUEST_ID).unwrap());
        assert_eq!(parsed.recipient_email, "c@x.io");
        assert_eq!(parsed.recipient_name, None);
        assert_eq!(parsed.properties, Vec::new());
        let explicit_nulls = request(&event(
            valid(&json!({"recipientName": null, "properties": null})),
            None,
        ))
        .unwrap();
        assert_eq!(explicit_nulls.recipient_name, None);
        assert_eq!(explicit_nulls.properties, Vec::new());
    }

    #[test]
    fn scalar_values_become_text_and_containers_empty_text() {
        let data: Value = serde_json::from_str(&format!(
            r#"{{"requestId":"{REQUEST_ID}","template":"ORDER_DELIVERED","recipientEmail":"c@x.io",
                "recipientName":42,
                "properties":{{"exp":1.5E2,"neg":-0.50,"list":[1],"map":{{"a":1}},"no":false,"s":"x"}}}}"#
        ))
        .unwrap();
        let parsed = request(&event(data, None)).unwrap();
        assert_eq!(parsed.recipient_name.as_deref(), Some("42"));
        assert_eq!(
            parsed.properties,
            vec![
                ("exp".to_string(), "150".to_string()),
                ("neg".to_string(), "-0.50".to_string()),
                ("list".to_string(), String::new()),
                ("map".to_string(), String::new()),
                ("no".to_string(), "false".to_string()),
                ("s".to_string(), "x".to_string()),
            ]
        );
    }

    #[test]
    fn required_fields_must_be_strings() {
        for (field, value) in [
            ("requestId", json!(1)),
            ("template", json!(["ORDER_DELIVERED"])),
            ("recipientEmail", json!(null)),
        ] {
            let mut data = valid(&json!({}));
            data[field] = value;
            assert_eq!(
                request(&event(data, None)),
                Err(EventError::Poison(format!(
                    "notification.requested event has no {field}"
                ))),
                "{field}"
            );
        }
    }

    #[test]
    fn templates_are_case_sensitive_and_request_ids_uuids() {
        assert_eq!(
            request(&event(valid(&json!({"template": "order_delivered"})), None)),
            Err(EventError::Poison(
                "notification.requested has an unknown template order_delivered".into()
            ))
        );
        assert_eq!(
            request(&event(valid(&json!({"requestId": ""})), None)),
            Err(EventError::Poison("Invalid UUID string: ".into()))
        );
    }

    #[test]
    fn data_that_is_not_an_object_is_missing() {
        for data in [json!([]), json!("x"), json!(1)] {
            assert_eq!(
                request(&event(data, None)),
                Err(EventError::Poison(
                    "notification.requested event has no data".into()
                ))
            );
        }
        let mut no_data = event(json!({}), None);
        no_data.data = None;
        assert!(request(&no_data).is_err());
    }

    #[test]
    fn properties_must_be_an_object() {
        for properties in [json!("x"), json!(1), json!(true)] {
            assert_eq!(
                request(&event(valid(&json!({ "properties": properties })), None)),
                Err(EventError::Poison(
                    "notification.requested properties is not an object".into()
                ))
            );
        }
    }
}

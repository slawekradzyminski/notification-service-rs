//! Webhook bodies `{"id","type","createdAt","data"}`: a fixed field order, `data` keys sorted, so
//! the same event always produces the same bytes. A body built from a feed event is byte for byte
//! the body backend 3.20.1 built from the in-process event: the event id, the `occurredAt` instant
//! truncated to milliseconds, and `data` with its exact decimals in plain notation.

use chrono::{DateTime, DurationRound, Utc};
use serde_json::{Map, Value, json};

use crate::backend::FeedEvent;
use crate::json;
use crate::webhooks::event_types::PING;

/// The body of a feed event.
///
/// # Errors
///
/// An event without id, type or a parseable `occurredAt`, or whose `data` is not an object.
pub fn for_event(event: &FeedEvent) -> Result<String, String> {
    let (Some(id), Some(event_type), Some(occurred_at)) =
        (event.id, &event.event_type, &event.occurred_at)
    else {
        return Err("Feed event lacks id, type or occurredAt".into());
    };
    let created_at = json::parse_instant(occurred_at)
        .ok_or_else(|| format!("Text '{occurred_at}' could not be parsed"))?;
    let data = match &event.data {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(entries)) => entries.clone(),
        Some(_) => return Err("Feed event data is not an object".into()),
    };
    Ok(body(&id.to_string(), event_type, &created_at, data))
}

pub fn ping(event_id: &uuid::Uuid, created_at: &DateTime<Utc>, subscription_id: i64) -> String {
    let mut data = Map::new();
    data.insert("subscriptionId".into(), json!(subscription_id));
    data.insert("message".into(), json!("Webhook test from Awesome Testing"));
    body(&event_id.to_string(), PING, created_at, data)
}

fn body(
    id: &str,
    event_type: &str,
    created_at: &DateTime<Utc>,
    data: Map<String, Value>,
) -> String {
    let mut entries: Vec<(String, Value)> = data.into_iter().collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let sorted: Map<String, Value> = entries
        .into_iter()
        .map(|(key, value)| (key, json::plain_numbers(&value)))
        .collect();
    let millis = created_at
        .duration_trunc(chrono::Duration::milliseconds(1))
        .unwrap_or(*created_at);
    let mut envelope = Map::new();
    envelope.insert("id".into(), json!(id));
    envelope.insert("type".into(), json!(event_type));
    envelope.insert("createdAt".into(), json!(json::instant(&millis)));
    envelope.insert("data".into(), Value::Object(sorted));
    Value::Object(envelope).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn event(data: Option<Value>) -> FeedEvent {
        FeedEvent {
            sequence: 1,
            id: Some(uuid::uuid!("6a1f0f57-0f7c-4bb4-8a43-2f9d8f7e8c11")),
            event_type: Some("order.created".into()),
            occurred_at: Some("2026-11-10T20:40:33.120Z".into()),
            order_id: Some(1),
            username: Some("client".into()),
            data,
            request_id: None,
            trace_id: None,
            span_id: None,
        }
    }

    #[test]
    fn a_body_built_from_the_feed_is_byte_for_byte_the_backends_body() {
        let data: Value = serde_json::from_str(
            r#"{"totalAmount":40.00,"status":"PENDING","orderId":1,"items":[{"qty":2,"price":9.90}]}"#,
        )
        .unwrap();
        assert_eq!(
            for_event(&event(Some(data))).unwrap(),
            r#"{"id":"6a1f0f57-0f7c-4bb4-8a43-2f9d8f7e8c11","type":"order.created","createdAt":"2026-11-10T20:40:33.120Z","data":{"items":[{"qty":2,"price":9.90}],"orderId":1,"status":"PENDING","totalAmount":40.00}}"#
        );
    }

    #[test]
    fn events_without_data_have_an_empty_data_object() {
        assert!(for_event(&event(None)).unwrap().ends_with(r#""data":{}}"#));
        assert!(
            for_event(&event(Some(Value::Null)))
                .unwrap()
                .ends_with(r#""data":{}}"#)
        );
    }

    #[test]
    fn malformed_events_are_rejected() {
        assert!(for_event(&event(Some(json!([1])))).is_err());
        let mut no_id = event(None);
        no_id.id = None;
        assert!(for_event(&no_id).is_err());
        let mut bad_time = event(None);
        bad_time.occurred_at = Some("yesterday".into());
        assert!(for_event(&bad_time).is_err());
    }

    #[test]
    fn pings_name_the_subscription_with_millisecond_timestamps() {
        let at = Utc.timestamp_opt(1_794_346_833, 120_456_000).unwrap();
        let id = uuid::uuid!("00000000-0000-0000-0000-000000000001");
        assert_eq!(
            ping(&id, &at, 7),
            r#"{"id":"00000000-0000-0000-0000-000000000001","type":"webhook.ping","createdAt":"2026-11-10T21:40:33.120Z","data":{"message":"Webhook test from Awesome Testing","subscriptionId":7}}"#
        );
        let whole = Utc.timestamp_opt(1_794_346_833, 0).unwrap();
        assert!(ping(&id, &whole, 7).contains(r#""createdAt":"2026-11-10T21:40:33Z""#));
    }

    #[test]
    fn only_top_level_data_keys_are_sorted() {
        let data = json!({"z": {"b": 1, "a": 2}, "a": 0});
        assert!(
            for_event(&event(Some(data)))
                .unwrap()
                .ends_with(r#""data":{"a":0,"z":{"b":1,"a":2}}}"#)
        );
    }

    #[test]
    fn offsets_become_utc_and_sub_milliseconds_are_dropped() {
        let mut shifted = event(None);
        shifted.occurred_at = Some("2026-11-10T21:40:33.120999+01:00".into());
        assert!(
            for_event(&shifted)
                .unwrap()
                .contains(r#""createdAt":"2026-11-10T20:40:33.120Z""#)
        );
    }

    #[test]
    fn exponent_decimals_are_written_plain() {
        let data: Value = serde_json::from_str(r#"{"amount":1.5E1,"tax":2E-2}"#).unwrap();
        assert!(
            for_event(&event(Some(data)))
                .unwrap()
                .ends_with(r#""data":{"amount":15,"tax":0.02}}"#)
        );
    }

    #[test]
    fn unicode_data_is_kept_verbatim() {
        let body = for_event(&event(Some(json!({"name": "Zażółć 😀"})))).unwrap();
        assert!(body.contains(r#""name":"Zażółć 😀""#), "{body}");
    }

    #[test]
    fn each_required_field_is_checked() {
        let mut no_type = event(None);
        no_type.event_type = None;
        assert_eq!(
            for_event(&no_type).unwrap_err(),
            "Feed event lacks id, type or occurredAt"
        );
        let mut no_time = event(None);
        no_time.occurred_at = None;
        assert!(for_event(&no_time).is_err());
        let mut bad_time = event(None);
        bad_time.occurred_at = Some("yesterday".into());
        assert_eq!(
            for_event(&bad_time).unwrap_err(),
            "Text 'yesterday' could not be parsed"
        );
        for data in [json!("text"), json!(1), json!(true)] {
            assert_eq!(
                for_event(&event(Some(data))).unwrap_err(),
                "Feed event data is not an object"
            );
        }
    }

    #[test]
    fn the_same_event_always_gives_the_same_bytes() {
        let data = json!({"b": 1, "a": [1, 2]});
        assert_eq!(
            for_event(&event(Some(data.clone()))).unwrap(),
            for_event(&event(Some(data))).unwrap()
        );
    }

    #[test]
    fn bodies_are_valid_json_with_four_fields() {
        let body: Value = serde_json::from_str(&for_event(&event(None)).unwrap()).unwrap();
        let keys: Vec<&String> = body.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["id", "type", "createdAt", "data"]);
    }
}

//! The broker half of the event transport (`EVENTS_TRANSPORT=broker`): consumers on this
//! service's queue `<address>::<address>.notification-service`. Each message body is one feed
//! event. A message whose handling succeeds is accepted; any failure (a body that does not parse,
//! a malformed event, a handler or database error) answers `modified` with `delivery-failed`, the
//! AMQP equivalent of a JMS rollback: Artemis redelivers it after 1, 2, 4 and 8 seconds and then
//! moves it to `DLQ.<queue>`. A valid `traceparent` property (the relay's publish span) becomes
//! the parent of the `process <type>` span. Consumers reconnect every 5 seconds.

use std::sync::Arc;
use std::time::Duration;

use fe2o3_amqp::Receiver;
use fe2o3_amqp::link::receiver::CreditMode;
use fe2o3_amqp::types::messaging::{Body, Modified};
use fe2o3_amqp::types::primitives::{SimpleValue, Value};

use crate::amqp::BrokerError;
use crate::backend::FeedEvent;
use crate::config::BrokerConfig;
use crate::correlation;
use crate::events::{CONSUMER, Events};

pub const RECOVERY_INTERVAL: Duration = Duration::from_secs(5);

/// `<address>::<address>.<consumer>`: this service's queue by its fully qualified name.
pub fn queue_of(address: &str) -> String {
    format!("{address}::{address}.{CONSUMER}")
}

/// The event of a message body, with the publish span of a valid `traceparent` as its parent.
///
/// # Errors
///
/// A body that is not a feed event with an id and a type.
pub fn parse(body: &str, traceparent: Option<&str>) -> Result<FeedEvent, String> {
    let mut event: FeedEvent = serde_json::from_str(body)
        .map_err(|e| format!("Event message is not a feed event: {e}"))?;
    if event.id.is_none() || event.event_type.is_none() {
        return Err("Event message has no id or type".into());
    }
    if let Some(parent) = correlation::parse_traceparent(traceparent) {
        event.trace_id = Some(parent.trace_id);
        event.span_id = Some(parent.parent_id);
    }
    Ok(event)
}

/// Starts `concurrency` consumers that keep reconnecting until the process ends.
pub fn start(events: &Arc<Events>, config: &BrokerConfig, address: &str, concurrency: usize) {
    let queue = queue_of(address);
    for index in 0..concurrency.max(1) {
        let events = Arc::clone(events);
        let config = config.clone();
        let queue = queue.clone();
        // A panic while handling a message restarts the consumer; the unsettled message is
        // redelivered by the broker.
        let name = format!("Event broker consumer {index} on {queue}");
        crate::supervise::supervise(name, move || {
            let events = Arc::clone(&events);
            let config = config.clone();
            let queue = queue.clone();
            async move {
                let mut reported = false;
                loop {
                    match Box::pin(consume(&events, &config, &queue, index)).await {
                        Ok(()) => reported = false,
                        Err(error) => {
                            if !reported {
                                tracing::warn!(
                                    "Event broker listener on {queue} lost its connection ({error}); \
                                     reconnecting every {} s",
                                    RECOVERY_INTERVAL.as_secs()
                                );
                                reported = true;
                            }
                        }
                    }
                    tokio::time::sleep(RECOVERY_INTERVAL).await;
                }
            }
        });
    }
}

async fn consume(
    events: &Events,
    config: &BrokerConfig,
    queue: &str,
    index: usize,
) -> Result<(), BrokerError> {
    let (mut connection, mut session) = crate::amqp::open(config, CONSUMER).await?;
    // One message at a time, like a transacted JMS consumer: the message group of an order stays
    // in sequence and a failed message is redelivered before the next one.
    let mut receiver = Receiver::builder()
        .name(format!("{CONSUMER}-events-{index}"))
        .source(queue)
        .credit_mode(CreditMode::Auto(1))
        .attach(&mut session)
        .await
        .map_err(|source| BrokerError::AttachReceiver {
            queue: queue.to_string(),
            source: Box::new(source),
        })?;
    tracing::info!("Event broker listener started on {queue}");
    let result = loop {
        let delivery = match receiver.recv::<Body<Value>>().await {
            Ok(delivery) => delivery,
            Err(error) => break Err(BrokerError::Receive(Box::new(error))),
        };
        let traceparent = delivery
            .message()
            .application_properties
            .as_ref()
            .and_then(|props| props.get("traceparent"))
            .and_then(|value| match value {
                SimpleValue::String(text) => Some(text.clone()),
                _ => None,
            });
        let body = match delivery.body() {
            Body::Value(value) => match &value.0 {
                Value::String(text) => Ok(text.clone()),
                _ => Err("Event message is not a text message".to_string()),
            },
            _ => Err("Event message is not a text message".to_string()),
        };
        let outcome = match body.and_then(|body| parse(&body, traceparent.as_deref())) {
            Ok(event) => Box::pin(events.process_delivered(&event))
                .await
                .map(|_| ())
                .map_err(|error| error.message().to_string()),
            Err(error) => Err(error),
        };
        let settled = match outcome {
            Ok(()) => receiver.accept(&delivery).await,
            Err(cause) => {
                tracing::warn!("Event message rolled back for redelivery: {cause}");
                receiver
                    .modify(
                        &delivery,
                        Modified {
                            delivery_failed: Some(true),
                            undeliverable_here: None,
                            message_annotations: None,
                        },
                    )
                    .await
            }
        };
        if let Err(error) = settled {
            break Err(BrokerError::Settle(Box::new(error)));
        }
    };
    let _ = receiver.close().await;
    let _ = session.end().await;
    let _ = connection.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_queue_is_addressed_by_its_fully_qualified_name() {
        assert_eq!(
            queue_of("awesome.commerce.events"),
            "awesome.commerce.events::awesome.commerce.events.notification-service"
        );
    }

    #[test]
    fn a_valid_traceparent_becomes_the_parent() {
        let body = r#"{"sequence":42,"id":"7c9e6679-7425-40de-944b-e07fc1f90ae7","type":"order.cancelled",
            "occurredAt":"2026-11-15T10:00:00.000Z","orderId":17,"username":"client",
            "data":{"orderId":17},"requestId":"r","traceId":"4bf92f3577b34da6a3ce929d0e0e4736","spanId":"00f067aa0ba902b7"}"#;
        let plain = parse(body, None).unwrap();
        assert_eq!(plain.span_id.as_deref(), Some("00f067aa0ba902b7"));
        let parented = parse(
            body,
            Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
        )
        .unwrap();
        assert_eq!(
            parented.trace_id.as_deref(),
            Some("0af7651916cd43dd8448eb211c80319c")
        );
        assert_eq!(parented.span_id.as_deref(), Some("b7ad6b7169203331"));
        assert_eq!(parse(body, Some("bogus")).unwrap(), plain);
    }

    #[test]
    fn bodies_that_are_not_events_fail() {
        assert!(parse("not json", None).is_err());
        assert!(parse(r#"{"sequence":1}"#, None).is_err());
    }

    const ID: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";

    #[test]
    fn events_need_an_id_and_a_type() {
        assert_eq!(
            parse(&format!(r#"{{"id":"{ID}"}}"#), None).unwrap_err(),
            "Event message has no id or type"
        );
        assert_eq!(
            parse(r#"{"type":"order.paid"}"#, None).unwrap_err(),
            "Event message has no id or type"
        );
        assert!(
            parse(r#"{"id":"nope","type":"order.paid"}"#, None)
                .unwrap_err()
                .starts_with("Event message is not a feed event: ")
        );
        assert!(parse("", None).is_err());
        assert!(parse("[]", None).is_err());
    }

    #[test]
    fn a_minimal_event_is_enough() {
        let event = parse(&format!(r#"{{"id":"{ID}","type":"order.paid"}}"#), None).unwrap();
        assert_eq!(event.type_name(), "order.paid");
        assert_eq!(event.sequence, 0);
        assert!(event.data.is_none() && event.trace_id.is_none());
    }

    #[test]
    fn an_invalid_traceparent_keeps_the_events_own_ids() {
        let body = format!(
            r#"{{"id":"{ID}","type":"order.paid","traceId":"4bf92f3577b34da6a3ce929d0e0e4736","spanId":"00f067aa0ba902b7"}}"#
        );
        for header in [
            "00-00000000000000000000000000000000-b7ad6b7169203331-01",
            "00-0AF7651916CD43DD8448EB211C80319C-b7ad6b7169203331-01",
            "",
        ] {
            let event = parse(&body, Some(header)).unwrap();
            assert_eq!(
                event.trace_id.as_deref(),
                Some("4bf92f3577b34da6a3ce929d0e0e4736"),
                "{header}"
            );
        }
    }

    #[test]
    fn queue_names_follow_any_address() {
        assert_eq!(queue_of("a"), "a::a.notification-service");
        assert_eq!(queue_of(""), "::.notification-service");
    }
}

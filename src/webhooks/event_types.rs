//! Event types a subscription may name: the wire name of every backend commerce event offered to
//! webhooks (internal service events such as `card-refund.requested` and `notification.requested`
//! are not) plus `webhook.ping`. Same list, order and descriptions as backend 3.20.1, with
//! `order.reservation-expired` (backend 3.21.0) added.

use serde::Serialize;

pub const PING: &str = "webhook.ping";

/// Webhook-eligible feed types, in the order `GET /api/v1/webhooks/event-types` lists them.
pub const FEED_TYPES: &[(&str, &str)] = &[
    ("order.created", "An order was placed"),
    ("order.paid", "An order was paid"),
    ("order.cancelled", "An order was cancelled"),
    ("shipment.shipped", "An order was shipped"),
    ("shipment.delivered", "An order was delivered"),
    ("refund.booked", "A refund was booked for an order"),
    ("payment.failed", "A payment attempt failed"),
    (
        "order.reservation-expired",
        "The stock reservation of an unpaid order expired",
    ),
];

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct EventTypeDto {
    pub name: &'static str,
    pub description: &'static str,
}

pub fn all() -> Vec<EventTypeDto> {
    FEED_TYPES
        .iter()
        .map(|(name, description)| EventTypeDto { name, description })
        .chain(std::iter::once(EventTypeDto {
            name: PING,
            description: "Sent by POST /api/v1/webhooks/{id}/test",
        }))
        .collect()
}

/// Distinct trimmed names in request order.
///
/// # Errors
///
/// Names the first unknown one, with the allowed list.
pub fn normalize(requested: &[Option<String>]) -> Result<Vec<String>, String> {
    let known: Vec<&str> = all().iter().map(|t| t.name).collect();
    let mut result: Vec<String> = Vec::new();
    for name in requested {
        let trimmed = name.as_deref().unwrap_or_default().trim();
        if !known.contains(&trimmed) {
            return Err(format!(
                "Unknown event type '{trimmed}'. Allowed: {}",
                known.join(", ")
            ));
        }
        if !result.iter().any(|existing| existing == trimmed) {
            result.push(trimmed.to_string());
        }
    }
    Ok(result)
}

/// The feed types consumed for webhooks (everything but the ping).
pub fn wire_names() -> Vec<String> {
    FEED_TYPES
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_every_commerce_wire_name_and_ping() {
        let names: Vec<&str> = all().iter().map(|t| t.name).collect();
        assert_eq!(
            names,
            [
                "order.created",
                "order.paid",
                "order.cancelled",
                "shipment.shipped",
                "shipment.delivered",
                "refund.booked",
                "payment.failed",
                "order.reservation-expired",
                "webhook.ping"
            ]
        );
    }

    #[test]
    fn internal_service_events_cannot_be_subscribed() {
        for internal in [
            "card-refund.requested",
            "notification.requested",
            "stock.restore-requested",
        ] {
            assert!(normalize(&[Some(internal.into())]).is_err());
        }
    }

    #[test]
    fn normalizes_to_distinct_trimmed_names_in_request_order() {
        let names = normalize(&[
            Some(" order.paid".into()),
            Some("order.created".into()),
            Some("order.paid ".into()),
        ])
        .unwrap();
        assert_eq!(names, ["order.paid", "order.created"]);
    }

    #[test]
    fn rejects_unknown_names() {
        let error = normalize(&[Some("order.exploded".into())]).unwrap_err();
        assert!(error.starts_with("Unknown event type 'order.exploded'. Allowed: order.created, "));
        assert!(
            normalize(&[None])
                .unwrap_err()
                .starts_with("Unknown event type ''.")
        );
    }
}

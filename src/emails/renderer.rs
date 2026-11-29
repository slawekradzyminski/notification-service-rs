//! The commerce emails, moved unchanged from backend 3.20.1. The backend sends only a template
//! name and its properties (`notification.requested`); the JMS consumer only delivers the subject
//! and body rendered here. `username` is the greeting name and the `username` property.

use serde::Serialize;

/// The commerce templates (the account ones stay in the backend).
pub const TEMPLATES: &[&str] = &[
    "BACK_IN_STOCK",
    "ORDER_SHIPPED",
    "ORDER_DELIVERED",
    "RETURN_UPDATED",
    "PAYMENT_RECEIVED",
    "PAYMENT_FAILED",
    "SHIPMENT_OUT_FOR_DELIVERY",
    "SHIPMENT_DELIVERY_FAILED",
    "LOYALTY_POINTS_EARNED",
    "GIFT_CARD_ISSUED",
];

const DEFAULT_CURRENCY: &str = "USD";

/// An email as the backend's `EmailDto`: the JSON of the JMS message and of the local outbox.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Email {
    pub to: String,
    pub subject: String,
    pub message: String,
    pub template: String,
    pub properties: Properties,
}

/// Template properties in their source order.
pub type Properties = Vec<(String, String)>;

/// Serialises properties as a JSON object, keeping their order.
pub fn properties_json(properties: &Properties) -> serde_json::Value {
    serde_json::Value::Object(
        properties
            .iter()
            .map(|(key, value)| (key.clone(), serde_json::Value::String(value.clone())))
            .collect(),
    )
}

impl Email {
    pub fn to_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert("to".into(), self.to.clone().into());
        map.insert("subject".into(), self.subject.clone().into());
        map.insert("message".into(), self.message.clone().into());
        map.insert("template".into(), self.template.clone().into());
        map.insert("properties".into(), properties_json(&self.properties));
        serde_json::Value::Object(map)
    }
}

fn required(template: &str) -> Option<&'static [&'static str]> {
    Some(match template {
        "ORDER_SHIPPED" | "SHIPMENT_OUT_FOR_DELIVERY" | "SHIPMENT_DELIVERY_FAILED" => {
            &["orderId", "carrier", "trackingNumber"]
        }
        "ORDER_DELIVERED" => &["orderId"],
        "RETURN_UPDATED" => &["returnId", "orderId", "status"],
        "BACK_IN_STOCK" => &["productId", "productName"],
        "PAYMENT_RECEIVED" => &["orderId", "amount"],
        "PAYMENT_FAILED" => &["orderId", "failureCode"],
        "LOYALTY_POINTS_EARNED" => &["points", "balance"],
        "GIFT_CARD_ISSUED" => &["code", "amount"],
        _ => return None,
    })
}

fn get<'a>(properties: &'a Properties, name: &str) -> Option<&'a str> {
    properties
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn blank(value: Option<&str>) -> bool {
    value.is_none_or(|v| v.trim().is_empty())
}

/// Rejects missing template properties, before anything is queued.
///
/// # Errors
///
/// `properties.<name> is required for <TEMPLATE>`, or an unknown template.
pub fn validate(template: &str, properties: &Properties) -> Result<(), String> {
    let names =
        required(template).ok_or_else(|| format!("No customer email template {template}"))?;
    for name in names {
        if blank(get(properties, name)) {
            return Err(format!("properties.{name} is required for {template}"));
        }
    }
    Ok(())
}

/// # Errors
///
/// See [`validate`].
#[expect(
    clippy::too_many_lines,
    reason = "one arm per template, as the Java switch"
)]
pub fn render(
    username: &str,
    recipient_email: &str,
    template: &str,
    source: &Properties,
) -> Result<Email, String> {
    validate(template, source)?;
    let mut properties = source.clone();
    match properties.iter_mut().find(|(key, _)| key == "username") {
        Some(entry) => entry.1 = username.to_string(),
        None => properties.push(("username".into(), username.into())),
    }
    let p = |name: &str| get(&properties, name).unwrap_or("null").to_string();
    let order_id = p("orderId");
    let currency = || {
        let currency = get(&properties, "currency");
        if blank(currency) {
            DEFAULT_CURRENCY.to_string()
        } else {
            currency.unwrap_or_default().to_string()
        }
    };
    let (subject, message) = match template {
        "ORDER_SHIPPED" => (
            format!("Order #{order_id} has shipped"),
            format!(
                "Hi {username},\n\nYour order #{order_id} is on its way with {}. Tracking number: {}.",
                p("carrier"),
                p("trackingNumber")
            ),
        ),
        "ORDER_DELIVERED" => (
            format!("Order #{order_id} was delivered"),
            format!(
                "Hi {username},\n\nYour order #{order_id} was delivered. You can now review the products and request a return within 30 days."
            ),
        ),
        "RETURN_UPDATED" => {
            let refund = if blank(get(&properties, "refundAmount")) {
                String::new()
            } else {
                format!(" Refund: {}.", p("refundAmount"))
            };
            let note = if blank(get(&properties, "note")) {
                String::new()
            } else {
                format!(" Note: {}", p("note"))
            };
            (
                format!("Return #{} is {}", p("returnId"), p("status")),
                format!(
                    "Hi {username},\n\nYour return #{} for order #{order_id} is now {}.{refund}{note}",
                    p("returnId"),
                    p("status")
                ),
            )
        }
        "BACK_IN_STOCK" => {
            let product = p("productName");
            (
                format!("{product} is back in stock"),
                format!(
                    "Hi {username},\n\n{product} from your wishlist is available again. Order soon, stock is limited."
                ),
            )
        }
        "PAYMENT_RECEIVED" => (
            format!("Payment received for order #{order_id}"),
            format!(
                "Hi {username},\n\nWe received your payment of {} {} for order #{order_id}. We will let you know when it ships.",
                p("amount"),
                currency()
            ),
        ),
        "PAYMENT_FAILED" => {
            let reason = if blank(get(&properties, "failureMessage")) {
                p("failureCode")
            } else {
                p("failureMessage")
            };
            (
                format!("Payment for order #{order_id} failed"),
                format!(
                    "Hi {username},\n\nThe payment for order #{order_id} failed: {reason}. Your order is still waiting for payment, so you can try again with another card."
                ),
            )
        }
        "SHIPMENT_OUT_FOR_DELIVERY" => (
            format!("Order #{order_id} is out for delivery"),
            format!(
                "Hi {username},\n\nYour order #{order_id} is out for delivery with {} today. Tracking number: {}.",
                p("carrier"),
                p("trackingNumber")
            ),
        ),
        "SHIPMENT_DELIVERY_FAILED" => (
            format!("Delivery of order #{order_id} failed"),
            format!(
                "Hi {username},\n\n{} could not deliver your order #{order_id}. The courier will try again. Tracking number: {}.",
                p("carrier"),
                p("trackingNumber")
            ),
        ),
        "LOYALTY_POINTS_EARNED" => {
            let points = p("points");
            let for_order = if blank(get(&properties, "orderId")) {
                String::new()
            } else {
                format!(" for order #{order_id}")
            };
            (
                format!("You earned {points} loyalty points"),
                format!(
                    "Hi {username},\n\nYou earned {points} loyalty points{for_order}. Your balance is now {} points.",
                    p("balance")
                ),
            )
        }
        "GIFT_CARD_ISSUED" => (
            "Your gift card is ready".to_string(),
            format!(
                "Hi {username},\n\nA gift card worth {} {} was issued to you. Code: {}. Enter it at checkout to use it.",
                p("amount"),
                currency(),
                p("code")
            ),
        ),
        other => return Err(format!("No customer email template {other}")),
    };
    Ok(Email {
        to: recipient_email.to_string(),
        subject,
        message,
        template: template.to_string(),
        properties,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(pairs: &[(&str, &str)]) -> Properties {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn renders_shipment_and_delivery_emails() {
        let shipped = render(
            "client",
            "c@example.com",
            "ORDER_SHIPPED",
            &props(&[
                ("orderId", "17"),
                ("carrier", "DHL"),
                ("trackingNumber", "TRK1"),
            ]),
        )
        .unwrap();
        assert_eq!(shipped.subject, "Order #17 has shipped");
        assert_eq!(
            shipped.message,
            "Hi client,\n\nYour order #17 is on its way with DHL. Tracking number: TRK1."
        );
        let delivered = render(
            "client",
            "c@example.com",
            "ORDER_DELIVERED",
            &props(&[("orderId", "17")]),
        )
        .unwrap();
        assert_eq!(delivered.subject, "Order #17 was delivered");
    }

    #[test]
    fn renders_return_updates_with_optional_refund_and_note() {
        let base = [("returnId", "5"), ("orderId", "17"), ("status", "APPROVED")];
        let plain = render("c", "c@x.io", "RETURN_UPDATED", &props(&base)).unwrap();
        assert_eq!(plain.subject, "Return #5 is APPROVED");
        assert_eq!(
            plain.message,
            "Hi c,\n\nYour return #5 for order #17 is now APPROVED."
        );
        let mut full = base.to_vec();
        full.extend([("refundAmount", "10.00"), ("note", "Thanks")]);
        assert_eq!(
            render("c", "c@x.io", "RETURN_UPDATED", &props(&full))
                .unwrap()
                .message,
            "Hi c,\n\nYour return #5 for order #17 is now APPROVED. Refund: 10.00. Note: Thanks"
        );
    }

    #[test]
    fn renders_payment_emails_with_the_default_currency_and_optional_failure_message() {
        let received = render(
            "c",
            "c@x.io",
            "PAYMENT_RECEIVED",
            &props(&[("orderId", "101"), ("amount", "40.00")]),
        )
        .unwrap();
        assert_eq!(received.subject, "Payment received for order #101");
        assert_eq!(
            received.message,
            "Hi c,\n\nWe received your payment of 40.00 USD for order #101. We will let you know when it ships."
        );
        let euro = render(
            "c",
            "c@x.io",
            "PAYMENT_RECEIVED",
            &props(&[("orderId", "1"), ("amount", "5"), ("currency", "EUR")]),
        )
        .unwrap();
        assert!(euro.message.contains("5 EUR"));
        let failed = render(
            "c",
            "c@x.io",
            "PAYMENT_FAILED",
            &props(&[("orderId", "1"), ("failureCode", "DECLINED")]),
        )
        .unwrap();
        assert!(failed.message.contains("failed: DECLINED."));
        let with_message = render(
            "c",
            "c@x.io",
            "PAYMENT_FAILED",
            &props(&[
                ("orderId", "1"),
                ("failureCode", "X"),
                ("failureMessage", "Card expired"),
            ]),
        )
        .unwrap();
        assert!(with_message.message.contains("failed: Card expired."));
    }

    #[test]
    fn renders_loyalty_and_gift_card_emails() {
        let points = render(
            "c",
            "c@x.io",
            "LOYALTY_POINTS_EARNED",
            &props(&[("points", "40"), ("balance", "140")]),
        )
        .unwrap();
        assert_eq!(points.subject, "You earned 40 loyalty points");
        assert_eq!(
            points.message,
            "Hi c,\n\nYou earned 40 loyalty points. Your balance is now 140 points."
        );
        let with_order = render(
            "c",
            "c@x.io",
            "LOYALTY_POINTS_EARNED",
            &props(&[("points", "40"), ("balance", "140"), ("orderId", "9")]),
        )
        .unwrap();
        assert!(with_order.message.contains("loyalty points for order #9."));
        let card = render(
            "c",
            "c@x.io",
            "GIFT_CARD_ISSUED",
            &props(&[("code", "GC-1"), ("amount", "25.00")]),
        )
        .unwrap();
        assert_eq!(card.subject, "Your gift card is ready");
        assert!(
            card.message
                .contains("worth 25.00 USD was issued to you. Code: GC-1.")
        );
    }

    #[test]
    fn every_template_has_required_properties_and_renders_a_subject_and_body() {
        for template in TEMPLATES {
            let names = required(template).unwrap();
            let all = props(&names.iter().map(|n| (*n, "v")).collect::<Vec<_>>());
            let email = render("user", "u@x.io", template, &all).unwrap();
            assert!(!email.subject.is_empty(), "{template}");
            assert!(email.message.contains("user"), "{template}");
            for name in names {
                let missing: Properties = all.iter().filter(|(k, _)| k != name).cloned().collect();
                assert_eq!(
                    render("user", "u@x.io", template, &missing).unwrap_err(),
                    format!("properties.{name} is required for {template}")
                );
            }
        }
        assert!(validate("PASSWORD_RESET_REQUESTED", &Vec::new()).is_err());
    }

    #[test]
    fn the_rendered_properties_keep_the_source_order_and_override_a_username_property() {
        let email = render(
            "client",
            "c@x.io",
            "ORDER_DELIVERED",
            &props(&[("username", "spoofed"), ("orderId", "1"), ("extra", "x")]),
        )
        .unwrap();
        assert_eq!(
            email.properties,
            props(&[("username", "client"), ("orderId", "1"), ("extra", "x")])
        );
        let appended = render(
            "client",
            "c@x.io",
            "ORDER_DELIVERED",
            &props(&[("orderId", "1")]),
        )
        .unwrap();
        assert_eq!(
            appended.properties,
            props(&[("orderId", "1"), ("username", "client")])
        );
    }

    #[test]
    fn rejects_blank_properties() {
        assert_eq!(
            render(
                "c",
                "c@x.io",
                "ORDER_DELIVERED",
                &props(&[("orderId", " ")])
            )
            .unwrap_err(),
            "properties.orderId is required for ORDER_DELIVERED"
        );
    }
}

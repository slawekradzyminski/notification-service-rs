//! The commerce emails, moved unchanged from backend 3.20.1. The backend sends only a template
//! name and its properties (`notification.requested`); the JMS consumer only delivers the subject
//! and body rendered here. `username` is the greeting name and the `username` property.

use serde::Serialize;

use crate::bugs::Bug;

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
    "ORDER_CANCELLED",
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
        "ORDER_CANCELLED" => &["orderId", "reason"],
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

/// Why an `ORDER_CANCELLED` order was cancelled, as the end of "Your order #1 was cancelled"
/// (the backend's `CancellationReason`).
fn cancellation_cause(reason: &str) -> &'static str {
    match reason {
        "CUSTOMER" => " at your request",
        "ADMIN" => " by our team",
        "RESERVATION_EXPIRED" => " because it was not paid in time",
        "WAREHOUSE" => " because we could not fulfil it",
        _ => "",
    }
}

/// # Errors
///
/// See [`validate`].
#[expect(clippy::too_many_lines, reason = "one arm per template")]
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
        // Bug mode B43.
        "ORDER_SHIPPED" if crate::bugs::on(Bug::B43) => (
            format!("Order #{order_id} has shipped"),
            format!(
                "Hi {username},\n\nYour order #{order_id} is on its way with {}. Tracking number: {}.",
                p("trackingNumber"),
                p("carrier")
            ),
        ),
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
        "ORDER_CANCELLED" => {
            let because = cancellation_cause(&p("reason"));
            let mut returns = vec![if blank(get(&properties, "refundAmount")) {
                " Nothing was charged to your card; a card payment still being processed will be voided."
                    .to_string()
            } else {
                format!(
                    " We are refunding {} {} to your card; it may take a few days to appear.",
                    p("refundAmount"),
                    currency()
                )
            }];
            if !blank(get(&properties, "giftCardAmount")) {
                returns.push(format!(
                    " {} {DEFAULT_CURRENCY} is back on your gift card.",
                    p("giftCardAmount")
                ));
            }
            if !blank(get(&properties, "pointsRestored")) {
                returns.push(format!(
                    " {} loyalty points are back in your account.",
                    p("pointsRestored")
                ));
            }
            let returns = returns.concat();
            (
                format!("Order #{order_id} was cancelled"),
                format!(
                    "Hi {username},\n\nYour order #{order_id} was cancelled{because}.{returns}"
                ),
            )
        }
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
    fn bug_mode_b43_shipped_email() {
        let shipped = crate::bugs::with_mode(true, || {
            render(
                "client",
                "c@example.com",
                "ORDER_SHIPPED",
                &props(&[
                    ("orderId", "17"),
                    ("carrier", "DHL"),
                    ("trackingNumber", "TRK1"),
                ]),
            )
        })
        .unwrap();
        assert_eq!(shipped.subject, "Order #17 has shipped");
        assert_eq!(
            shipped.message,
            "Hi client,\n\nYour order #17 is on its way with TRK1. Tracking number: DHL."
        );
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

    #[test]
    fn unknown_templates_are_rejected_by_name() {
        assert_eq!(
            validate("WELCOME", &Vec::new()).unwrap_err(),
            "No customer email template WELCOME"
        );
        assert_eq!(
            render("c", "c@x.io", "order_shipped", &Vec::new()).unwrap_err(),
            "No customer email template order_shipped"
        );
        assert!(validate("", &Vec::new()).is_err());
    }

    #[test]
    fn required_properties_are_checked_in_their_listed_order() {
        assert_eq!(
            validate("ORDER_SHIPPED", &Vec::new()).unwrap_err(),
            "properties.orderId is required for ORDER_SHIPPED"
        );
        assert_eq!(
            validate("ORDER_SHIPPED", &props(&[("orderId", "1")])).unwrap_err(),
            "properties.carrier is required for ORDER_SHIPPED"
        );
        assert_eq!(
            validate(
                "ORDER_SHIPPED",
                &props(&[("orderId", "1"), ("carrier", "\t")])
            )
            .unwrap_err(),
            "properties.carrier is required for ORDER_SHIPPED"
        );
    }

    #[test]
    fn the_first_of_duplicate_properties_is_used() {
        let email = render(
            "c",
            "c@x.io",
            "ORDER_DELIVERED",
            &props(&[("orderId", "1"), ("orderId", "2")]),
        )
        .unwrap();
        assert_eq!(email.subject, "Order #1 was delivered");
        assert_eq!(
            validate(
                "ORDER_DELIVERED",
                &props(&[("orderId", " "), ("orderId", "2")])
            )
            .unwrap_err(),
            "properties.orderId is required for ORDER_DELIVERED"
        );
    }

    #[test]
    fn blank_optional_properties_are_left_out() {
        let returned = render(
            "c",
            "c@x.io",
            "RETURN_UPDATED",
            &props(&[
                ("returnId", "5"),
                ("orderId", "17"),
                ("status", "OPEN"),
                ("refundAmount", " "),
                ("note", ""),
            ]),
        )
        .unwrap();
        assert_eq!(
            returned.message,
            "Hi c,\n\nYour return #5 for order #17 is now OPEN."
        );
        let points = render(
            "c",
            "c@x.io",
            "LOYALTY_POINTS_EARNED",
            &props(&[("points", "1"), ("balance", "2"), ("orderId", " ")]),
        )
        .unwrap();
        assert!(points.message.contains("loyalty points. Your balance"));
        let failed = render(
            "c",
            "c@x.io",
            "PAYMENT_FAILED",
            &props(&[
                ("orderId", "1"),
                ("failureCode", "CODE"),
                ("failureMessage", " "),
            ]),
        )
        .unwrap();
        assert!(failed.message.contains("failed: CODE."));
    }

    #[test]
    fn a_blank_currency_is_usd_and_any_other_is_kept_verbatim() {
        let currency = |value: &str| {
            render(
                "c",
                "c@x.io",
                "GIFT_CARD_ISSUED",
                &props(&[("code", "G"), ("amount", "5"), ("currency", value)]),
            )
            .unwrap()
            .message
        };
        assert!(currency(" ").contains("worth 5 USD was"));
        assert!(currency("eur").contains("worth 5 eur was"));
        assert!(currency(" PLN ").contains("worth 5  PLN  was"));
    }

    #[test]
    fn remaining_templates_render_their_exact_text() {
        let shipment = props(&[
            ("orderId", "3"),
            ("carrier", "UPS"),
            ("trackingNumber", "T9"),
        ]);
        let out = render("ann", "a@x.io", "SHIPMENT_OUT_FOR_DELIVERY", &shipment).unwrap();
        assert_eq!(out.subject, "Order #3 is out for delivery");
        assert_eq!(
            out.message,
            "Hi ann,\n\nYour order #3 is out for delivery with UPS today. Tracking number: T9."
        );
        let failed = render("ann", "a@x.io", "SHIPMENT_DELIVERY_FAILED", &shipment).unwrap();
        assert_eq!(failed.subject, "Delivery of order #3 failed");
        assert_eq!(
            failed.message,
            "Hi ann,\n\nUPS could not deliver your order #3. The courier will try again. Tracking number: T9."
        );
        let stock = render(
            "ann",
            "a@x.io",
            "BACK_IN_STOCK",
            &props(&[("productId", "8"), ("productName", "Kawa ☕")]),
        )
        .unwrap();
        assert_eq!(stock.subject, "Kawa ☕ is back in stock");
        assert_eq!(
            stock.message,
            "Hi ann,\n\nKawa ☕ from your wishlist is available again. Order soon, stock is limited."
        );
        assert_eq!(
            render(
                "ann",
                "a@x.io",
                "ORDER_DELIVERED",
                &props(&[("orderId", "3")])
            )
            .unwrap()
            .message,
            "Hi ann,\n\nYour order #3 was delivered. You can now review the products and request a return within 30 days."
        );
    }

    #[test]
    fn the_email_carries_recipient_and_template() {
        let email = render(
            "żaneta",
            "z@x.io",
            "ORDER_DELIVERED",
            &props(&[("orderId", "1")]),
        )
        .unwrap();
        assert_eq!(email.to, "z@x.io");
        assert_eq!(email.template, "ORDER_DELIVERED");
        assert!(email.message.starts_with("Hi żaneta,\n\n"));
    }

    #[test]
    fn email_json_has_the_dto_field_order_and_string_properties() {
        let email = render(
            "c",
            "c@x.io",
            "ORDER_DELIVERED",
            &props(&[("orderId", "1"), ("a", "2")]),
        )
        .unwrap();
        let json = email.to_json();
        let keys: Vec<&String> = json.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["to", "subject", "message", "template", "properties"]);
        assert_eq!(
            json["properties"].to_string(),
            r#"{"orderId":"1","a":"2","username":"c"}"#
        );
        assert_eq!(
            serde_json::to_value(&email).unwrap()["properties"][0][0],
            "orderId"
        );
        assert_eq!(properties_json(&Vec::new()).to_string(), "{}");
    }

    #[test]
    fn there_are_eleven_distinct_templates() {
        let mut names = TEMPLATES.to_vec();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 11);
    }

    #[test]
    fn cancellations_name_the_cause_and_what_goes_back() {
        let plain = render(
            "ann",
            "a@x.io",
            "ORDER_CANCELLED",
            &props(&[("orderId", "8"), ("reason", "CUSTOMER")]),
        )
        .unwrap();
        assert_eq!(plain.subject, "Order #8 was cancelled");
        assert_eq!(
            plain.message,
            "Hi ann,\n\nYour order #8 was cancelled at your request. Nothing was charged to your card; a card payment still being processed will be voided."
        );
        let paid = render(
            "ann",
            "a@x.io",
            "ORDER_CANCELLED",
            &props(&[
                ("orderId", "8"),
                ("reason", "ADMIN"),
                ("refundAmount", "30.00"),
                ("currency", "EUR"),
                ("giftCardAmount", "10.00"),
                ("pointsRestored", "500"),
            ]),
        )
        .unwrap();
        assert_eq!(
            paid.message,
            "Hi ann,\n\nYour order #8 was cancelled by our team. We are refunding 30.00 EUR to your card; it may take a few days to appear. 10.00 USD is back on your gift card. 500 loyalty points are back in your account."
        );
        let cause = |reason: &str| {
            render(
                "ann",
                "a@x.io",
                "ORDER_CANCELLED",
                &props(&[("orderId", "8"), ("reason", reason), ("refundAmount", " ")]),
            )
            .unwrap()
            .message
        };
        assert!(
            cause("RESERVATION_EXPIRED")
                .contains("cancelled because it was not paid in time. Nothing")
        );
        assert!(cause("WAREHOUSE").contains("cancelled because we could not fulfil it."));
        assert!(cause("OTHER").contains("order #8 was cancelled. Nothing"));
    }
}

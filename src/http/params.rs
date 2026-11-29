//! Request bodies and parameters, read the way Spring MVC and Jackson read them, so a malformed
//! request gets the Java service's answer: `{"error": ...}` for a parameter that does not convert,
//! a field-to-message map for an invalid body, 415 for an unsupported content type.

use axum::http::{HeaderMap, StatusCode, header};
use serde_json::Value;

use crate::error::ApiError;
use crate::webhooks::service::SubscriptionRequest;

const MAX_ECHOED_VALUE: usize = 100;
const MALFORMED: &str = "Malformed JSON request body";
const MISSING: &str = "Request body is required";

fn abbreviate(value: &str) -> String {
    if value.chars().count() <= MAX_ECHOED_VALUE {
        value.to_string()
    } else {
        format!(
            "{}...",
            value.chars().take(MAX_ECHOED_VALUE).collect::<String>()
        )
    }
}

/// Spring's number conversion: trimmed, an optional sign, decimal or `0x`/`#` hex.
fn parse_whole<T: TryFrom<i128>>(text: &str) -> Option<T> {
    let trimmed = text.trim();
    let (negative, digits) = match trimmed.as_bytes().first() {
        Some(b'-') => (true, &trimmed[1..]),
        Some(b'+') => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let (radix, digits) = if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
        .or_else(|| digits.strip_prefix('#'))
    {
        (16, hex)
    } else {
        (10, digits)
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    let magnitude = i128::from_str_radix(digits, radix).ok()?;
    T::try_from(if negative { -magnitude } else { magnitude }).ok()
}

/// A whole-number path or query parameter (`Long id`, `int page`).
pub fn whole<T: TryFrom<i128>>(name: &str, value: &str) -> Result<T, ApiError> {
    parse_whole(value).ok_or_else(|| {
        ApiError::parameter(format!(
            "Invalid {name} '{}': must be a whole number",
            abbreviate(value)
        ))
    })
}

/// An `int` query parameter with a default; an empty value takes the default, as in Spring.
pub fn int_param(query: &[(String, String)], name: &str, default: i32) -> Result<i32, ApiError> {
    match first(query, name) {
        None => Ok(default),
        Some(value) if value.trim().is_empty() => Ok(default),
        Some(value) => whole(name, value),
    }
}

/// A UUID path parameter.
pub fn uuid(name: &str, value: &str) -> Result<uuid::Uuid, ApiError> {
    uuid::Uuid::parse_str(value.trim()).map_err(|_| {
        ApiError::parameter(format!(
            "Invalid {name} '{}': must be a valid UUID",
            abbreviate(value)
        ))
    })
}

/// An enum query parameter: trimmed and exact; empty means none.
pub fn enum_param<'a>(
    query: &[(String, String)],
    name: &str,
    allowed: &[&'a str],
) -> Result<Option<&'a str>, ApiError> {
    let Some(value) = first(query, name) else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    allowed
        .iter()
        .find(|candidate| **candidate == trimmed)
        .map(|found| Some(*found))
        .ok_or_else(|| {
            ApiError::parameter(format!(
                "Unknown {name} '{}'. Allowed values: {}",
                abbreviate(value),
                allowed.join(", ")
            ))
        })
}

pub fn first<'a>(query: &'a [(String, String)], name: &str) -> Option<&'a str> {
    query
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// The query string decoded into pairs (`+` is a space, as in a servlet container).
pub fn query_pairs(query: Option<&str>) -> Vec<(String, String)> {
    query
        .unwrap_or_default()
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (
                decode(&key.replace('+', " ")),
                decode(&value.replace('+', " ")),
            )
        })
        .collect()
}

/// Percent-decoding (invalid escapes are kept as they are).
pub fn decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) =
                (hex_value(bytes.get(i + 1)), hex_value(bytes.get(i + 2)))
        {
            out.push(high * 16 + low);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: Option<&u8>) -> Option<u8> {
    let c = char::from(*byte?);
    c.to_digit(16).and_then(|d| u8::try_from(d).ok())
}

/// The JSON body of a `@RequestBody`: the content type must be JSON, an empty or `null` body is
/// "required", unreadable JSON is "malformed". Trailing content after the value is ignored, as
/// Jackson does.
pub fn json_body(headers: &HeaderMap, body: &[u8]) -> Result<Value, ApiError> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let blank = body.iter().all(u8::is_ascii_whitespace);
    match content_type {
        None if body.is_empty() => return Err(ApiError::parameter(MISSING)),
        None => {
            return Err(ApiError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content type application/octet-stream is not supported",
            ));
        }
        Some(value) => {
            let essence = value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let json = essence == "application/json"
                || (essence.starts_with("application/") && essence.ends_with("+json"));
            if !json {
                let shown = if essence.contains('/') {
                    essence
                } else {
                    "(none)".to_string()
                };
                return Err(ApiError::new(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    format!("Content type {shown} is not supported"),
                ));
            }
        }
    }
    if blank {
        return Err(ApiError::parameter(MISSING));
    }
    let mut values = serde_json::Deserializer::from_slice(body).into_iter::<Value>();
    match values.next() {
        Some(Ok(Value::Null)) => Err(ApiError::parameter(MISSING)),
        Some(Ok(value)) => Ok(value),
        _ => Err(ApiError::parameter(MALFORMED)),
    }
}

/// Jackson's lenient scalar-to-string coercion: strings, numbers and booleans become text.
fn string_field(name: &str, value: &Value) -> Result<Option<String>, ApiError> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        Value::Number(number) => Ok(Some(number.to_string())),
        Value::Bool(flag) => Ok(Some(flag.to_string())),
        _ => Err(field_error(name, "Must be a string")),
    }
}

fn field_error(name: &str, message: &str) -> ApiError {
    ApiError::Fields(vec![(name.to_string(), message.to_string())])
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// The body of `POST /api/v1/webhooks` (`update` false) or `PUT /api/v1/webhooks/{id}`.
pub fn subscription_request(value: &Value, update: bool) -> Result<SubscriptionRequest, ApiError> {
    let Value::Object(fields) = value else {
        return Err(ApiError::parameter(MALFORMED));
    };
    let mut url: Option<String> = None;
    let mut events: Option<Vec<Option<String>>> = None;
    let mut description: Option<String> = None;
    let mut active: Option<bool> = None;
    for (name, value) in fields {
        match name.as_str() {
            "url" => url = string_field("url", value)?,
            "description" => description = string_field("description", value)?,
            "events" => {
                events = match value {
                    Value::Null => None,
                    Value::Array(items) => Some(
                        items
                            .iter()
                            .enumerate()
                            .map(|(index, item)| string_field(&format!("events[{index}]"), item))
                            .collect::<Result<_, _>>()?,
                    ),
                    _ => return Err(field_error("events", "Must be an array")),
                };
            }
            "active" if update => {
                active = match value {
                    Value::Null => None,
                    Value::Bool(flag) => Some(*flag),
                    Value::String(text) if text.trim().eq_ignore_ascii_case("true") => Some(true),
                    Value::String(text) if text.trim().eq_ignore_ascii_case("false") => Some(false),
                    Value::String(text) if text.trim().is_empty() => None,
                    Value::Number(number) if number.as_i64() == Some(0) => Some(false),
                    Value::Number(number) if number.as_i64() == Some(1) => Some(true),
                    _ => return Err(field_error("active", "Must be true or false")),
                };
            }
            _ => {}
        }
    }
    // Bean Validation, one message per field: a missing value first, then a wrong length.
    let mut violations: Vec<(u8, &str, String)> = Vec::new();
    match &url {
        Some(text) if !text.trim().is_empty() => {
            if utf16_len(text) > 2048 {
                violations.push((2, "url", "URL must be at most 2048 characters".into()));
            }
        }
        _ => violations.push((0, "url", "URL is required".into())),
    }
    match &events {
        Some(list) if !list.is_empty() => {
            if list.len() > 20 {
                violations.push((2, "events", "At most 20 event types are allowed".into()));
            }
        }
        _ => violations.push((0, "events", "At least one event type is required".into())),
    }
    if description
        .as_deref()
        .is_some_and(|text| utf16_len(text) > 255)
    {
        violations.push((
            2,
            "description",
            "Description must be at most 255 characters".into(),
        ));
    }
    if !violations.is_empty() {
        violations.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
        return Err(ApiError::Fields(
            violations
                .into_iter()
                .map(|(_, field, message)| (field.to_string(), message))
                .collect(),
        ));
    }
    Ok(SubscriptionRequest {
        url: url.unwrap_or_default(),
        events: events.unwrap_or_default(),
        description,
        active,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn json_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        headers
    }

    fn fields(error: ApiError) -> Vec<(String, String)> {
        match error {
            ApiError::Fields(fields) => fields,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parameters_that_do_not_convert_name_the_parameter() {
        assert_eq!(whole::<i64>("id", "42").unwrap(), 42);
        assert_eq!(whole::<i64>("id", " 0x10 ").unwrap(), 16);
        assert_eq!(
            fields(whole::<i64>("id", "abc").unwrap_err()),
            [(
                "error".to_string(),
                "Invalid id 'abc': must be a whole number".to_string()
            )]
        );
        assert!(whole::<i32>("page", "99999999999").is_err());
        assert_eq!(
            fields(uuid("deliveryId", "nope").unwrap_err())[0].1,
            "Invalid deliveryId 'nope': must be a valid UUID"
        );
        let query = query_pairs(Some("status=pending&page="));
        assert_eq!(
            fields(enum_param(&query, "status", &["PENDING", "DELIVERED", "FAILED"]).unwrap_err())
                [0]
            .1,
            "Unknown status 'pending'. Allowed values: PENDING, DELIVERED, FAILED"
        );
        assert_eq!(int_param(&query, "page", 0).unwrap(), 0);
        let long = "x".repeat(150);
        assert!(
            fields(whole::<i64>("id", &long).unwrap_err())[0]
                .1
                .contains(&format!("'{}...'", "x".repeat(100)))
        );
    }

    #[test]
    fn bodies_need_json_and_content() {
        assert_eq!(
            fields(json_body(&HeaderMap::new(), b"").unwrap_err())[0].1,
            MISSING
        );
        assert!(matches!(
            json_body(&HeaderMap::new(), b"{}").unwrap_err(),
            ApiError::Message(StatusCode::UNSUPPORTED_MEDIA_TYPE, m) if m == "Content type application/octet-stream is not supported"
        ));
        let mut text = HeaderMap::new();
        text.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
        assert!(matches!(
            json_body(&text, b"{}").unwrap_err(),
            ApiError::Message(StatusCode::UNSUPPORTED_MEDIA_TYPE, m) if m == "Content type text/plain is not supported"
        ));
        assert_eq!(
            fields(json_body(&json_headers(), b"{nope").unwrap_err())[0].1,
            MALFORMED
        );
        assert_eq!(
            fields(json_body(&json_headers(), b"null").unwrap_err())[0].1,
            MISSING
        );
        assert_eq!(
            json_body(&json_headers(), b"{\"a\":1} trailing").unwrap(),
            json!({"a": 1})
        );
    }

    #[test]
    fn invalid_subscription_bodies_name_each_field_once() {
        assert_eq!(
            fields(subscription_request(&json!({"url": " ", "events": []}), false).unwrap_err()),
            [
                (
                    "events".to_string(),
                    "At least one event type is required".to_string()
                ),
                ("url".to_string(), "URL is required".to_string()),
            ]
        );
        assert_eq!(
            fields(subscription_request(&json!({"url": "x".repeat(2049), "events": ["a"], "description": "d".repeat(256)}), false).unwrap_err()),
            [
                ("description".to_string(), "Description must be at most 255 characters".to_string()),
                ("url".to_string(), "URL must be at most 2048 characters".to_string()),
            ]
        );
        assert_eq!(
            fields(
                subscription_request(&json!({"url": "u", "events": "order.created"}), false)
                    .unwrap_err()
            ),
            [("events".to_string(), "Must be an array".to_string())]
        );
        assert_eq!(
            fields(subscription_request(&json!({"url": {}, "events": ["a"]}), false).unwrap_err()),
            [("url".to_string(), "Must be a string".to_string())]
        );
        assert_eq!(
            fields(
                subscription_request(
                    &json!({"url": "u", "events": ["a"], "active": "maybe"}),
                    true
                )
                .unwrap_err()
            ),
            [("active".to_string(), "Must be true or false".to_string())]
        );
        assert_eq!(
            fields(subscription_request(&json!([1]), false).unwrap_err())[0].1,
            MALFORMED
        );
        let ok = subscription_request(
            &json!({"url": 5, "events": ["order.created", null], "active": "true"}),
            true,
        )
        .unwrap();
        assert_eq!(ok.url, "5");
        assert_eq!(ok.events, [Some("order.created".to_string()), None]);
        assert_eq!(ok.active, Some(true));
    }
}

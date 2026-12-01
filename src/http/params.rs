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

    fn message(error: ApiError) -> String {
        match error {
            ApiError::Fields(fields) => fields[0].1.clone(),
            ApiError::Message(_, message) => message,
            ApiError::Internal(cause) => panic!("{cause}"),
        }
    }

    #[test]
    fn whole_numbers_accept_signs_and_hex() {
        assert_eq!(whole::<i64>("id", "-5").unwrap(), -5);
        assert_eq!(whole::<i64>("id", "+7").unwrap(), 7);
        assert_eq!(whole::<i64>("id", "#ff").unwrap(), 255);
        assert_eq!(whole::<i64>("id", "0X1A").unwrap(), 26);
        assert_eq!(whole::<i64>("id", "-0x10").unwrap(), -16);
        assert_eq!(whole::<i64>("id", "007").unwrap(), 7);
    }

    #[test]
    fn whole_numbers_reject_what_spring_rejects() {
        for bad in [
            "", " ", "-", "+", "0x", "#", "1_000", "1.0", "1e3", "+-1", "--1", "١", "0xg", "12a",
        ] {
            assert!(whole::<i64>("id", bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn whole_numbers_respect_the_target_range() {
        assert_eq!(whole::<i64>("id", "9223372036854775807").unwrap(), i64::MAX);
        assert_eq!(
            whole::<i64>("id", "-9223372036854775808").unwrap(),
            i64::MIN
        );
        assert!(whole::<i64>("id", "9223372036854775808").is_err());
        assert!(whole::<i32>("page", "2147483648").is_err());
        assert!(whole::<u32>("size", "-1").is_err());
        assert!(whole::<i64>("id", &"9".repeat(50)).is_err(), "beyond i128");
    }

    #[test]
    fn echoed_values_are_cut_at_100_characters_not_bytes() {
        let exactly = "é".repeat(100);
        assert_eq!(
            message(whole::<i64>("id", &exactly).unwrap_err()),
            format!("Invalid id '{exactly}': must be a whole number")
        );
        let longer = "é".repeat(101);
        assert_eq!(
            message(uuid("id", &longer).unwrap_err()),
            format!("Invalid id '{exactly}...': must be a valid UUID")
        );
    }

    #[test]
    fn int_parameters_default_when_missing_or_blank() {
        let query = query_pairs(Some("page=%20%20&size=+3+&size=9&bad=x"));
        assert_eq!(int_param(&query, "missing", 7).unwrap(), 7);
        assert_eq!(int_param(&query, "page", 7).unwrap(), 7);
        assert_eq!(int_param(&query, "size", 7).unwrap(), 3, "first value wins");
        assert_eq!(
            message(int_param(&query, "bad", 0).unwrap_err()),
            "Invalid bad 'x': must be a whole number"
        );
    }

    #[test]
    fn uuids_are_trimmed_and_case_insensitive() {
        let expected = uuid::uuid!("6a1f0f57-0f7c-4bb4-8a43-2f9d8f7e8c11");
        assert_eq!(
            uuid("id", " 6A1F0F57-0F7C-4BB4-8A43-2F9D8F7E8C11 ").unwrap(),
            expected
        );
        assert!(uuid("id", "").is_err());
        assert!(uuid("id", "6a1f0f57-0f7c-4bb4-8a43-2f9d8f7e8c1").is_err());
    }

    #[test]
    fn enum_parameters_are_exact_after_trimming() {
        let allowed = ["PENDING", "DELIVERED", "FAILED"];
        let query = query_pairs(Some("a=+FAILED+&b=&c=Failed"));
        assert_eq!(enum_param(&query, "a", &allowed).unwrap(), Some("FAILED"));
        assert_eq!(enum_param(&query, "b", &allowed).unwrap(), None);
        assert_eq!(enum_param(&query, "zzz", &allowed).unwrap(), None);
        assert!(enum_param(&query, "c", &allowed).is_err());
    }

    #[test]
    fn query_strings_are_split_and_decoded() {
        assert_eq!(query_pairs(None), [] as [(String, String); 0]);
        assert_eq!(query_pairs(Some("")), [] as [(String, String); 0]);
        assert_eq!(
            query_pairs(Some("a=1&&b&q=a+b%20c&p=%2B&e=x=y")),
            [
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), String::new()),
                ("q".to_string(), "a b c".to_string()),
                ("p".to_string(), "+".to_string()),
                ("e".to_string(), "x=y".to_string()),
            ]
        );
        assert_eq!(
            query_pairs(Some("na%6De=v")),
            [("name".to_string(), "v".to_string())]
        );
    }

    #[test]
    fn percent_decoding_keeps_invalid_escapes() {
        assert_eq!(decode("%C3%A9t%c3%a9"), "été");
        assert_eq!(decode("100%"), "100%");
        assert_eq!(decode("%4"), "%4");
        assert_eq!(decode("%zz%41"), "%zzA");
        assert_eq!(decode("%FF"), "\u{FFFD}");
        assert_eq!(decode("plain"), "plain");
    }

    fn with_content_type(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, value.parse().unwrap());
        headers
    }

    #[test]
    fn json_and_json_suffixed_content_types_are_accepted() {
        for content_type in [
            "application/json; charset=utf-8",
            "APPLICATION/JSON",
            "application/problem+json",
            "application/vnd.api+json;v=1",
        ] {
            assert_eq!(
                json_body(&with_content_type(content_type), b"[1]").unwrap(),
                json!([1]),
                "{content_type}"
            );
        }
    }

    #[test]
    fn other_content_types_are_415() {
        for (content_type, shown) in [
            ("text/json", "text/json"),
            ("Text/Plain; charset=x", "text/plain"),
            ("json", "(none)"),
            ("", "(none)"),
        ] {
            let error = json_body(&with_content_type(content_type), b"{}").unwrap_err();
            assert!(
                matches!(
                    &error,
                    ApiError::Message(StatusCode::UNSUPPORTED_MEDIA_TYPE, _)
                ),
                "{content_type}"
            );
            assert_eq!(
                message(error),
                format!("Content type {shown} is not supported")
            );
        }
    }

    #[test]
    fn blank_bodies_are_missing_and_scalars_are_values() {
        assert_eq!(
            message(json_body(&json_headers(), b"").unwrap_err()),
            MISSING
        );
        assert_eq!(
            message(json_body(&json_headers(), b" \n\t").unwrap_err()),
            MISSING
        );
        assert_eq!(
            message(json_body(&json_headers(), b"  null  ").unwrap_err()),
            MISSING
        );
        assert_eq!(json_body(&json_headers(), b"\"s\"").unwrap(), json!("s"));
        assert_eq!(
            message(json_body(&json_headers(), b"\xff\xfe").unwrap_err()),
            MALFORMED
        );
        assert!(matches!(
            json_body(&HeaderMap::new(), b"  ").unwrap_err(),
            ApiError::Message(StatusCode::UNSUPPORTED_MEDIA_TYPE, _)
        ));
    }

    fn valid(extra: &Value) -> Value {
        let mut body = json!({"url": "https://example.com/hook", "events": ["order.paid"]});
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        body
    }

    #[test]
    fn active_is_read_only_on_update() {
        let body = valid(&json!({"active": "maybe"}));
        assert_eq!(subscription_request(&body, false).unwrap().active, None);
        for (value, expected) in [
            (json!(false), Some(false)),
            (json!(" FALSE "), Some(false)),
            (json!("True"), Some(true)),
            (json!(""), None),
            (json!(null), None),
            (json!(0), Some(false)),
            (json!(1), Some(true)),
        ] {
            let body = valid(&json!({ "active": value.clone() }));
            assert_eq!(
                subscription_request(&body, true).unwrap().active,
                expected,
                "{value}"
            );
        }
        for value in [json!(2), json!(1.0), json!("yes"), json!([]), json!({})] {
            let body = valid(&json!({ "active": value.clone() }));
            assert!(subscription_request(&body, true).is_err(), "{value}");
        }
    }

    #[test]
    fn scalars_are_coerced_to_strings() {
        let request = subscription_request(
            &valid(
                &serde_json::from_str(
                    r#"{"url": true, "description": 1.50, "events": [7, "order.paid"]}"#,
                )
                .unwrap(),
            ),
            false,
        )
        .unwrap();
        assert_eq!(request.url, "true");
        assert_eq!(request.description.as_deref(), Some("1.50"));
        assert_eq!(
            request.events,
            [Some("7".to_string()), Some("order.paid".to_string())]
        );
    }

    #[test]
    fn non_scalar_event_items_name_their_index() {
        assert_eq!(
            fields(
                subscription_request(&valid(&json!({"events": ["a", {"x": 1}]})), false)
                    .unwrap_err()
            ),
            [("events[1]".to_string(), "Must be a string".to_string())]
        );
    }

    #[test]
    fn lengths_are_counted_in_utf16_units() {
        let ok = |extra: Value| subscription_request(&valid(&extra), false).is_ok();
        assert!(ok(json!({"url": "x".repeat(2048)})));
        assert!(ok(json!({"url": "😀".repeat(1024)})));
        assert!(!ok(json!({"url": "😀".repeat(1025)})));
        assert!(ok(json!({"url": "é".repeat(2048)})));
        assert!(ok(json!({"description": "d".repeat(255)})));
        assert!(!ok(json!({"description": "😀".repeat(128)})));
        assert!(ok(json!({"description": null})));
        assert!(ok(json!({"description": ""})));
    }

    #[test]
    fn at_most_20_event_types_are_allowed() {
        let events = |count: usize| json!({"events": vec!["order.paid"; count]});
        assert!(subscription_request(&valid(&events(20)), false).is_ok());
        assert_eq!(
            fields(subscription_request(&valid(&events(21)), false).unwrap_err()),
            [(
                "events".to_string(),
                "At most 20 event types are allowed".to_string()
            )]
        );
    }

    #[test]
    fn missing_values_are_listed_before_wrong_lengths() {
        assert_eq!(
            fields(
                subscription_request(&json!({"url": "x".repeat(2049), "events": null}), false)
                    .unwrap_err()
            ),
            [
                (
                    "events".to_string(),
                    "At least one event type is required".to_string()
                ),
                (
                    "url".to_string(),
                    "URL must be at most 2048 characters".to_string()
                ),
            ]
        );
        assert_eq!(
            fields(subscription_request(&json!({}), false).unwrap_err()).len(),
            2
        );
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let request =
            subscription_request(&valid(&json!({"secret": "x", "id": 5})), false).unwrap();
        assert_eq!(request.url, "https://example.com/hook");
        assert_eq!(request.description, None);
    }
}

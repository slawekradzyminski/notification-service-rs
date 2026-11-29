//! JSON details that clients observe: instants written like Java's `DateTimeFormatter.ISO_INSTANT`
//! (no fraction, or 3, 6 or 9 digits), and decimals written in plain notation like Jackson's
//! `WRITE_BIGDECIMAL_AS_PLAIN` / `BigDecimal.toPlainString()`.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serializer;
use serde_json::{Number, Value};

/// `2026-11-10T20:40:33Z`, `...33.120Z`, `...33.120123Z`, as Jackson writes an `Instant`.
pub fn instant(value: &DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

/// Parses an ISO-8601 instant (`Instant.parse`): UTC with `Z` or an offset.
pub fn parse_instant(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| parsed.with_timezone(&Utc))
}

pub fn ser_instant<S: Serializer>(value: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&instant(value))
}

pub fn ser_opt_instant<S: Serializer>(
    value: &Option<DateTime<Utc>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => serializer.serialize_str(&instant(value)),
        None => serializer.serialize_none(),
    }
}

/// The plain notation of a JSON number's exact text: `1.0E2` becomes `100`, `1.5e-3` becomes
/// `0.0015`, `-0.0` becomes `0.0` (a `BigDecimal` has no negative zero); anything else is kept.
pub fn plain_number(text: &str) -> String {
    let (negative, unsigned) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(index) => {
            let Ok(exponent) = unsigned[index + 1..].parse::<i64>() else {
                return text.to_string();
            };
            (&unsigned[..index], exponent)
        }
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return text.to_string();
    }
    let Ok(fraction_len) = i64::try_from(fraction.len()) else {
        return text.to_string();
    };
    let scale = fraction_len - exponent;
    let mut plain = if scale <= 0 {
        let zeros = usize::try_from(-scale).unwrap_or(0);
        let trimmed = digits.trim_start_matches('0');
        if trimmed.is_empty() {
            "0".to_string()
        } else {
            format!("{trimmed}{}", "0".repeat(zeros))
        }
    } else {
        let scale = usize::try_from(scale).unwrap_or(0);
        let padded = if digits.len() <= scale {
            format!("{}{digits}", "0".repeat(scale - digits.len() + 1))
        } else {
            digits
        };
        let (int_part, frac_part) = padded.split_at(padded.len() - scale);
        let int_part = int_part.trim_start_matches('0');
        format!(
            "{}.{frac_part}",
            if int_part.is_empty() { "0" } else { int_part }
        )
    };
    let zero = plain.chars().all(|c| c == '0' || c == '.');
    if negative && !zero {
        plain.insert(0, '-');
    }
    plain
}

/// The value with every number in plain notation (see [`plain_number`]).
pub fn plain_numbers(value: &Value) -> Value {
    match value {
        Value::Number(number) => {
            let text = number.to_string();
            let plain = plain_number(&text);
            if plain == text {
                value.clone()
            } else {
                plain
                    .parse::<Number>()
                    .map_or_else(|_| value.clone(), Value::Number)
            }
        }
        Value::Array(items) => Value::Array(items.iter().map(plain_numbers).collect()),
        Value::Object(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, item)| (key.clone(), plain_numbers(item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn instants_use_groups_of_three_fraction_digits() {
        let whole = Utc.with_ymd_and_hms(2026, 11, 10, 20, 40, 33).unwrap();
        assert_eq!(instant(&whole), "2026-11-10T20:40:33Z");
        let millis = whole + chrono::Duration::milliseconds(120);
        assert_eq!(instant(&millis), "2026-11-10T20:40:33.120Z");
        let micros = whole + chrono::Duration::microseconds(120_400);
        assert_eq!(instant(&micros), "2026-11-10T20:40:33.120400Z");
    }

    #[test]
    fn decimals_are_written_plain_and_keep_their_scale() {
        assert_eq!(plain_number("40.00"), "40.00");
        assert_eq!(plain_number("101"), "101");
        assert_eq!(plain_number("1.0E2"), "100");
        assert_eq!(plain_number("1E+2"), "100");
        assert_eq!(plain_number("1.5e-3"), "0.0015");
        assert_eq!(plain_number("-2.50E1"), "-25.0");
        assert_eq!(plain_number("-0.0"), "0.0");
        assert_eq!(plain_number("12.345E1"), "123.45");
    }
}

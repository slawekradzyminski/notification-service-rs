//! Spring Boot's duration and boolean syntax for configuration values, so the Java service's
//! environment variables keep working unchanged: ISO-8601 (`PT5S`, `PT0.5S`, `P1D`) or the
//! simple form (`10s`, `15m`, `1h`, `500ms`, `1d`); a bare number is milliseconds.

use std::time::Duration;

/// Parses a Spring Boot duration. Negative durations are rejected (none of the settings allow one).
pub fn parse(value: &str) -> Result<Duration, String> {
    let text = value.trim();
    if text.is_empty() {
        return Err("empty duration".into());
    }
    let upper = text.to_ascii_uppercase();
    if upper.starts_with('P') {
        return parse_iso(&upper).ok_or_else(|| format!("'{value}' is not an ISO-8601 duration"));
    }
    parse_simple(text).ok_or_else(|| format!("'{value}' is not a duration"))
}

fn parse_simple(text: &str) -> Option<Duration> {
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let amount: u64 = number.parse().ok()?;
    let nanos_per_unit: u64 = match unit.to_ascii_lowercase().as_str() {
        "" | "ms" => 1_000_000,
        "ns" => 1,
        "us" => 1_000,
        "s" => 1_000_000_000,
        "m" => 60 * 1_000_000_000,
        "h" => 3_600 * 1_000_000_000,
        "d" => 86_400 * 1_000_000_000,
        _ => return None,
    };
    Some(Duration::from_nanos(amount.checked_mul(nanos_per_unit)?))
}

/// `PnDTnHnMn.nS` (upper case). Years, months and weeks are not durations in Java either.
fn parse_iso(text: &str) -> Option<Duration> {
    let rest = text.strip_prefix('P')?;
    if rest.is_empty() {
        return None;
    }
    let (days_part, time_part) = match rest.split_once('T') {
        Some((days, time)) => (days, Some(time)),
        None => (rest, None),
    };
    let mut nanos: u128 = 0;
    if !days_part.is_empty() {
        let days: u128 = days_part.strip_suffix('D')?.parse().ok()?;
        nanos += days * 86_400 * 1_000_000_000;
    }
    if let Some(mut time) = time_part {
        if time.is_empty() {
            return None;
        }
        for (suffix, unit) in [('H', 3_600_000_000_000u128), ('M', 60_000_000_000)] {
            if let Some(index) = time.find(suffix) {
                let value: u128 = time[..index].parse().ok()?;
                nanos += value * unit;
                time = &time[index + 1..];
            }
        }
        if !time.is_empty() {
            let seconds = time.strip_suffix('S')?;
            let (whole, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
            let whole: u128 = whole.parse().ok()?;
            if fraction.len() > 9 || !fraction.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let fraction_nanos: u128 = if fraction.is_empty() {
                0
            } else {
                format!("{fraction:0<9}").parse().ok()?
            };
            nanos += whole * 1_000_000_000 + fraction_nanos;
        }
    }
    let nanos = u64::try_from(nanos).ok()?;
    Some(Duration::from_nanos(nanos))
}

/// Spring's string-to-boolean conversion: `true/on/yes/1` and `false/off/no/0`, any case.
pub fn parse_bool(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Ok(true),
        "false" | "off" | "no" | "0" => Ok(false),
        _ => Err(format!("'{value}' is not a boolean")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_and_simple_forms_are_read_like_spring() {
        assert_eq!(parse("PT5S"), Ok(Duration::from_secs(5)));
        assert_eq!(parse("PT30M"), Ok(Duration::from_mins(30)));
        assert_eq!(parse("pt1m"), Ok(Duration::from_secs(60)));
        assert_eq!(parse("PT0.5S"), Ok(Duration::from_millis(500)));
        assert_eq!(parse("P1DT2H"), Ok(Duration::from_hours(26)));
        assert_eq!(parse("10s"), Ok(Duration::from_secs(10)));
        assert_eq!(parse("15m"), Ok(Duration::from_mins(15)));
        assert_eq!(parse("1h"), Ok(Duration::from_secs(3_600)));
        assert_eq!(parse("250ms"), Ok(Duration::from_millis(250)));
        assert_eq!(parse("1500"), Ok(Duration::from_millis(1_500)));
    }

    #[test]
    fn malformed_durations_are_rejected() {
        for bad in ["", "PT", "P", "5 minutes", "PT1X", "-PT1S", "10y"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn booleans_accept_springs_spellings() {
        assert_eq!(parse_bool("TRUE"), Ok(true));
        assert_eq!(parse_bool("yes"), Ok(true));
        assert_eq!(parse_bool("off"), Ok(false));
        assert!(parse_bool("maybe").is_err());
    }
}

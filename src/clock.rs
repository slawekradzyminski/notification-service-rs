//! The clock of every stored timestamp and of webhook signatures, truncated to whole
//! microseconds (PostgreSQL `timestamp(6)`), so a timestamp in a response equals the stored one
//! that every later read returns. Tests use [`Clock::fixed`] and move it.

use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Duration, DurationRound, Local, NaiveDateTime, Utc};

#[derive(Clone)]
pub struct Clock {
    fixed: Option<Arc<Mutex<DateTime<Utc>>>>,
}

impl Clock {
    pub fn system() -> Self {
        Self { fixed: None }
    }

    /// A clock that stays at `at` until moved with [`Clock::advance`] or [`Clock::set`].
    pub fn fixed(at: DateTime<Utc>) -> Self {
        Self {
            fixed: Some(Arc::new(Mutex::new(truncate(at)))),
        }
    }

    pub fn now(&self) -> DateTime<Utc> {
        match &self.fixed {
            Some(at) => *at.lock().unwrap_or_else(PoisonError::into_inner),
            None => truncate(Utc::now()),
        }
    }

    /// Local wall-clock time for the `timestamp` (without time zone) columns, as Java's
    /// `LocalDateTime.now(clock)` with the system zone wrote them.
    pub fn local_now(&self) -> NaiveDateTime {
        self.now().with_timezone(&Local).naive_local()
    }

    pub fn advance(&self, by: Duration) {
        if let Some(at) = &self.fixed {
            let mut guard = at.lock().unwrap_or_else(PoisonError::into_inner);
            *guard = truncate(*guard + by);
        }
    }

    pub fn set(&self, to: DateTime<Utc>) {
        if let Some(at) = &self.fixed {
            *at.lock().unwrap_or_else(PoisonError::into_inner) = truncate(to);
        }
    }
}

fn truncate(at: DateTime<Utc>) -> DateTime<Utc> {
    at.duration_trunc(Duration::microseconds(1)).unwrap_or(at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Offset, TimeZone};

    #[test]
    fn the_clock_drops_what_the_database_cannot_store() {
        let at = Utc.timestamp_opt(1_794_346_833, 123_456_789).unwrap();
        let clock = Clock::fixed(at);
        assert_eq!(clock.now().timestamp_subsec_nanos(), 123_456_000);
        clock.advance(Duration::nanoseconds(999));
        assert_eq!(clock.now().timestamp_subsec_nanos(), 123_456_000);
        assert_eq!(Clock::system().now().timestamp_subsec_nanos() % 1_000, 0);
    }

    #[test]
    fn a_fixed_clock_moves_only_when_told() {
        let start = Utc.with_ymd_and_hms(2026, 11, 10, 12, 0, 0).unwrap();
        let clock = Clock::fixed(start);
        assert_eq!(clock.now(), start);
        assert_eq!(clock.now(), start);
        clock.advance(Duration::seconds(90));
        assert_eq!(clock.now(), start + Duration::seconds(90));
        clock.advance(Duration::seconds(-30));
        assert_eq!(clock.now(), start + Duration::minutes(1));
        let later = Utc.timestamp_opt(1_800_000_000, 987_654_321).unwrap();
        clock.set(later);
        assert_eq!(clock.now().timestamp_subsec_nanos(), 987_654_000);
    }

    #[test]
    fn clones_share_the_fixed_time() {
        let clock = Clock::fixed(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap());
        let copy = clock.clone();
        copy.advance(Duration::hours(1));
        assert_eq!(clock.now(), copy.now());
    }

    #[test]
    fn the_system_clock_ignores_moves() {
        let clock = Clock::system();
        let before = clock.now();
        clock.set(Utc.with_ymd_and_hms(2000, 1, 1, 0, 0, 0).unwrap());
        clock.advance(Duration::days(-10_000));
        assert!(clock.now() >= before);
    }

    #[test]
    fn local_time_is_the_same_instant() {
        let at = Utc.with_ymd_and_hms(2026, 11, 10, 12, 0, 0).unwrap();
        let local = Clock::fixed(at).local_now();
        let offset = Local.offset_from_utc_datetime(&at.naive_utc());
        assert_eq!(
            local,
            (at + Duration::seconds(i64::from(offset.fix().local_minus_utc()))).naive_utc()
        );
    }
}

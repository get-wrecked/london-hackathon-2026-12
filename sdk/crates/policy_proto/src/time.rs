//! The wire's clock vocabulary. Every stamp that crosses the wire is on the
//! client's clock — the game machine's capture clock, the one its frames,
//! its action applies and the chunks scheduled for it are all read against
//! — as whole nanoseconds since the Unix epoch, an `i64`, fine enough to
//! place an audio sample. Spans between stamps are the same `i64`, with the
//! helpers below to cross from and to `Duration` and `SystemTime`. The
//! server's own clocks never cross the wire: an instant read from one is
//! converted at the edge ([`ns_since_epoch`]) to compare with a stamp, and
//! never written into a field the machine reads against its own clock.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const NS_PER_MS: i64 = 1_000_000;

/// A `Duration` as a span of nanoseconds.
pub fn ns_from_duration(d: Duration) -> i64 {
    d.as_nanos().min(i64::MAX as u128) as i64
}

/// `to − from` on the server's clock, signed.
pub fn ns_between(from: Instant, to: Instant) -> i64 {
    ns_from_duration(to.saturating_duration_since(from))
        - ns_from_duration(from.saturating_duration_since(to))
}

/// A span as a `Duration`; a negative span is zero.
pub fn ns_to_duration(ns: i64) -> Duration {
    Duration::from_nanos(ns.max(0) as u64)
}

/// A span in milliseconds, for a histogram.
pub fn ns_to_ms_f64(ns: i64) -> f64 {
    ns as f64 / NS_PER_MS as f64
}

/// A wall-clock instant as a stamp: nanoseconds since the Unix epoch. What
/// a client reads its clock into, and what the server reads its own into
/// to compare with a stamp. An instant before the epoch is the epoch.
pub fn ns_since_epoch(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map_or(0, ns_from_duration)
}

/// A stamp as the `SystemTime` recordings and telemetry carry; a negative
/// one is the epoch.
pub fn system_time_of(ns: i64) -> SystemTime {
    UNIX_EPOCH + ns_to_duration(ns)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_round_trip_through_system_time() {
        // A whole number of 100 ns: Windows' `SystemTime` resolves no finer.
        let t = 1_700_000_000_123_456_700;
        assert_eq!(ns_since_epoch(system_time_of(t)), t);
        assert_eq!(system_time_of(-5), UNIX_EPOCH);
    }

    #[test]
    fn spans_cross_from_and_to_durations() {
        assert_eq!(ns_from_duration(Duration::from_millis(3)), 3 * NS_PER_MS);
        assert_eq!(ns_to_duration(-1), Duration::ZERO);
        assert_eq!(ns_to_ms_f64(1_500_000), 1.5);
        let now = Instant::now();
        let later = now + Duration::from_millis(2);
        assert_eq!(ns_between(now, later), 2 * NS_PER_MS);
        assert_eq!(ns_between(later, now), -2 * NS_PER_MS);
    }
}

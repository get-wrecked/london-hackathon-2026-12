//! The wire's clock vocabulary. Every stamp that crosses the wire is on the
//! client's clock — the game machine's capture clock, the one its frames,
//! its action applies and the chunks scheduled for it are all read against
//! — so it has a type of its own, [`ClientNs`]: whole nanoseconds since the
//! Unix epoch, fine enough to place an audio sample. Spans between stamps
//! are plain signed nanoseconds (`i64`), with the helpers below to cross
//! from and to `Duration`. The server's own clocks never cross the wire;
//! anything read from one is converted at the edge, and the type stops a
//! server-clock instant from landing in a field the machine will read against
//! its own.

use bincode::{Decode, Encode};
use std::ops::{Add, Sub};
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

/// An instant on the client's clock — the game machine's capture clock — in
/// whole nanoseconds since the Unix epoch. Only spans come out of two of
/// them; an instant on another clock is another type.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Encode, Decode, serde::Serialize,
)]
pub struct ClientNs(pub u64);

impl ClientNs {
    /// A wall-clock instant. Reading "now" is each side's own business: the
    /// client has one clock and reads it into this; the server has its own and
    /// only estimates this one. An instant before the epoch is the epoch.
    pub fn from_system_time(t: SystemTime) -> Self {
        ClientNs(
            t.duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos().min(u64::MAX as u128) as u64),
        )
    }

    /// The instant as the `SystemTime` recordings and telemetry carry.
    pub fn to_system_time(self) -> SystemTime {
        UNIX_EPOCH + Duration::from_nanos(self.0)
    }

    /// Seconds since the Unix epoch, for a recording's timeline.
    pub fn secs_since_epoch(self) -> f64 {
        self.0 as f64 / 1e9
    }
}

impl Sub for ClientNs {
    type Output = i64;
    /// The span from `rhs` to `self`, signed.
    fn sub(self, rhs: ClientNs) -> i64 {
        (self.0 as i128 - rhs.0 as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }
}

impl Add<i64> for ClientNs {
    type Output = ClientNs;
    fn add(self, rhs: i64) -> ClientNs {
        ClientNs((self.0 as i128 + rhs as i128).clamp(0, u64::MAX as i128) as u64)
    }
}

impl Sub<i64> for ClientNs {
    type Output = ClientNs;
    fn sub(self, rhs: i64) -> ClientNs {
        self + -rhs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_instants_round_trip_through_system_time() {
        // A whole number of 100 ns: Windows' `SystemTime` resolves no finer.
        let t = ClientNs(1_700_000_000_123_456_700);
        assert_eq!(ClientNs::from_system_time(t.to_system_time()), t);
        assert_eq!(t - ClientNs(1_700_000_000_000_000_000), 123_456_700);
        assert_eq!(ClientNs(5) - ClientNs(7), -2);
    }

    #[test]
    fn spans_move_an_instant_and_saturate_at_the_epoch() {
        let t = ClientNs(1_000);
        assert_eq!(t + 500, ClientNs(1_500));
        assert_eq!(t - 500, ClientNs(500));
        assert_eq!(t - 5_000, ClientNs(0));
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

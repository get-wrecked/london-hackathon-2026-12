//! Sampling at the ticks of a grid: `origin + k·period − lead` on the
//! session's clock, the lead signed and unbounded, tick `k` numbering its
//! frame from zero. A capture is taken for the tick it was read for: a
//! late read takes the last elapsed tick and skips the ones before it,
//! never a burst to catch up. A lead change moves the pending tick with
//! the grid, by the whole change: a lead grown past the pending tick fires
//! it at once, and skips what it passed.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::clock::SessionClock;

/// A tick taken: the frame's number and instant, when the wait for it
/// ended, and the ticks skipped since the last one; the instants on the
/// session's clock.
pub(super) struct Tick {
    pub index: u64,
    pub at: i64,
    #[cfg_attr(not(any(test, feature = "tracy")), allow(dead_code))]
    pub woke: i64,
    pub missed: u64,
}

pub(super) struct Pacer {
    /// The session's clock: the ticks' and the waits'.
    clock: SessionClock,
    /// Where `k` counts from; fixed.
    origin: i64,
    /// How much earlier than `origin + k·period` tick `k` is, in
    /// nanoseconds; signed, unbounded.
    lead: i64,
    /// In nanoseconds.
    period: i64,
    /// The next tick, reserved, and its number: a period from now at
    /// construction, numbered 0, then the one after each tick taken,
    /// moved with a phase change.
    next: i64,
    next_index: u64,
}

impl Pacer {
    pub(super) fn new(period: Duration, clock: SessionClock) -> Self {
        Self::starting(clock.now(), period, clock)
    }

    /// A grid with its origin at `now`, the first tick a period after.
    fn starting(now: i64, period: Duration, clock: SessionClock) -> Self {
        let period = i64::try_from(period.as_nanos()).unwrap_or(i64::MAX).max(1);
        let mut pacer = Self {
            clock,
            origin: now,
            lead: 0,
            period,
            next: now,
            next_index: 0,
        };
        pacer.next = pacer.tick_after(now);
        pacer
    }

    /// The first tick after `t`, on a lead of zero.
    fn tick_after(&self, t: i64) -> i64 {
        let k = if t >= self.origin {
            t.saturating_sub(self.origin) / self.period + 1
        } else {
            0
        };
        self.origin.saturating_add(k.saturating_mul(self.period))
    }

    /// The lead the ticks take, in nanoseconds.
    pub(super) fn lead(&self) -> i64 {
        self.lead
    }

    /// Lead the ticks by `lead` nanoseconds: every tick, the pending one
    /// included, moves earlier by the change — later for a lead shrunk.
    /// The pending tick keeps its number; one moved into the past is taken
    /// at once, as late as it is, and the ticks it passed are skipped.
    pub(super) fn set_lead(&mut self, lead: i64) {
        let shift = lead - self.lead;
        self.lead = lead;
        self.next = self.next.saturating_sub(shift);
    }

    /// Sleep to the next tick, or until `cancel` fires, seen within a
    /// period: when the sleep ended. Nothing is consumed until
    /// [`Self::take`].
    pub(super) fn wait(&self, cancel: &CancellationToken) -> i64 {
        loop {
            let now = self.clock.now();
            if self.next <= now || cancel.is_cancelled() {
                return now;
            }
            let remaining = (self.next - now).min(self.period);
            std::thread::sleep(Duration::from_nanos(remaining as u64));
        }
    }

    /// The tick a read at `read_at` is taken for: the one waited for, or
    /// the last elapsed one when the read came a period or more past it,
    /// the ticks in between skipped. Reserves the next.
    pub(super) fn take(&mut self, woke: i64, read_at: i64) -> Tick {
        let tick = self.next;
        let missed = if read_at >= tick {
            (read_at.saturating_sub(tick) / self.period) as u64
        } else {
            0
        };
        let at = tick.saturating_add((missed as i64).saturating_mul(self.period));
        let index = self.next_index + missed;
        self.next = at.saturating_add(self.period);
        self.next_index = index + 1;
        Tick {
            index,
            at,
            woke,
            missed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::now_ns;

    const MS: i64 = 1_000_000;

    fn pacer(start: i64, hz: f64) -> Pacer {
        Pacer::starting(
            start,
            Duration::from_secs_f64(1.0 / hz),
            SessionClock::new(),
        )
    }

    /// The tick for a read at `at`, the wait having ended then.
    fn take_at(pacer: &mut Pacer, at: i64) -> Tick {
        pacer.take(at, at)
    }

    #[test]
    fn ticks_fall_on_the_grid_whatever_the_processing_time() {
        let start = now_ns();
        let mut pacer = pacer(start, 10.0);
        for k in 1..=10i64 {
            let at = start + 100 * MS * k;
            // Read 23 ms after the wake, before the next tick.
            let tick = pacer.take(at, at + 23 * MS);
            assert_eq!(tick.at, at);
            assert_eq!(tick.at, tick.woke);
            assert_eq!((tick.index, tick.missed), (k as u64 - 1, 0));
        }
    }

    #[test]
    fn a_slow_capture_skips_ticks_without_a_burst_and_numbers_the_gap() {
        let start = now_ns();
        let mut pacer = pacer(start, 10.0);
        take_at(&mut pacer, start + 100 * MS);
        // Overdue by 350 ms: the read is tick 3's.
        let tick = take_at(&mut pacer, start + 450 * MS);
        assert_eq!(tick.at, start + 400 * MS);
        assert_eq!((tick.index, tick.missed), (3, 2));
        assert_eq!(tick.woke - tick.at, 50 * MS);
        // Then the next tick, no burst.
        assert_eq!(pacer.next, start + 500 * MS);
    }

    #[test]
    fn a_read_delayed_past_its_tick_is_the_later_ticks() {
        let start = now_ns();
        let mut pacer = pacer(start, 10.0);
        // The backend's mutex was held: the read starts 250 ms after the
        // wake, past two more ticks.
        let tick = pacer.take(start + 100 * MS, start + 350 * MS);
        assert_eq!(tick.at, start + 300 * MS);
        assert_eq!((tick.index, tick.missed), (2, 2));
        // The next wait is for tick 3, not an immediate re-read.
        assert_eq!(pacer.next, start + 400 * MS);
    }

    #[test]
    fn a_lead_moves_the_pending_tick_with_the_grid() {
        let start = now_ns();
        let mut pacer = pacer(start, 10.0);
        take_at(&mut pacer, start + 100 * MS);
        // A lead of 30 ms: the pending 200 becomes 170.
        pacer.set_lead(30 * MS);
        assert_eq!(pacer.next, start + 170 * MS);
        let tick = take_at(&mut pacer, start + 170 * MS);
        assert_eq!((tick.index, tick.missed), (1, 0));
        // And back: the pending 270 becomes 300.
        pacer.set_lead(0);
        assert_eq!(pacer.next, start + 300 * MS);
        assert_eq!(take_at(&mut pacer, start + 300 * MS).index, 2);
        // Below zero: the pending 400 waits until 450.
        pacer.set_lead(-50 * MS);
        assert_eq!(pacer.next, start + 450 * MS);
        let tick = take_at(&mut pacer, start + 450 * MS);
        assert_eq!((tick.index, tick.missed), (3, 0));
    }

    #[test]
    fn a_lead_grown_past_the_pending_tick_takes_it_at_once_and_skips_what_it_passed() {
        let start = now_ns();
        let mut pacer = pacer(start, 10.0);
        take_at(&mut pacer, start + 100 * MS);
        // A lead of 150 ms at 140: the pending 200 becomes 50, in the past
        // by under a period — tick 1, taken now, 90 ms late.
        pacer.set_lead(150 * MS);
        let tick = take_at(&mut pacer, start + 140 * MS);
        assert_eq!(tick.at, start + 50 * MS);
        assert_eq!((tick.index, tick.missed), (1, 0));
        assert_eq!(tick.woke - tick.at, 90 * MS);
        // The grid is 100k − 150 from here: tick 2 at 150.
        let tick = take_at(&mut pacer, start + 150 * MS);
        assert_eq!(tick.at, start + 150 * MS);
        assert_eq!((tick.index, tick.missed), (2, 0));
        // 250 ms more at 150: the pending 250 becomes 0, past by a period
        // and a half — tick 3 skipped, tick 4 taken at its 100.
        pacer.set_lead(400 * MS);
        let tick = take_at(&mut pacer, start + 150 * MS);
        assert_eq!(tick.at, start + 100 * MS);
        assert_eq!((tick.index, tick.missed), (4, 1));
        assert_eq!(pacer.next, start + 200 * MS);
    }

    #[test]
    fn before_any_tick_a_lead_moves_the_first() {
        let start = now_ns();
        let mut pacer = pacer(start, 10.0);
        // At 20 ms, a lead of 30: the first tick, 100, becomes 70.
        pacer.set_lead(30 * MS);
        assert_eq!(pacer.next, start + 70 * MS);
        let tick = take_at(&mut pacer, start + 70 * MS);
        assert_eq!(tick.index, 0);
    }

    #[test]
    fn the_wait_ends_at_the_tick_and_at_once_for_one_elapsed() {
        let never = CancellationToken::new();
        let mut pacer = Pacer::new(Duration::from_millis(20), SessionClock::new());
        let woke = pacer.wait(&never);
        assert!(woke >= pacer.next);
        // The pending tick is a period on; moved a period into the past
        // by a lead, the wait ends without sleeping to it.
        let before = pacer.clock.now();
        pacer.set_lead(40 * MS);
        assert!(pacer.wait(&never) - before < 15 * MS);
    }

    #[test]
    fn a_cancel_ends_a_wait_within_a_period_whatever_the_lead_did() {
        let mut pacer = Pacer::new(Duration::from_millis(20), SessionClock::new());
        // A lead shrunk by a second: the pending tick is a second on.
        pacer.set_lead(-1_000 * MS);
        let cancel = CancellationToken::new();
        let cancelling = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            cancelling.cancel();
        });
        let before = now_ns();
        pacer.wait(&cancel);
        assert!(now_ns() - before < 100 * MS, "{}", now_ns() - before);
    }
}

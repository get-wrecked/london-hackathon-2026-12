//! The budget of consecutive failed captures a source tolerates.

use std::time::{Duration, Instant};

/// The frame source's budget of consecutive failed attempts: retry until
/// both the elapsed-time and attempt thresholds are met. Sparse sampling
/// must get several chances to recover. Each successful frame clears the
/// history, and a new source starts with a fresh one; screenshots are not
/// attempts. Time while the target is unavailable is not elapsed failure
/// time.
pub(super) struct CaptureFailures {
    /// When the failures began, moved later by the time the target was
    /// unavailable in between.
    since: Option<Instant>,
    attempts: u32,
    /// When the target became unavailable, during failures.
    paused: Option<Instant>,
    limit: Duration,
}

impl CaptureFailures {
    pub(super) const LIMIT: Duration = Duration::from_secs(5);
    const MIN_ATTEMPTS: u32 = 5;

    /// A fresh budget: failures end the source once they span `limit` and
    /// count [`Self::MIN_ATTEMPTS`].
    pub(super) fn new(limit: Duration) -> Self {
        Self {
            since: None,
            attempts: 0,
            paused: None,
            limit,
        }
    }

    /// A frame: the history clears.
    pub(super) fn reset(&mut self) {
        *self = Self::new(self.limit);
    }

    pub(super) fn failed(&mut self, error: anyhow::Error, now: Instant) -> anyhow::Result<()> {
        if let (Some(since), Some(paused)) = (&mut self.since, self.paused.take()) {
            *since += now.duration_since(paused);
        }
        let since = *self.since.get_or_insert(now);
        self.attempts = self.attempts.saturating_add(1);
        if self.attempts >= Self::MIN_ATTEMPTS && now.duration_since(since) >= self.limit {
            return Err(error.context(format!(
                "capture failed on {} consecutive attempts over {:.1} seconds; recreate the session",
                self.attempts,
                now.duration_since(since).as_secs_f64(),
            )));
        }
        Ok(())
    }

    /// The target is unavailable ([`AcquireError::Unavailable`]): not an
    /// attempt. Stop the failure clock until the next failure, keeping the
    /// attempts and time so far.
    pub(super) fn unavailable(&mut self, now: Instant) {
        if self.since.is_some() {
            self.paused.get_or_insert(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_require_both_five_seconds_and_five_attempts() {
        let failure = || anyhow::anyhow!("readback disconnected");
        let start = Instant::now();
        // At 0.2 Hz, even after 15 seconds four failures remain retryable.
        let mut failures = CaptureFailures::new(CaptureFailures::LIMIT);
        let mut now = start;
        for _ in 1..CaptureFailures::MIN_ATTEMPTS {
            failures.failed(failure(), now).unwrap();
            now += CaptureFailures::LIMIT;
        }
        let error = failures.failed(failure(), now).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("readback disconnected"));
        assert!(message.contains("5 consecutive attempts over 20.0 seconds"));

        let mut failures = CaptureFailures::new(CaptureFailures::LIMIT);
        // A burst of errors cannot use up the five-second recovery window.
        for _ in 0..20 {
            failures.failed(failure(), start).unwrap();
        }
        assert!(
            failures
                .failed(failure(), start + CaptureFailures::LIMIT)
                .is_err()
        );
    }

    #[test]
    fn unavailable_target_pauses_failure_time_and_keeps_attempts() {
        let failure = || anyhow::anyhow!("readback disconnected");
        let start = Instant::now();
        let mut failures = CaptureFailures::new(CaptureFailures::LIMIT);
        // No failures yet: there is no clock to pause.
        failures.unavailable(start);
        let mut now = start + Duration::from_secs(60);
        // Four failures within 0.3 seconds, then ten seconds without the window.
        for _ in 1..CaptureFailures::MIN_ATTEMPTS {
            failures.failed(failure(), now).unwrap();
            now += Duration::from_millis(100);
        }
        for _ in 0..100 {
            failures.unavailable(now);
            now += Duration::from_millis(100);
        }
        // The fifth failure follows 0.4 seconds of failing, not 10.4.
        failures.failed(failure(), now).unwrap();
        // The clock resumed where it paused: 4.6 seconds remain.
        now += Duration::from_millis(4500);
        failures.failed(failure(), now).unwrap();
        now += Duration::from_millis(100);
        let error = failures.failed(failure(), now).unwrap_err();
        assert!(
            format!("{error:#}").contains("7 consecutive attempts over 5.0 seconds"),
            "{error:#}"
        );

        // Sparse sampling: four failures over fifteen seconds keep both their
        // count and their time through a long absence.
        let mut failures = CaptureFailures::new(CaptureFailures::LIMIT);
        let mut now = start;
        for _ in 1..CaptureFailures::MIN_ATTEMPTS {
            failures.failed(failure(), now).unwrap();
            now += CaptureFailures::LIMIT;
        }
        failures.unavailable(now);
        now += Duration::from_secs(100);
        let error = failures.failed(failure(), now).unwrap_err();
        assert!(
            format!("{error:#}").contains("5 consecutive attempts over 20.0 seconds"),
            "{error:#}"
        );
    }
}

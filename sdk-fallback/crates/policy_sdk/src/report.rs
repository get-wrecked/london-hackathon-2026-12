//! The actions plane's account: what the scheduler received, realized and
//! dropped, counted as it happens and sent in the client's stats
//! ([`crate::Session::send_stats`]). The realized states themselves are
//! not sent: the model feeds itself the actions it committed.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use policy_proto::{ActionsStats, DropReason, DroppedCounts};

/// Where the scheduler says what became of the steps: a cheap, cloneable
/// handle. Reporting never waits.
#[derive(Clone, Default)]
pub struct ActionReporter {
    counters: Arc<ActionCounters>,
}

/// The actions plane's cumulative counts ([`ActionsStats`]).
struct ActionCounters {
    steps_received: AtomicU64,
    applied: AtomicU64,
    dropped: Mutex<DroppedCounts>,
    /// `u64::MAX` until the first state is realized.
    newest_applied_anchor: AtomicU64,
}

impl Default for ActionCounters {
    fn default() -> Self {
        Self {
            steps_received: AtomicU64::new(0),
            applied: AtomicU64::new(0),
            dropped: Mutex::new(DroppedCounts::default()),
            newest_applied_anchor: AtomicU64::new(u64::MAX),
        }
    }
}

impl ActionReporter {
    pub fn new() -> Self {
        Self::default()
    }

    /// A step arrived, whatever becomes of it.
    pub fn report_step_received(&self) {
        self.counters.steps_received.fetch_add(1, Ordering::Relaxed);
    }

    /// A state of the step anchored at `anchor` was realized.
    pub fn report_applied(&self, anchor: u64) {
        self.counters.applied.fetch_add(1, Ordering::Relaxed);
        // `MAX` is "none yet", so it never wins.
        let _ = self.counters.newest_applied_anchor.try_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |newest| (newest == u64::MAX || anchor > newest).then_some(anchor),
        );
    }

    /// A state, or an edge of one, was not realized.
    pub fn report_dropped(&self, reason: DropReason) {
        self.counters
            .dropped
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .count(reason);
    }

    /// What was reported so far.
    pub fn actions_stats(&self) -> ActionsStats {
        let counters = &self.counters;
        ActionsStats {
            steps_received: counters.steps_received.load(Ordering::Relaxed),
            applied: counters.applied.load(Ordering::Relaxed),
            dropped: *counters.dropped.lock().unwrap_or_else(|p| p.into_inner()),
            newest_applied_anchor: match counters.newest_applied_anchor.load(Ordering::Relaxed) {
                u64::MAX => None,
                anchor => Some(anchor),
            },
        }
    }
}

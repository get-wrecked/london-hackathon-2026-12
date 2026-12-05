//! The client's lead on the policy's decisions. A step says, per stream,
//! how long before its window's tick the stream's last sample had
//! arrived, or that it had not; the client adds the margin the step has
//! on its own start and the lead its anchor was captured under, and hands
//! them to a [`LeadPolicy`], which says the lead the captures take from
//! here; it goes out on a watch the frame source paces by.

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use policy_proto::{NS_PER_MS, StreamId, ns_from_duration};
use tokio::sync::watch;

use crate::transport::Step;

/// How far back the ticks' leads are kept: a decision's word comes within
/// a decision of its anchor, well inside this.
const HORIZON: Duration = Duration::from_secs(2);

/// The lead loop: the frame source's ticks, as far back as [`HORIZON`] —
/// the lead each was taken under, what says, of a decision's word, how
/// much of a stream's slack was the client's own doing; and which of them
/// a frame was sent for, what makes the word an [`Observation`] or not —
/// and the [`LeadPolicy`] each observation is put to. Shared between the
/// task that ticks, the pump that sends and the dispatcher that reads the
/// steps; the lead the policy asks goes out on a watch the task paces by.
pub struct LeadLoop {
    /// The ticks taken, by ascending instant, with the lead each was on.
    ticks: Mutex<VecDeque<(i64, i64)>>,
    /// The ticks a frame was sent for, by instant.
    sent: Mutex<BTreeSet<i64>>,
    /// The video stream the frames go on: whose slack the decisions' word
    /// is read for. `None` until the pump says.
    video: Mutex<Option<StreamId>>,
    /// The audio stream the client feeds, whose slack is read after the
    /// video's. `None` for a client feeding none.
    audio: Mutex<Option<StreamId>>,
    policy: Mutex<Box<dyn LeadPolicy>>,
    /// The lead the policy asks, in nanoseconds, as of its last word.
    lead: watch::Sender<i64>,
    /// The newest step heard, by its anchor.
    newest: Mutex<Option<u64>>,
}

/// A step older than the newest the lead loop has heard: its word on its
/// window comes too late to be taken in order, and is not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Superseded;

impl LeadLoop {
    /// The ticks' lead as `policy` asks it, starting where it says.
    pub fn new(policy: Box<dyn LeadPolicy>) -> Self {
        Self {
            ticks: Mutex::new(VecDeque::new()),
            sent: Mutex::new(BTreeSet::new()),
            video: Mutex::new(None),
            audio: Mutex::new(None),
            lead: watch::Sender::new(policy.starting_lead()),
            policy: Mutex::new(policy),
            newest: Mutex::new(None),
        }
    }

    /// The lead to capture with, as the policy moves it: what the frame
    /// source paces by.
    pub fn lead(&self) -> watch::Receiver<i64> {
        self.lead.subscribe()
    }

    /// The frames go on stream `video`: whose slack the decisions' word is
    /// read for.
    pub fn watch_video(&self, video: StreamId) {
        *self.video.lock().unwrap() = Some(video);
    }

    /// The client feeds stream `audio`: the decisions' word on it is
    /// observed.
    pub fn feed_audio(&self, audio: StreamId) {
        *self.audio.lock().unwrap() = Some(audio);
    }

    /// The handle the video task records its ticks through.
    pub fn ticks(self: &Arc<Self>) -> Ticks {
        Ticks(Arc::clone(self))
    }

    /// A tick was taken at `at` on the session's clock, on a lead of `lead`
    /// nanoseconds, whether or not it read a frame.
    fn tick(&self, at: i64, lead: i64) {
        let mut ticks = self.ticks.lock().unwrap();
        ticks.push_back((at, lead));
        let horizon = ns_from_duration(HORIZON);
        while ticks.front().is_some_and(|&(t, _)| t + horizon < at) {
            ticks.pop_front();
        }
        let mut sent = self.sent.lock().unwrap();
        *sent = sent.split_off(&at.saturating_sub(horizon));
    }

    /// The frame of the tick at `at` was sent.
    fn sent(&self, at: i64) {
        self.sent.lock().unwrap().insert(at);
    }

    /// Whether a frame of the tick at `at` was recorded as sent.
    #[cfg(test)]
    pub(crate) fn was_sent(&self, at: i64) -> bool {
        self.sent.lock().unwrap().contains(&at)
    }

    /// Whether the tick at `at` is still to come.
    fn ahead(&self, at: i64) -> bool {
        self.ticks
            .lock()
            .unwrap()
            .back()
            .is_none_or(|&(newest, _)| at > newest)
    }

    /// The lead the tick at `at` was taken under: the newest tick's at or
    /// before `at` — or the newest of all for an instant past them, as a
    /// step can reach the client before its anchor's tick when the client
    /// runs late; and the oldest kept for one before them all. Zero
    /// before any tick.
    fn lead_at(&self, at: i64) -> i64 {
        let ticks = self.ticks.lock().unwrap();
        ticks
            .iter()
            .rev()
            .find(|&&(t, _)| t <= at)
            .or(ticks.front())
            .map_or(0, |&(_, lead)| lead)
    }

    /// What `step` says of the client's pacing, with `action_lead` the
    /// step's own lead on its start and `delay` the model's: `None` for a
    /// step whose anchor the client never sent — a tick skipped, or read
    /// nothing on — whose word on the video is an extrapolation the lead
    /// cannot answer. A step whose anchor's tick is still to come — the
    /// decision ran before the client even captured it — is observed on
    /// the server's word, which says how late the anchor is. An
    /// observation is put to the policy, whose answer moves the lead.
    /// Steps may overtake each other: one older than the newest heard is
    /// [`Superseded`], so the observations stay in window order.
    pub fn observe(
        &self,
        step: &Step,
        action_lead: i64,
        delay: i64,
    ) -> Result<Option<Observation>, Superseded> {
        // Held to the end: the check and the word it lets through are one
        // step, for callers on more than one thread.
        let mut newest = self.newest.lock().unwrap();
        if newest.is_some_and(|newest| step.anchor <= newest) {
            return Err(Superseded);
        }
        *newest = Some(step.anchor);
        let anchor_at = step.anchor_at;
        if !self.ahead(anchor_at) && !self.sent.lock().unwrap().contains(&anchor_at) {
            return Ok(None);
        }
        let capture_lead = self.lead_at(anchor_at);
        let entry = |id: StreamId| {
            step.slack
                .get(usize::from(id.0))
                .copied()
                .flatten()
                .map(i64::from)
        };
        let video = (*self.video.lock().unwrap()).and_then(entry);
        let mut slacks = vec![video];
        if let Some(audio) = *self.audio.lock().unwrap() {
            slacks.push(entry(audio));
        }
        let observation = Observation {
            loop_time: video.map(|slack| delay - slack - action_lead),
            slacks,
            action_lead,
            capture_lead,
        };
        let lead =
            self.policy
                .lock()
                .unwrap()
                .observe(&observation.slacks, action_lead, capture_lead);
        self.lead.send_replace(lead);
        Ok(Some(observation))
    }
}

/// What the video task tells the lead loop: the ticks it takes, and the
/// frames it sends.
#[derive(Clone)]
pub struct Ticks(Arc<LeadLoop>);

impl Ticks {
    /// A tick was taken at `at` on the session's clock, on a lead of `lead`
    /// nanoseconds, whether or not it read a frame.
    pub fn tick(&self, at: i64, lead: i64) {
        self.0.tick(at, lead);
    }

    /// The frame of the tick at `at` was sent.
    pub fn sent(&self, at: i64) {
        self.0.sent(at);
    }
}

/// A step's word on a window whose anchor the client sent, with what the
/// client knows of the step itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    /// Per stream the client feeds, the video first and then the audio:
    /// how long before the window's tick the stream's last sample had
    /// arrived, in nanoseconds; negative, how long after the tick it
    /// came, or was due, when it had not. `None` when the server waited
    /// for it, or has no word on it — audio nothing of which reached the
    /// window, as a silent game sends none.
    pub slacks: Vec<Option<i64>>,
    /// The step's lead on its own start, in nanoseconds: its start less
    /// its arrival. Negative, it arrived late for its first state.
    pub action_lead: i64,
    /// The lead the anchor was captured under, in nanoseconds: what of
    /// the slacks is the client's own doing rather than the path's.
    pub capture_lead: i64,
    /// Capture to arrival less the anchor's slack: upload, inference and
    /// download, in nanoseconds, what the delay has to cover besides the
    /// slack and the step's lead. `None` when the slack is.
    pub loop_time: Option<i64>,
}

/// How the captures' lead on the decisions follows the observations.
pub trait LeadPolicy: Send {
    /// A step's word: `slacks` as [`Observation::slacks`], `action_lead`
    /// as [`Observation::action_lead`], `capture_lead` as
    /// [`Observation::capture_lead`]. The lead to capture with from now
    /// on, in nanoseconds: how much earlier on its grid the frame source
    /// ticks.
    fn observe(&mut self, slacks: &[Option<i64>], action_lead: i64, capture_lead: i64) -> i64;

    /// The lead to capture with before any observation, in nanoseconds.
    fn starting_lead(&self) -> i64 {
        0
    }
}

/// The lead that keeps the decisions' misses at a rate: stochastic
/// approximation of the quantile. A miss — the anchor not there by the
/// tick, or a stream there by under the margin — moves the lead up by
/// `step·(1 − miss_rate)`, anything else moves it down by
/// `step·miss_rate`, so it settles where a decision misses with
/// probability `miss_rate`. Audio not there is no miss: the server pads
/// silence, and a client sending none where the game is silent would
/// otherwise lead forever. The steps are for the margin's neighbourhood;
/// a slack past the margin by more than `surplus` is lead the margin never
/// asked for, every frame that much staler and every action chunk that
/// much later for it, and half of it is given back at once, so a phase
/// that landed early is on the margin within a few decisions rather than
/// minutes. The first measured slack seeds the lead: the tightest stream
/// says how far the phase is off, so the lead jumps to the margin less
/// that slack at once, and the steps only track from there; a stream not
/// there at the seed has its say when it first is, raising the lead by
/// what it is short. The server's first window ends at the first tick
/// after the first frame, so under no lead the first anchor can be late
/// by up to a decision period less a frame period; the lead starts there
/// ([`Self::starting_ahead`]), where the first anchor cannot be late, and
/// the seed lands from it. Until a slack is measured, a late anchor moves
/// the lead up a step. The step's own lead on its start goes unread.
#[derive(Debug, Clone)]
pub struct QuantileLead {
    /// The share of decisions allowed to miss.
    pub miss_rate: f64,
    /// A move's size, in nanoseconds, before the rate weighs it.
    pub step: i64,
    /// A slack under this is a miss, in nanoseconds.
    pub margin: i64,
    /// A slack this far past the margin is halved back at once, in
    /// nanoseconds: above the jitter the steps absorb, and the chunk span
    /// the audio's slack moves by, so the halving never lands under the
    /// margin.
    pub surplus: i64,
    /// Decisions left before another halving: the observations of the
    /// decisions already in flight when one was decided say nothing of
    /// it, and would halve again.
    pub settling: u32,
    /// The lead, in nanoseconds, once seeded; unbounded.
    pub lead: Option<i64>,
    /// Per stream, whether it has had its say in the seed.
    pub seeded: Vec<bool>,
    /// The lead before the seed, in nanoseconds: what the captures start
    /// with, and what the late anchors before the seed moved.
    pub unseeded: i64,
}

impl Default for QuantileLead {
    fn default() -> Self {
        Self {
            // A miss is an action chunk a capture period late; the lead
            // it costs is a few ms of observation age on every frame.
            miss_rate: 0.01,
            step: NS_PER_MS / 2,
            margin: 4 * NS_PER_MS,
            surplus: 10 * NS_PER_MS,
            settling: 0,
            lead: None,
            seeded: Vec::new(),
            unseeded: 0,
        }
    }
}

impl QuantileLead {
    /// Start the lead where the first anchor cannot be late: a decision
    /// period less a frame period, plus the margin.
    pub fn starting_ahead(mut self, decision: Duration, frame: Duration) -> Self {
        self.unseeded = ns_from_duration(decision) - ns_from_duration(frame) + self.margin;
        self
    }
}

impl LeadPolicy for QuantileLead {
    fn starting_lead(&self) -> i64 {
        self.unseeded
    }

    fn observe(&mut self, slacks: &[Option<i64>], _action_lead: i64, capture_lead: i64) -> i64 {
        let tightest = slacks.iter().flatten().copied().min();
        let Some(lead) = self.lead else {
            // The tightest slack says how far the phase is off, late or
            // not: go there at once, from the lead it was measured under.
            let Some(tightest) = tightest else {
                return self.unseeded;
            };
            let lead = self.unseeded + self.margin - tightest;
            self.lead = Some(lead);
            self.seeded = slacks.iter().map(Option::is_some).collect();
            // The next two observations are of decisions already in
            // flight, captured under the lead before the seed: they do
            // not see it, and would halve what the seed just set.
            self.settling = 2;
            return lead;
        };
        if self.seeded.len() < slacks.len() {
            self.seeded.resize(slacks.len(), false);
        }
        let unheard: Vec<i64> = slacks
            .iter()
            .zip(&mut self.seeded)
            .filter_map(|(slack, seeded)| {
                let slack = (!*seeded).then_some(*slack).flatten()?;
                *seeded = true;
                Some(slack)
            })
            .collect();
        if let Some(needed) = unheard
            .into_iter()
            .map(|s| capture_lead + self.margin - s)
            .max()
        {
            // A stream's first word, after the seed, never lowers the
            // lead: its slack was measured under the lead the anchor was
            // captured with, so that lead plus what the stream was short
            // is what it needs, and the lead rises to it if higher.
            let lead = lead.max(needed);
            self.lead = Some(lead);
            return lead;
        }
        let (video, others) = slacks.split_first().expect("the video's entry");
        let missed = video.is_none_or(|s| s < self.margin)
            || others.iter().flatten().any(|&s| s < self.margin);
        let settling = self.settling > 0;
        self.settling = self.settling.saturating_sub(1);
        let lead = if missed {
            lead + (self.step as f64 * (1.0 - self.miss_rate)).round() as i64
        } else if tightest.is_some_and(|t| t > self.margin + self.surplus) && !settling {
            // The next two observations are of decisions already in
            // flight, captured before this move: they do not see it.
            self.settling = 2;
            lead - (tightest.unwrap() - self.margin) / 2
        } else {
            lead - (self.step as f64 * self.miss_rate).round() as i64
        };
        self.lead = Some(lead);
        lead
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = NS_PER_MS;
    const DELAY: i64 = 100 * MS;

    /// A policy asking the step's own lead back: what reached it, visible
    /// on the watch.
    struct Echo;

    impl LeadPolicy for Echo {
        fn observe(&mut self, _: &[Option<i64>], action_lead: i64, _: i64) -> i64 {
            action_lead
        }
    }

    fn leads() -> (LeadLoop, watch::Receiver<i64>) {
        let leads = LeadLoop::new(Box::new(Echo));
        leads.watch_video(StreamId(0));
        let lead = leads.lead();
        (leads, lead)
    }

    fn ns(ms: i64) -> Option<i32> {
        Some((ms * MS) as i32)
    }

    fn at(ms: i64) -> i64 {
        ms * MS
    }

    /// A decision's word on the window anchored at `anchor_at`, on the
    /// session's clock: the video's slack, and the audio's entry when the
    /// table has audio. Each is newer than the last made.
    fn step(anchor_at: i64, video: Option<i32>, audio: Option<Option<i32>>) -> Step {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Step {
            states: Vec::new(),
            anchor: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            anchor_at,
            slack: std::iter::once(video).chain(audio).collect(),
        }
    }

    #[test]
    fn a_step_is_observed_under_the_lead_its_anchor_was_captured_with() {
        let (leads, lead) = leads();
        assert_eq!(*lead.borrow(), 0);
        leads.tick(at(100), 7 * MS);
        leads.tick(at(110), 9 * MS);
        for ms in [100, 105] {
            leads.sent(at(ms));
        }
        // The anchor at 100 ms arrived 3 ms before its tick, the step 30 ms
        // ahead of its start: the loop took the rest of the delay.
        let observed = leads
            .observe(&step(at(100), ns(3), None), 30 * MS, DELAY)
            .unwrap()
            .unwrap();
        assert_eq!(
            observed,
            Observation {
                slacks: vec![Some(3 * MS)],
                action_lead: 30 * MS,
                capture_lead: 7 * MS,
                loop_time: Some(67 * MS),
            }
        );
        // An anchor between two ticks was taken on the earlier one's lead;
        // late, its loop unknown.
        let late = leads
            .observe(&step(at(105), None, None), -5 * MS, DELAY)
            .unwrap()
            .unwrap();
        assert_eq!(
            (late.capture_lead, late.slacks.as_slice(), late.loop_time),
            (7 * MS, &[None][..], None)
        );
        // Nothing was sent for the tick at 110: its word is an
        // extrapolation, not observed, and the lead stands.
        assert_eq!(
            leads.observe(&step(at(110), ns(-30), None), 0, DELAY),
            Ok(None)
        );
        // Each word went to the policy, whose answer is on the watch.
        assert_eq!(*lead.borrow(), -5 * MS);
    }

    #[test]
    fn an_anchor_past_the_ticks_takes_the_newest_lead_and_one_before_them_the_oldest() {
        let (leads, _lead) = leads();
        // Before any tick, every anchor is still to come.
        let first = leads
            .observe(&step(at(50), ns(1), None), 0, DELAY)
            .unwrap()
            .unwrap();
        assert_eq!(first.capture_lead, 0);
        leads.tick(at(100), 3 * MS);
        leads.tick(at(110), 5 * MS);
        // A step for an anchor still to come: the client runs late, the
        // decision ran without it, and the server says how late.
        let ahead = leads
            .observe(&step(at(120), ns(-30), None), 0, DELAY)
            .unwrap()
            .unwrap();
        assert_eq!(
            (ahead.capture_lead, ahead.slacks.as_slice(), ahead.loop_time),
            (5 * MS, &[Some(-30 * MS)][..], Some(DELAY + 30 * MS))
        );
        leads.sent(at(90));
        let before = leads
            .observe(&step(at(90), ns(1), None), 0, DELAY)
            .unwrap()
            .unwrap();
        assert_eq!(before.capture_lead, 3 * MS);
    }

    #[test]
    fn a_step_older_than_the_newest_heard_is_superseded_and_moves_nothing() {
        let (leads, lead) = leads();
        leads.tick(at(100), 0);
        leads.sent(at(100));
        let older = step(at(100), ns(-30), None);
        let newer = step(at(100), ns(3), None);
        leads.observe(&newer, 0, DELAY).unwrap();
        let stands = *lead.borrow();
        assert_eq!(leads.observe(&older, 0, DELAY), Err(Superseded));
        assert_eq!(leads.observe(&newer, 0, DELAY), Err(Superseded));
        assert_eq!(*lead.borrow(), stands);
    }

    #[test]
    fn ticks_older_than_the_horizon_are_forgotten() {
        let (leads, _lead) = leads();
        leads.tick(at(0), MS);
        leads.sent(at(0));
        leads.tick(at(1_000), 2 * MS);
        leads.sent(at(1_000));
        let observed = leads
            .observe(&step(at(0), None, None), 0, DELAY)
            .unwrap()
            .unwrap();
        assert_eq!(observed.capture_lead, MS);
        leads.tick(at(2_500), 3 * MS);
        // The tick at 0 is gone, its frame with it; the one at 1 s stays.
        assert_eq!(leads.observe(&step(at(0), None, None), 0, DELAY), Ok(None));
        let kept = leads
            .observe(&step(at(1_000), None, None), 0, DELAY)
            .unwrap()
            .unwrap();
        assert_eq!(kept.capture_lead, 2 * MS);
    }

    #[test]
    fn the_audios_word_is_observed_for_a_client_feeding_audio() {
        let (leads, _lead) = leads();
        leads.tick(at(1_000), 0);
        leads.sent(at(1_000));
        let with_audio = || step(at(1_000), ns(10), Some(ns(1)));
        // A client feeding no audio reads the video alone.
        let observed = leads.observe(&with_audio(), 0, DELAY).unwrap().unwrap();
        assert_eq!(observed.slacks, [Some(10 * MS)]);
        // Feeding it, the audio's word is passed as the server gives it:
        // a slack, or none for a window nothing reached.
        leads.feed_audio(StreamId(1));
        let observed = leads.observe(&with_audio(), 0, DELAY).unwrap().unwrap();
        assert_eq!(observed.slacks, [Some(10 * MS), Some(MS)]);
        let observed = leads
            .observe(&step(at(1_000), ns(10), Some(None)), 0, DELAY)
            .unwrap()
            .unwrap();
        assert_eq!(observed.slacks, [Some(10 * MS), None]);
    }

    fn video(slack_ms: i64) -> Vec<Option<i64>> {
        vec![Some(slack_ms * MS)]
    }

    fn both(video_ms: i64, audio_ms: i64) -> Vec<Option<i64>> {
        vec![Some(video_ms * MS), Some(audio_ms * MS)]
    }

    #[test]
    fn the_lead_rises_on_a_miss_by_the_misses_share_and_falls_otherwise() {
        let mut lead = QuantileLead {
            miss_rate: 0.1,
            step: 1_000,
            margin: 4 * MS,
            surplus: 10 * MS,
            settling: 0,
            lead: Some(0),
            seeded: vec![true, true],
            unseeded: 0,
        };
        // A late anchor, then a slack under the margin: misses.
        assert_eq!(lead.observe(&[Some(-MS)], 0, 0), 900);
        assert_eq!(lead.observe(&video(3), 0, 0), 1_800);
        // Slack enough, nothing late: down, nine of these per miss at rest.
        assert_eq!(lead.observe(&video(4), 0, 0), 1_700);
        // Audio reaching the anchor by under the margin: a miss too.
        assert_eq!(lead.observe(&both(10, 3), 0, 0), 2_600);
        assert_eq!(lead.observe(&video(10), 0, 0), 2_500);
        assert_eq!(lead.observe(&both(10, 1), 0, 0), 3_400);
        lead.lead = Some(2_600);
        assert_eq!(lead.observe(&both(10, 3), 0, 0), 3_500);
        assert_eq!(lead.observe(&both(10, 4), 0, 0), 3_400);
        // Audio not there is no miss: the server pads silence.
        assert_eq!(lead.observe(&[Some(10 * MS), None], 0, 0), 3_300);
    }

    #[test]
    fn the_first_measured_slack_seeds_the_lead() {
        let mut lead = QuantileLead::default();
        // A slack of 32 ms against a 4 ms margin: 28 ms too much lead, gone
        // at once; then the steps track.
        assert_eq!(lead.observe(&video(32), 0, 0), -28 * MS);
        assert_eq!(lead.observe(&video(10), 0, 0), -28 * MS - MS / 200);
    }

    #[test]
    fn the_lead_starts_where_the_first_anchor_cannot_be_late_and_seeds_from_there() {
        // Two frames a decision: the first window's tick is up to 50 ms
        // past the anchor's arrival under no lead.
        let mut lead = QuantileLead::default()
            .starting_ahead(Duration::from_millis(100), Duration::from_millis(50));
        assert_eq!(lead.starting_lead(), 54 * MS);
        // The server waited for it: nothing measured, no move.
        assert_eq!(lead.observe(&[None], 0, 0), 54 * MS);
        assert_eq!(lead.lead, None);
        // Late by 40 ms under that lead: the seed lands on the margin from
        // there, exactly, in one step.
        assert_eq!(lead.observe(&video(-40), 0, 0), 54 * MS + 44 * MS);
        // Measured 40 ms early under the starting lead instead: down to
        // the margin, exactly.
        let mut lead = QuantileLead::default()
            .starting_ahead(Duration::from_millis(100), Duration::from_millis(50));
        assert_eq!(lead.observe(&video(40), 0, 0), 54 * MS - 36 * MS);
        // The two observations in flight, captured under the starting
        // lead, show the slack it had: no halving on their account.
        let after = lead.lead.unwrap();
        assert_eq!(lead.observe(&video(40), 0, 0), after - MS / 200);
        assert_eq!(lead.observe(&video(40), 0, 0), after - MS / 100);
        // The third would.
        assert!(lead.observe(&video(40), 0, 0) < after - 10 * MS);
    }

    #[test]
    fn the_audio_seeds_the_lead_with_the_video_or_when_it_first_speaks() {
        // Both slacks at the first observation: the tighter one, the
        // audio's, lands on the margin.
        let mut lead = QuantileLead::default();
        assert_eq!(lead.observe(&both(32, 25), 0, 0), -21 * MS);
        assert_eq!(lead.seeded, [true, true]);
        // The video alone seeds; the audio's first word, short of the
        // margin, raises the lead to what the audio needs from the lead
        // its anchor was captured under (zero here): not from the seeded
        // lead, which the audio's slack never saw.
        let mut lead = QuantileLead::default();
        assert_eq!(lead.observe(&video(32), 0, 0), -28 * MS);
        assert_eq!(lead.seeded, [true]);
        // Audio not there yet is no miss: down a step, unheard still.
        assert_eq!(
            lead.observe(&[Some(4 * MS), None], 0, 0),
            -28 * MS - MS / 200
        );
        assert_eq!(lead.seeded, [true, false]);
        assert_eq!(lead.observe(&both(4, 1), 0, 0), 3 * MS);
        assert_eq!(lead.seeded, [true, true]);
        // Audio with room to spare seeds nothing away.
        let mut lead = QuantileLead::default();
        lead.observe(&video(4), 0, 0);
        assert_eq!(lead.observe(&both(4, 20), 0, 0), 0);
    }

    #[test]
    fn a_surplus_of_slack_is_halved_back_within_a_few_decisions() {
        // Seeded on the margin (the seed's own guard against the decisions
        // in flight waived), then the ticks move: the captures arrive 40
        // ms early. Moving the lead down moves the captures later, so the
        // slack follows the lead one for one.
        let mut lead = QuantileLead::default();
        lead.observe(&video(4), 0, 0);
        lead.settling = 0;
        let mut l = lead.lead.unwrap();
        let slack = |l: i64| 44 * MS + l;
        let mut decisions = 0;
        while slack(l) > lead.margin + lead.surplus {
            l = lead.observe(&[Some(slack(l))], 0, 0);
            decisions += 1;
            assert!(
                slack(l) >= lead.margin,
                "under the margin after {decisions}"
            );
            assert!(decisions <= 10, "still {} ms of slack", slack(l) / MS);
        }
        // Two halvings, two settling steps between them.
        assert!(decisions <= 6, "{decisions} decisions");
        // Within the surplus the steps take over.
        let before = l;
        assert_eq!(lead.observe(&[Some(slack(l))], 0, 0), before - MS / 200);

        // Observations of decisions already in flight say nothing of a
        // halving: the two after one step, the third may halve again.
        let mut lead = QuantileLead::default();
        lead.observe(&video(4), 0, 0);
        lead.settling = 0;
        assert_eq!(lead.observe(&video(44), 0, 0), -20 * MS);
        assert_eq!(lead.observe(&video(44), 0, 0), -20 * MS - MS / 200);
        assert_eq!(lead.observe(&video(44), 0, 0), -20 * MS - MS / 100);
        assert!(lead.observe(&video(44), 0, 0) < -39 * MS);

        // With audio in play, its slack moves in chunk spans of 10 ms as the
        // anchor moves, and never ends up under the margin.
        for a0 in [40, 44, 45, 49, 53] {
            let mut lead = QuantileLead::default();
            lead.observe(&video(4), 0, 0);
            lead.settling = 0;
            let mut l = lead.lead.unwrap();
            let audio = |l: i64| ((a0 * MS + l) / (10 * MS)) * 10 * MS;
            let video = |l: i64| (a0 + 3) * MS + l;
            for _ in 0..10 {
                let next = lead.observe(&[Some(video(l)), Some(audio(l))], 0, 0);
                assert!(
                    audio(next) >= lead.margin,
                    "a0 {a0}: audio {} ms",
                    audio(next) / MS
                );
                assert!(
                    video(next) >= lead.margin,
                    "a0 {a0}: video {} ms",
                    video(next) / MS
                );
                l = next;
            }
            assert!(
                audio(l).min(video(l)) <= lead.margin + lead.surplus,
                "a0 {a0}: {} ms",
                audio(l).min(video(l)) / MS
            );
        }
    }
}

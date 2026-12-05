//! The actions plane's consumer: turn the policy's control states into
//! input the machine actually sees.
//!
//! A [`DeviceSink`] is one device's injection — `policy_desktop`'s
//! keyboard and mouse for this machine's OS, a host's own for a game that
//! takes input another way. It is told the device's state, and makes of
//! it what the device needs: the edges from what it holds, the motion
//! from where its axes were. The session's scheduler is the policy around
//! the sinks, in two layers. The trajectory: the states the policy wants,
//! each step's chunk overwriting it from its start on. The motion queue:
//! once a state's time has come, each device is brought to it through
//! its sink, and the sub-moves its mouse delta is spread over go on the
//! queue at their times, which no later chunk cuts — a started state
//! completes. The loop waits on nothing but the next due time of either.
//! Reported to the policy: each state once, as it starts, with its whole
//! delta (the lerp is how the state is realized, not what it is), stamped
//! at its instant on the action grid; each state dropped why.
//!
//! The vocabulary is the wire's: HID extended usages on the session's
//! devices ([`policy_proto::hid`]). A state's buttons are levels, the
//! usages held; its axes are the frame's deltas over the device's declared
//! axes (`Ready`'s table), each state's its own: a state dropped on the
//! way takes its motion with it. A sink is given each axis as a count,
//! the deltas summed since the sinks were bound. The mouse's X and Y
//! ([`policy_proto::hid::MOUSE_X`], [`MOUSE_Y`](policy_proto::hid::MOUSE_Y))
//! are spread over the state's window; every other axis is applied whole
//! at its start, in whole units — the wheel's notches.

use std::collections::VecDeque;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use policy_proto::hid;
use policy_proto::{ControlState, DeviceSpec, NS_PER_MS, ns_from_duration};
use tokio_util::sync::CancellationToken;

use crate::clock::SessionClock;
use crate::lead::Observation;
use crate::transport::Step;

/// Spread `delta` over `steps` moves that sum to it, rounded, exactly:
/// each move is the difference between consecutive rounded cumulative
/// targets. (A running float accumulator truncated per step does not: 3
/// over 5 steps accumulates to 2.9999999999999996 and sends 2 — one pixel
/// lost on ~40% of integer deltas, a large share of the motion at fine
/// action steps where a frame carries 1-7 counts.) Zero moves are kept in
/// place, so the i-th move is the i-th sub-tick's.
pub fn lerp(delta: f64, steps: u32) -> Vec<i32> {
    let mut sent = 0.0f64;
    (0..steps)
        .map(|i| {
            let target = (delta * f64::from(i + 1) / f64::from(steps)).round();
            let step = target - sent;
            sent = target;
            step as i32
        })
        .collect()
}

/// Whether an axis's delta is spread over its state's window rather than
/// applied whole at its start: the mouse's motion. The rule is by usage,
/// and one sub-grid serves every lerped axis; both want rethinking
/// before another kind of axis is lerped.
fn should_lerp(usage: u32) -> bool {
    matches!(usage, hid::MOUSE_X | hid::MOUSE_Y)
}

/// The spacing of the sub-moves a state's mouse delta is spread over
/// within its window, so the motion happens inside the frame it was
/// predicted for rather than as one jump at its start, at the same pace
/// whatever the model's action rate. Every action period is a multiple of
/// it ([`fits_lerp_interval`]).
pub const MOUSE_LERP_INTERVAL: Duration = Duration::from_millis(5);

/// Whether `action_period` is a positive multiple of
/// [`MOUSE_LERP_INTERVAL`], so its states split into whole sub-moves.
pub fn fits_lerp_interval(action_period: Duration) -> bool {
    !action_period.is_zero()
        && action_period
            .as_nanos()
            .is_multiple_of(MOUSE_LERP_INTERVAL.as_nanos())
}

/// Sub-moves a state's mouse delta is spread over in `action_period`, a
/// multiple of [`MOUSE_LERP_INTERVAL`].
pub fn lerp_steps(action_period: Duration) -> u32 {
    (action_period.as_nanos() / MOUSE_LERP_INTERVAL.as_nanos()) as u32
}

const LATE_WARN_EVERY: Duration = Duration::from_secs(1);

/// How long the scheduler sleeps between looks at the cancel token once
/// the steps have ended and only due actions remain.
const CANCEL_WAIT: Duration = Duration::from_millis(10);

/// The action path's measurement points, for callers that record them.
/// Called on the session's loops — the scheduler's thread, and for
/// [`Self::on_decision`] the task that reads the steps, so in no order
/// between the two: a hook must not block; one with slow work to do hands
/// it off.
pub trait ActionHooks: Send + Sync {
    /// A chunk arrived, `frame_to_received_ns` after the capture of the
    /// frame the policy consumed for it — the full capture → transport →
    /// inference → transport round trip. Signed: negative means the
    /// anchor's tick is still to come. Not called for a chunk that names
    /// no frame.
    fn on_chunk_received(&self, _frame_to_received_ns: i64) {}
    /// A chunk with states was scheduled, `ahead_ns` of its start;
    /// negative means it was already late. Not called for a step with no
    /// states, which has no start to be late for.
    fn on_chunk_scheduled(&self, _ahead_ns: i64) {}
    /// A step arrived: its word on the client's pacing, with what the
    /// client knows of the step, or `None` for a step whose anchor the
    /// client never sent — a tick skipped, or a frame the encode or the
    /// send lost — which says nothing of the lead. The session's, as the
    /// step comes off the wire: the scheduler does not call it.
    fn on_decision(&self, _observation: Option<&Observation>) {}
    /// A step was scheduled: the states still to realize, by ascending
    /// instant, each with the instant it is due on the session's clock.
    fn on_trajectory(&self, _planned: &[(i64, &ControlState)]) {}
    /// A state was given to the sinks: the state as the policy asked for
    /// it, at its instant on the session's clock.
    fn on_state_realized(&self, _at: i64, _state: &ControlState) {}
}

/// A caller that measures nothing.
impl ActionHooks for () {}

/// One state given to a device's sink ([`DeviceSink::apply`]). All stamps
/// on the session's clock ([`crate::Session::now`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ApplyRecord<'a> {
    /// When the state was due: a state's start, or one of its mouse
    /// sub-moves.
    pub at_ns: i64,
    /// For a step's first state on this device, the step's anchor stamp:
    /// the tick of the frame its decision was about. `None` for the rest,
    /// whose offset is the step's pacing, not latency.
    pub anchor_ns: Option<i64>,
    /// When the sink's `apply` started and returned.
    pub started_ns: i64,
    pub finished_ns: i64,
    /// What the sink was given.
    pub buttons: &'a [u32],
    pub axes: &'a [(u32, i32)],
}

/// Where a device's realization reports, for hosts that record it. Called
/// on the scheduler's thread: a hook must not block; one with slow work
/// to do hands it off.
pub trait DeviceHooks: Send + Sync {
    /// The device's sink applied a state. Not called for one it failed.
    fn on_apply(&self, _apply: &ApplyRecord<'_>) {}
}

/// A device that measures nothing.
impl DeviceHooks for () {}

/// Where the scheduler brings one device to its states. `policy_desktop`
/// has this machine's keyboard and mouse; a host whose game takes input
/// another way (an engine, an SDK lane forwarding to the game) implements
/// it itself. A sink keeps what its device holds and where its axes were,
/// and releases whatever is still down when it is dropped, whether it
/// owns its device or shares it.
pub trait DeviceSink: Send {
    /// Bring the device to this state. `buttons` are the usages held,
    /// every one of them: one held before and absent now is released, one
    /// new is pressed. `axes` are the device's declared axes, each with
    /// its count: the deltas summed since the sinks were bound, from
    /// zero, wrapping. The sink injects what the count moved by since it
    /// was last given, and takes the count as reached whether or not the
    /// injection went through, so nothing lost is made up later.
    ///
    /// A button the sink does not inject — a blocked key, a usage it does
    /// not know — is not held, and is asked again with every state that
    /// holds it. An `Err` is a device that cannot go on, and ends the
    /// session: what fails for a moment (a window that lost the focus)
    /// is the sink's to log and let pass, the next state asking again.
    fn apply(&mut self, buttons: &[u32], axes: &[(u32, i32)]) -> Result<(), ApplyError>;
}

impl DeviceSink for Box<dyn DeviceSink> {
    fn apply(&mut self, buttons: &[u32], axes: &[(u32, i32)]) -> Result<(), ApplyError> {
        (**self).apply(buttons, axes)
    }
}

/// Why a sink could not bring its device to a state: the host's own
/// failure. Any error converts, so `?` works in a sink.
#[derive(Debug)]
pub struct ApplyError(pub anyhow::Error);

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl<E: Into<anyhow::Error>> From<E> for ApplyError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}

/// Why a scheduler stopped of itself: the sink of `device` failed.
#[derive(Debug)]
pub struct SchedulerError {
    /// The device's name in the table.
    pub device: String,
    pub error: ApplyError,
}

impl std::fmt::Display for SchedulerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "device {:?}: {}", self.device, self.error)
    }
}

impl std::error::Error for SchedulerError {}

/// A device with the sink it is realized through, and what it reports to.
pub(crate) struct Bound {
    pub spec: DeviceSpec,
    pub sink: Box<dyn DeviceSink>,
    pub hooks: Arc<dyn DeviceHooks>,
}

/// Each of `devices` with the output `outputs` names it for: every device
/// one, and one only.
pub(crate) fn bind<T>(
    devices: &[DeviceSpec],
    outputs: impl IntoIterator<Item = (String, T)>,
) -> Result<Vec<(DeviceSpec, T)>, crate::BindError> {
    let mut slots: Vec<Option<T>> = devices.iter().map(|_| None).collect();
    for (name, sink) in outputs {
        let Some(index) = devices.iter().position(|spec| spec.name == name) else {
            return Err(crate::BindError::NoSuchDevice(name));
        };
        if slots[index].replace(sink).is_some() {
            return Err(crate::BindError::BoundTwice(name));
        }
    }
    devices
        .iter()
        .zip(slots)
        .map(|(spec, sink)| match sink {
            Some(sink) => Ok((spec.clone(), sink)),
            None => Err(crate::BindError::Unbound(spec.name.clone())),
        })
        .collect()
}

/// One state on the trajectory: when it is due and which window's it is,
/// by the window's anchor.
struct Planned {
    /// When it is due, on the session's clock.
    at: i64,
    anchor: u64,
    /// The anchor's instant.
    frame_timestamp: i64,
    state: ControlState,
}

/// One sub-tick of a started state's lerped axes on a device, due at
/// `at`.
struct SubMove {
    at: i64,
    /// The device's index in the table.
    device: usize,
    /// What each of the device's axes moves by, in its table's order.
    deltas: Vec<i32>,
}

/// One of the session's devices as the scheduler holds it.
struct Device {
    spec: DeviceSpec,
    sink: Box<dyn DeviceSink>,
    hooks: Arc<dyn DeviceHooks>,
    /// The anchor of the step whose state it was given last, for
    /// [`ApplyRecord::anchor_ns`].
    last_anchor: Option<u64>,
    /// The buttons of the last state started: what a sub-move's call
    /// gives again.
    buttons: Vec<u32>,
    /// Each declared axis's count, in `spec.axes`' order.
    counts: Vec<i32>,
}

/// The connection's steps, made into injected input. One trajectory holds
/// the states the policy wants, on the action grid, each tagged with its
/// step; a chunk overwrites it from its start on, since a newer step knows
/// more about the same future than an older one. Each state is realized at
/// its time — each device given its part through its sink — and its mouse
/// delta is spread over its window as sub-moves on a motion
/// queue of its own, injected at their times and cut by no later chunk: a
/// started state completes. One per connection.
pub struct ActionScheduler {
    /// The session's devices, as `Ready` listed them, each with what it
    /// is brought to its states through.
    devices: Vec<Device>,
    cancel: CancellationToken,
    hooks: Arc<dyn ActionHooks>,
    /// The model's delay: a step's first state is due this long after its
    /// anchor.
    delay: Duration,
    /// The action grid's spacing: a state's window.
    action_period: Duration,
    /// What the steps' stamps and instants are on.
    clock: SessionClock,
    /// States still to realize, by ascending `at`.
    trajectory: VecDeque<Planned>,
    /// Sub-moves of started states still to inject, by ascending `at`.
    motion: VecDeque<SubMove>,
    /// The sink that failed: nothing more is realized.
    failed: Option<SchedulerError>,
    /// The newest step scheduled, by its anchor; one arriving with an
    /// older anchor is stale, and dropped whole.
    newest_anchor: Option<u64>,
    late: LateStates,
}

impl ActionScheduler {
    /// Bring each of `devices` to its states through its sink, in the
    /// table's order, abandoning what is still planned when `cancel`
    /// fires (so nothing straddles a teardown).
    /// `action_period` is the model's action grid: a state's window, a
    /// multiple of [`MOUSE_LERP_INTERVAL`] ([`fits_lerp_interval`]).
    /// Steps are placed `delay` past their anchor's stamp, on `clock`.
    pub(crate) fn new(
        devices: Vec<Bound>,
        cancel: CancellationToken,
        action_period: Duration,
        delay: Duration,
        clock: SessionClock,
    ) -> Self {
        assert!(
            fits_lerp_interval(action_period),
            "an action period of {action_period:?} is not a multiple of {MOUSE_LERP_INTERVAL:?}"
        );
        let devices = devices
            .into_iter()
            .map(|Bound { spec, sink, hooks }| Device {
                counts: vec![0; spec.axes.len()],
                buttons: Vec::new(),
                spec,
                sink,
                hooks,
                last_anchor: None,
            })
            .collect();
        Self {
            devices,
            cancel,
            hooks: Arc::new(()),
            delay,
            action_period,
            clock,
            trajectory: VecDeque::new(),
            motion: VecDeque::new(),
            failed: None,
            newest_anchor: None,
            late: LateStates::default(),
        }
    }

    pub fn with_hooks(mut self, hooks: Arc<dyn ActionHooks>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Take each step off `steps` onto the trajectory, realize its
    /// states at their times and inject their sub-moves at theirs, until
    /// `cancel` fires — what is still planned is dropped, the states
    /// reported `Cancelled` — or the steps end and both queues are done
    /// (`Ok`). `Err` is a sink that failed: nothing is realized after it.
    /// Blocks: the caller's thread is the scheduler's, woken by a step or
    /// the next due instant.
    pub fn run(mut self, steps: mpsc::Receiver<Step>) -> Result<(), SchedulerError> {
        let mut receiving = true;
        while !self.cancel.is_cancelled() {
            if let Some(failed) = self.failed.take() {
                return Err(failed);
            }
            // The next thing due, on either queue.
            let next_state = self.trajectory.front().map(|p| p.at);
            let next_move = self.motion.front().map(|m| m.at);
            let due = match (next_state, next_move) {
                (Some(s), Some(m)) => Some(s.min(m)),
                (s, m) => s.or(m),
            }
            .map(|at| policy_proto::ns_to_duration(at - self.clock.now()));
            if !receiving && due.is_none() {
                return Ok(());
            }
            if receiving {
                // The wait is bounded so a cancel is seen: a host may
                // cancel without ending the steps.
                match steps.recv_timeout(due.map_or(CANCEL_WAIT, |d| d.min(CANCEL_WAIT))) {
                    Ok(step) => self.schedule(step, self.clock.now()),
                    Err(mpsc::RecvTimeoutError::Timeout) => self.drain_due(self.clock.now()),
                    Err(mpsc::RecvTimeoutError::Disconnected) => receiving = false,
                }
            } else {
                std::thread::sleep(due.expect("something due").min(CANCEL_WAIT));
                self.drain_due(self.clock.now());
            }
        }
        self.abandon();
        Ok(())
    }

    /// Drop what is still planned.
    pub fn abandon(&mut self) {
        self.trajectory.clear();
        // Started states' pending sub-moves: their states were reported as
        // they started, and the drop counts count states, not sub-moves.
        if !self.motion.is_empty() {
            log::debug!(
                "cancelled with {} sub-moves of started states pending",
                self.motion.len()
            );
            self.motion.clear();
        }
    }

    /// A wake-up can come a timer tick late while sub-moves are due every few
    /// ms, so handling one item per wake-up would let motion fall behind.
    fn drain_due(&mut self, now: i64) {
        while !self.cancel.is_cancelled() && self.failed.is_none() {
            let next_state = self.trajectory.front().map(|p| p.at);
            let next_move = self.motion.front().map(|m| m.at);
            // A sub-move due no later than the next state goes first: it
            // belongs to a state that has already started.
            if next_move.is_some_and(|m| m <= now && next_state.is_none_or(|s| m <= s)) {
                if let Some(m) = self.motion.pop_front() {
                    self.inject_move(m);
                }
            } else if next_state.is_some_and(|s| s <= now) {
                if let Some(planned) = self.trajectory.pop_front() {
                    self.realize(planned);
                }
            } else {
                return;
            }
        }
    }

    /// Put a step's states on the trajectory: from the step's start on, they
    /// are what is wanted — what an older step had planned from there is
    /// superseded, while what it planned before stands — except a state
    /// whose instant has passed, which is stale ([`plan_states`]); a step
    /// with nothing left to plan still supersedes from its start. A step
    /// older than the newest scheduled has nothing to add. `now` is on the
    /// clock the steps are placed on.
    fn schedule(&mut self, step: Step, now: i64) {
        // Steps travel in datagrams of their own and may overtake each
        // other: one older than the newest scheduled is stale, and dropped
        // whole.
        if self
            .newest_anchor
            .is_some_and(|newest| step.anchor <= newest)
        {
            log::debug!(
                "dropping superseded step at {} (newest {:?})",
                step.anchor,
                self.newest_anchor
            );
            return;
        }
        // The step starts the delay past its anchor's stamp, on this
        // clock: the tick the frame the decision was about was taken at,
        // whether or not the decision got it.
        let frame_timestamp = step.anchor_at;
        let delay = ns_from_duration(self.delay);
        let start_time = frame_timestamp + delay;
        self.hooks.on_chunk_received(now - frame_timestamp);
        // A step with no states — a settling one, an empty window's — has
        // no start to be measured against.
        if !step.states.is_empty() {
            self.hooks.on_chunk_scheduled(start_time - now);
        }
        let Step { states, anchor, .. } = step;
        self.newest_anchor = Some(anchor);
        let (entries, stale) = plan_states(states, start_time, now, anchor, frame_timestamp);
        // From its start on, the future is this step's: what the older step
        // had planned from there is superseded, whether or not any state of
        // this step survived — an older step's overdue state at an instant
        // this step's is stale for does not get to run instead. Before its
        // start the old plan stands: the step says nothing about that
        // stretch.
        let kept = self
            .trajectory
            .iter()
            .take_while(|p| p.at < start_time)
            .count();
        self.trajectory.truncate(kept);
        self.trajectory.extend(entries);
        // Overdue entries of the old step and late ones of this step may
        // interleave; the front must be the next due.
        self.trajectory.make_contiguous().sort_by_key(|p| p.at);
        let planned: Vec<(i64, &ControlState)> =
            self.trajectory.iter().map(|p| (p.at, &p.state)).collect();
        self.hooks.on_trajectory(&planned);

        if !stale.is_empty() {
            log::debug!(
                "dropping stale states (step at {anchor}, {} states past their instant)",
                stale.len()
            );
        }
    }

    /// Bring each device to `planned`'s state, in the table's order: its
    /// buttons, and every axis but the mouse's motion whole, in whole
    /// units, so what is injected, recorded and reported agree. The
    /// mouse's motion goes on the queue, spread over the state's window.
    /// A device the state does not name holds nothing in it. A sink that
    /// fails ends the scheduler: the devices after it are not given
    /// theirs, and the state's motion is not queued.
    fn realize(&mut self, planned: Planned) {
        let Planned {
            at,
            anchor,
            frame_timestamp,
            state,
        } = planned;

        if state.devices.len() > self.devices.len() {
            warn_undeclared(self.devices.len(), None);
        }
        let mut motion: Vec<(usize, Vec<f64>)> = Vec::new();
        for index in 0..self.devices.len() {
            let device = &mut self.devices[index];
            let (buttons, deltas): (&[u32], &[f32]) = match state.devices.get(index) {
                Some(d) => (&d.buttons, &d.axes),
                None => (&[], &[]),
            };
            if state.devices.get(index).is_some() && deltas.len() != device.spec.axes.len() {
                warn_undeclared(index, Some((deltas.len(), device.spec.axes.len())));
            }
            let mut lerped = vec![0.0; device.spec.axes.len()];
            for (((&usage, &delta), count), later) in device
                .spec
                .axes
                .iter()
                .zip(deltas)
                .zip(&mut device.counts)
                .zip(&mut lerped)
            {
                let delta = f64::from(delta);
                if should_lerp(usage) {
                    *later = delta;
                } else {
                    *count = count.wrapping_add(delta.round() as i32);
                }
            }
            device.buttons.clear();
            device.buttons.extend_from_slice(buttons);
            if self
                .apply(index, at, Some((anchor, frame_timestamp)))
                .is_err()
            {
                return;
            }
            if lerped.iter().any(|&d| d != 0.0) {
                motion.push((index, lerped));
            }
        }
        self.check_deadline(at);
        self.hooks.on_state_realized(at, &state);

        // The lerped axes' deltas, as sub-moves on the motion queue: a
        // started state's, which no later chunk cuts. The state reports the
        // whole delta: the sub-moves are its realization.
        let steps = lerp_steps(self.action_period);
        for (device, lerped) in motion {
            let moves: Vec<Vec<i32>> = lerped.iter().map(|&delta| lerp(delta, steps)).collect();
            for i in 0..steps {
                let deltas: Vec<i32> = moves.iter().map(|axis| axis[i as usize]).collect();
                if deltas.iter().any(|&d| d != 0) {
                    self.motion.push_back(SubMove {
                        at: at + ns_from_duration(MOUSE_LERP_INTERVAL * i),
                        device,
                        deltas,
                    });
                }
            }
        }
        // A state realized late, or a superseding chunk's first state near
        // the last kept one's, can queue moves due before earlier ones.
        self.motion.make_contiguous().sort_by_key(|m| m.at);
    }

    /// Give the device at `index` what it is at now, for the state due at
    /// `at`, of the step anchored at `anchor` (its number and stamp) when
    /// it is a state's start. `Err` when its sink failed.
    fn apply(&mut self, index: usize, at: i64, anchor: Option<(u64, i64)>) -> Result<(), ()> {
        let device = &mut self.devices[index];
        let axes: Vec<(u32, i32)> = device
            .spec
            .axes
            .iter()
            .copied()
            .zip(device.counts.iter().copied())
            .collect();
        let started_ns = self.clock.now();
        if let Err(error) = device.sink.apply(&device.buttons, &axes) {
            let device = device.spec.name.clone();
            self.failed = Some(SchedulerError { device, error });
            return Err(());
        }
        let anchor_ns = anchor.and_then(|(anchor, stamp)| {
            (device.last_anchor.replace(anchor) != Some(anchor)).then_some(stamp)
        });
        device.hooks.on_apply(&ApplyRecord {
            at_ns: at,
            anchor_ns,
            started_ns,
            finished_ns: self.clock.now(),
            buttons: &device.buttons,
            axes: &axes,
        });
        Ok(())
    }

    fn check_deadline(&mut self, at: i64) {
        let late_ns = self.clock.now() - at - ns_from_duration(self.action_period);
        if late_ns <= 0 {
            return;
        }
        let late = &mut self.late;
        late.count += 1;
        late.worst_ns = late.worst_ns.max(late_ns);
        if late
            .warned_at
            .is_none_or(|t| t.elapsed() >= LATE_WARN_EVERY)
        {
            log::warn!(
                "{} states injected past their deadline, the worst by {:.1} ms",
                late.count,
                late.worst_ns as f64 / NS_PER_MS as f64,
            );
            *late = LateStates {
                warned_at: Some(std::time::Instant::now()),
                ..LateStates::default()
            };
        }
    }

    /// Inject one sub-move of a started state: the device's counts moved
    /// on, its buttons as its last state left them.
    fn inject_move(&mut self, m: SubMove) {
        let device = &mut self.devices[m.device];
        for (count, delta) in device.counts.iter_mut().zip(&m.deltas) {
            *count = count.wrapping_add(*delta);
        }
        let _ = self.apply(m.device, m.at, None);
    }
}

/// A step's states as entries for the trajectory, and the stale ones:
/// a state is an instant, and one whose instant has passed by the time the
/// step arrives is not applied late — its keys would hold from the wrong
/// moment and its delta squeeze into what is left of the period, over the
/// next state's — so no instant ever starts twice.
fn plan_states(
    states: Vec<ControlState>,
    start_time: i64,
    now: i64,
    anchor: u64,
    frame_timestamp: i64,
) -> (Vec<Planned>, Vec<(i64, ControlState)>) {
    let mut stale = Vec::new();
    let mut entries = Vec::with_capacity(states.len());
    for state in states {
        let at = start_time + i64::from(state.offset_ms) * NS_PER_MS;
        if at < now {
            stale.push((at, state));
            continue;
        }
        entries.push(Planned {
            at,
            anchor,
            frame_timestamp,
            state,
        });
    }
    (entries, stale)
}

/// A state naming a device or axes the table did not declare: the table
/// is read, the rest skipped, logged once.
fn warn_undeclared(device: usize, axes: Option<(usize, usize)>) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        match axes {
            None => log::warn!(
                "a state names device {device}, which Ready did not declare (logged once)"
            ),
            Some((got, declared)) => log::warn!(
                "a state carries {got} axes for device {device}, which declared {declared} (logged once)"
            ),
        }
    }
}

#[derive(Default)]
struct LateStates {
    count: u32,
    worst_ns: i64,
    warned_at: Option<std::time::Instant>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use policy_proto::DeviceState;
    use std::sync::Mutex;

    const KEY_W: u32 = 0x0007_001a;
    const KEY_A: u32 = 0x0007_0004;
    const KEY_D: u32 = 0x0007_0007;
    const KEY_F: u32 = 0x0007_0009;
    const TAB: u32 = 0x0007_002b;
    const SHIFT_LEFT: u32 = 0x0007_00e1;
    const KEYBOARD: u8 = 0;
    const MOUSE: u8 = 1;

    /// A control on one of the session's devices.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
    struct Control {
        device: u8,
        usage: u32,
    }

    /// What a device's sink makes of its states, one at a time: the
    /// tests' account of what reached the machine.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Action {
        Button { control: Control, pressed: bool },
        Move { device: u8, dx: i32, dy: i32 },
        Axis { control: Control, delta: i32 },
    }

    /// Where the tests' sinks inject: `Ok(false)` refuses, `Err` fails.
    trait Machine: Send {
        fn apply(&mut self, action: &Action) -> anyhow::Result<bool>;
    }

    /// One device's sink over a machine the test's devices share: the
    /// edges from what it holds, releases first, then what each axis
    /// moved by since it was last given.
    struct Edges {
        device: u8,
        machine: Arc<Mutex<dyn Machine>>,
        held: Vec<u32>,
        counts: Vec<(u32, i32)>,
    }

    impl DeviceSink for Edges {
        fn apply(&mut self, buttons: &[u32], axes: &[(u32, i32)]) -> Result<(), ApplyError> {
            let device = self.device;
            let mut machine = self.machine.lock().unwrap();
            // The counts are reached whatever becomes of the injection.
            let was = std::mem::replace(&mut self.counts, axes.to_vec());
            let moved = |usage| {
                let count = |of: &[(u32, i32)]| of.iter().find(|a| a.0 == usage).map_or(0, |a| a.1);
                count(axes).wrapping_sub(count(&was))
            };
            let mut released: Vec<u32> = self
                .held
                .iter()
                .copied()
                .filter(|u| !buttons.contains(u))
                .collect();
            released.sort();
            let failed = |held: &mut Vec<u32>, e| {
                held.clear();
                Err(ApplyError(e))
            };
            for usage in released {
                let control = Control { device, usage };
                self.held.retain(|&u| u != usage);
                if let Err(e) = machine.apply(&Action::Button {
                    control,
                    pressed: false,
                }) {
                    return failed(&mut self.held, e);
                }
            }
            for &usage in buttons {
                if self.held.contains(&usage) {
                    continue;
                }
                let control = Control { device, usage };
                match machine.apply(&Action::Button {
                    control,
                    pressed: true,
                }) {
                    Ok(true) => self.held.push(usage),
                    Ok(false) => {}
                    Err(e) => return failed(&mut self.held, e),
                }
            }
            for &(usage, _) in axes {
                let delta = moved(usage);
                if delta == 0 || usage == hid::MOUSE_X || usage == hid::MOUSE_Y {
                    continue;
                }
                let control = Control { device, usage };
                if let Err(e) = machine.apply(&Action::Axis { control, delta }) {
                    return failed(&mut self.held, e);
                }
            }
            let (dx, dy) = (moved(hid::MOUSE_X), moved(hid::MOUSE_Y));
            if (dx, dy) != (0, 0)
                && let Err(e) = machine.apply(&Action::Move { device, dx, dy })
            {
                return failed(&mut self.held, e);
            }
            Ok(())
        }
    }

    /// A machine that records what it is asked, and refuses nothing.
    #[derive(Default)]
    struct Recording {
        actions: Vec<Action>,
    }

    impl Machine for Recording {
        fn apply(&mut self, action: &Action) -> anyhow::Result<bool> {
            self.actions.push(*action);
            Ok(true)
        }
    }

    /// The sub-moves the machine got since last asked.
    fn moves(sink: &Mutex<Recording>) -> usize {
        std::mem::take(&mut sink.lock().unwrap().actions)
            .iter()
            .filter(|a| matches!(a, Action::Move { .. }))
            .count()
    }

    /// A keyboard and a mouse with X, Y, the wheel and AC Pan.
    fn kbm() -> Vec<DeviceSpec> {
        vec![
            DeviceSpec {
                name: "keyboard".into(),
                kind: hid::KEYBOARD,
                axes: vec![],
            },
            DeviceSpec {
                name: "mouse".into(),
                kind: hid::MOUSE,
                axes: DeviceSpec::MOUSE_AXES.to_vec(),
            },
        ]
    }

    /// A scheduler on a 20 ms action grid for a model with a 100 ms
    /// delay, its keyboard and mouse both on `machine`.
    fn scheduler(machine: Arc<Mutex<dyn Machine>>) -> ActionScheduler {
        scheduler_with(machine, CancellationToken::new())
    }

    fn scheduler_with(
        machine: Arc<Mutex<dyn Machine>>,
        cancel: CancellationToken,
    ) -> ActionScheduler {
        scheduler_hooked(machine, cancel, Arc::new(()))
    }

    /// A scheduler whose every device reports to `hooks`.
    fn scheduler_hooked(
        machine: Arc<Mutex<dyn Machine>>,
        cancel: CancellationToken,
        hooks: Arc<dyn DeviceHooks>,
    ) -> ActionScheduler {
        let devices = (0u8..)
            .zip(kbm())
            .map(|(device, spec)| Bound {
                sink: Box::new(Edges {
                    device,
                    machine: Arc::clone(&machine),
                    held: Vec::new(),
                    counts: Vec::new(),
                }),
                spec,
                hooks: Arc::clone(&hooks),
            })
            .collect();
        ActionScheduler::new(
            devices,
            cancel,
            Duration::from_millis(20),
            Duration::from_millis(100),
            SessionClock::new(),
        )
    }

    /// A step anchored at `anchor_at` with `states`.
    fn step(anchor_at: i64, states: Vec<ControlState>) -> Step {
        Step {
            anchor: 1,
            anchor_at,
            slack: vec![],
            states,
        }
    }

    /// A state's sub-moves are one per `MOUSE_LERP_INTERVAL` of its window,
    /// which only a positive multiple of the interval fits.
    #[test]
    fn lerp_steps_are_one_per_interval() {
        for (period_ms, steps) in [(100, 20), (50, 10), (20, 4), (5, 1)] {
            let period = Duration::from_millis(period_ms);
            assert!(fits_lerp_interval(period), "{period_ms} ms");
            assert_eq!(lerp_steps(period), steps, "{period_ms} ms");
        }
        for period_ms in [0, 3, 33] {
            assert!(
                !fits_lerp_interval(Duration::from_millis(period_ms)),
                "{period_ms} ms"
            );
        }
    }

    #[test]
    fn a_step_is_planned_the_delay_past_its_anchor() {
        #[derive(Default)]
        struct Seen(Mutex<(Option<i64>, Vec<i64>)>);
        impl ActionHooks for Seen {
            fn on_chunk_scheduled(&self, ahead_ns: i64) {
                self.0.lock().unwrap().0 = Some(ahead_ns);
            }
            fn on_trajectory(&self, planned: &[(i64, &ControlState)]) {
                self.0.lock().unwrap().1 = planned.iter().map(|&(at, _)| at).collect();
            }
        }
        let seen = Arc::new(Seen::default());
        let mut scheduler =
            scheduler(Arc::new(Mutex::new(Recording::default()))).with_hooks(seen.clone());
        let now = scheduler.clock.now();
        scheduler.schedule(step(now, vec![state(0), state(20), state(40)]), now);
        let (ahead, instants) = seen.0.lock().unwrap().clone();
        assert_eq!(ahead, Some(100 * NS_PER_MS));
        let start = now + 100 * NS_PER_MS;
        assert_eq!(
            instants,
            [start, start + 20 * NS_PER_MS, start + 40 * NS_PER_MS]
        );
    }

    #[test]
    fn each_device_reports_the_anchor_with_its_first_state_of_a_step() {
        #[derive(Default)]
        struct Applied(Mutex<Vec<(i64, Option<i64>)>>);
        impl DeviceHooks for Applied {
            fn on_apply(&self, apply: &ApplyRecord<'_>) {
                assert!(apply.started_ns <= apply.finished_ns);
                self.0.lock().unwrap().push((apply.at_ns, apply.anchor_ns));
            }
        }
        let applied = Arc::new(Applied::default());
        let mut scheduler = scheduler_hooked(
            Arc::new(Mutex::new(Recording::default())),
            CancellationToken::new(),
            applied.clone(),
        );
        let planned = |at, anchor| Planned {
            at,
            anchor,
            frame_timestamp: anchor as i64 * 1000,
            state: state(0),
        };
        scheduler.realize(planned(10, 1));
        scheduler.realize(planned(20, 1));
        scheduler.realize(planned(30, 2));
        // Keyboard and mouse, each its own record.
        assert_eq!(
            applied.0.lock().unwrap().as_slice(),
            [
                (10, Some(1000)),
                (10, Some(1000)),
                (20, None),
                (20, None),
                (30, Some(2000)),
                (30, Some(2000)),
            ]
        );
    }

    /// What the scheduler's hooks say of a step: the margin it was
    /// scheduled by, and the instant each state was realized at.
    struct Seen {
        scheduled: mpsc::Sender<i64>,
        realized: mpsc::Sender<i64>,
    }
    impl ActionHooks for Seen {
        fn on_chunk_scheduled(&self, ahead_ns: i64) {
            let _ = self.scheduled.send(ahead_ns);
        }
        fn on_state_realized(&self, at: i64, _: &ControlState) {
            let _ = self.realized.send(at);
        }
    }

    /// A scheduler with `Seen` hooks, and the two channels the hooks
    /// report on.
    fn live(
        cancel: CancellationToken,
    ) -> (ActionScheduler, mpsc::Receiver<i64>, mpsc::Receiver<i64>) {
        let (scheduled, schedulings) = mpsc::channel();
        let (realized, realizations) = mpsc::channel();
        let scheduler = scheduler_with(Arc::new(Mutex::new(Recording::default())), cancel)
            .with_hooks(Arc::new(Seen {
                scheduled,
                realized,
            }));
        (scheduler, schedulings, realizations)
    }

    /// The hooks' next word.
    fn heard(from: &mpsc::Receiver<i64>) -> i64 {
        from.recv_timeout(Duration::from_secs(2))
            .expect("heard within two seconds")
    }

    /// The steps over, the scheduler still waits what is planned out on
    /// the wire's clock, realizes it at its instant, and returns.
    #[test]
    fn run_realizes_what_is_due_after_the_steps_end() {
        let (scheduler, schedulings, realizations) = live(CancellationToken::new());
        let now = scheduler.clock.now();
        let started = std::time::Instant::now();
        let (steps, queued) = mpsc::channel();
        let loop_ = std::thread::spawn(move || scheduler.run(queued));
        steps.send(step(now, vec![keys(0, &[KEY_D])])).unwrap();
        heard(&schedulings);
        drop(steps);
        assert_eq!(heard(&realizations), now + 100 * NS_PER_MS);
        assert!(
            started.elapsed() >= Duration::from_millis(90),
            "{:?}",
            started.elapsed()
        );
        loop_.join().unwrap().unwrap();
    }

    /// Run on its thread, the scheduler reads the wire's clock: the step
    /// is the delay ahead when scheduled, and its state is realized at its
    /// instant, the delay later. On another clock the step would be
    /// decades off, and nothing would be realized in two seconds.
    #[test]
    fn run_realizes_a_step_the_delay_past_its_anchor() {
        let cancel = CancellationToken::new();
        let (scheduler, schedulings, realizations) = live(cancel.clone());
        let now = scheduler.clock.now();
        let started = std::time::Instant::now();
        let (steps, queued) = mpsc::channel();
        let loop_ = std::thread::spawn(move || scheduler.run(queued));
        steps.send(step(now, vec![keys(0, &[KEY_D])])).unwrap();
        let ahead = heard(&schedulings);
        assert!(
            (50 * NS_PER_MS..=100 * NS_PER_MS).contains(&ahead),
            "{ahead}"
        );
        assert_eq!(heard(&realizations), now + 100 * NS_PER_MS);
        assert!(
            started.elapsed() >= Duration::from_millis(90),
            "{:?}",
            started.elapsed()
        );
        cancel.cancel();
        loop_.join().unwrap().unwrap();
    }

    /// A keyboard-and-mouse state asking for nothing: the mouse's axes
    /// still.
    fn state(offset_ms: u32) -> ControlState {
        ControlState {
            offset_ms,
            devices: vec![
                DeviceState::default(),
                DeviceState {
                    buttons: vec![],
                    axes: vec![0.0; 4],
                },
            ],
        }
    }

    fn keys(offset_ms: u32, keys: &[u32]) -> ControlState {
        let mut state = state(offset_ms);
        state.devices[usize::from(KEYBOARD)].buttons = keys.to_vec();
        state
    }

    /// A state moving the mouse's axes by `axes`, by usage; the rest still.
    fn mouse(offset_ms: u32, axes: &[(u32, f32)]) -> ControlState {
        let mut state = state(offset_ms);
        for &(usage, delta) in axes {
            let i = DeviceSpec::MOUSE_AXES
                .iter()
                .position(|&u| u == usage)
                .unwrap();
            state.devices[usize::from(MOUSE)].axes[i] = delta;
        }
        state
    }

    fn planned(step: u64, state: ControlState) -> Planned {
        Planned {
            at: step as i64 * 20 * NS_PER_MS,
            anchor: step,
            frame_timestamp: 0,
            state,
        }
    }

    #[test]
    fn a_late_wake_up_injects_everything_due() {
        let sink = Arc::new(Mutex::new(Recording::default()));
        let mut scheduler = scheduler(sink.clone());
        // Each state moves the mouse 10 counts.
        for step in 0..2 {
            scheduler
                .trajectory
                .push_back(planned(step, mouse(0, &[(hid::MOUSE_Y, 10.0)])));
        }
        // A tick late: all the first state's sub-moves (0, 5, 10 and 15 ms
        // on the 20 ms grid), none of the second's.
        scheduler.drain_due(16 * NS_PER_MS);
        assert_eq!(moves(&sink), 4);
        scheduler.drain_due(1_000 * NS_PER_MS);
        assert_eq!(moves(&sink), 4);
    }

    #[test]
    fn a_cancelled_scheduler_injects_nothing_more() {
        let sink = Arc::new(Mutex::new(Recording::default()));
        let mut scheduler = scheduler(sink.clone());
        scheduler
            .trajectory
            .push_back(planned(0, mouse(0, &[(hid::MOUSE_Y, 10.0)])));
        scheduler.cancel.cancel();
        scheduler.drain_due(1_000 * NS_PER_MS);
        assert_eq!(moves(&sink), 0);
    }

    #[test]
    fn a_sink_of_the_trait_alone_gets_each_states_edges() {
        let sink = Arc::new(Mutex::new(Recording::default()));
        let mut scheduler = scheduler(sink.clone());
        for (step, held) in [vec![KEY_W], Vec::new()].into_iter().enumerate() {
            scheduler
                .trajectory
                .push_back(planned(step as u64, keys(0, &held)));
        }
        scheduler.drain_due(0);
        assert_eq!(scheduler.devices[usize::from(KEYBOARD)].buttons, [KEY_W]);
        scheduler.drain_due(20 * NS_PER_MS);
        assert!(scheduler.devices[usize::from(KEYBOARD)].buttons.is_empty());
        let w = Control {
            device: KEYBOARD,
            usage: KEY_W,
        };
        assert_eq!(
            sink.lock().unwrap().actions,
            [
                Action::Button {
                    control: w,
                    pressed: true
                },
                Action::Button {
                    control: w,
                    pressed: false
                }
            ]
        );
    }

    /// What a state moves on its axes, as the sink saw it: X counts and
    /// wheel notches.
    fn moved(sink: &Mutex<Recording>) -> (i32, i32) {
        std::mem::take(&mut sink.lock().unwrap().actions)
            .iter()
            .fold((0, 0), |(x, w), a| match a {
                Action::Move { dx, .. } => (x + dx, w),
                Action::Axis { control, delta } if control.usage == hid::WHEEL => (x, w + delta),
                _ => (x, w),
            })
    }

    #[test]
    fn each_states_motion_is_its_own_in_whole_units() {
        let sink = Arc::new(Mutex::new(Recording::default()));
        let mut scheduler = scheduler(sink.clone());
        // 10 counts and a notch: applied.
        scheduler.realize(planned(
            0,
            mouse(0, &[(hid::MOUSE_X, 10.0), (hid::WHEEL, 1.0)]),
        ));
        scheduler.drain_due(1_000 * NS_PER_MS);
        assert_eq!(moved(&sink), (10, 1));
        // The next state's are its own: 20 counts, 2 notches.
        scheduler.realize(planned(
            2,
            mouse(0, &[(hid::MOUSE_X, 20.0), (hid::WHEEL, 2.0)]),
        ));
        scheduler.drain_due(1_000 * NS_PER_MS);
        assert_eq!(moved(&sink), (20, 2));
        // Nothing moved: nothing injected.
        scheduler.realize(planned(3, mouse(0, &[])));
        scheduler.drain_due(1_000 * NS_PER_MS);
        assert_eq!(moved(&sink), (0, 0));
        // Fractions round per state: 0.4 of a notch is no notch, 0.6 of
        // a count is one.
        scheduler.realize(planned(
            4,
            mouse(0, &[(hid::MOUSE_X, 0.6), (hid::WHEEL, 0.4)]),
        ));
        scheduler.drain_due(1_000 * NS_PER_MS);
        assert_eq!(moved(&sink), (1, 0));
        scheduler.realize(planned(
            5,
            mouse(0, &[(hid::MOUSE_X, 0.6), (hid::WHEEL, 0.4)]),
        ));
        scheduler.drain_due(1_000 * NS_PER_MS);
        assert_eq!(moved(&sink), (1, 0));
    }

    #[test]
    fn a_refused_actions_motion_is_lost() {
        /// Refuses every move and every notch until told otherwise: a
        /// locked camera, a blocked wheel.
        struct Still {
            refuse: bool,
            moved: i32,
            notches: i32,
        }
        impl Machine for Still {
            fn apply(&mut self, action: &Action) -> anyhow::Result<bool> {
                match action {
                    Action::Move { dx, .. } => {
                        if self.refuse {
                            return Ok(false);
                        }
                        self.moved += dx;
                    }
                    Action::Axis { delta, .. } => {
                        if self.refuse {
                            return Ok(false);
                        }
                        self.notches += delta;
                    }
                    Action::Button { .. } => {}
                }
                Ok(true)
            }
        }
        let sink = Arc::new(Mutex::new(Still {
            refuse: true,
            moved: 0,
            notches: 0,
        }));
        let mut scheduler = scheduler(sink.clone());
        scheduler.realize(planned(
            0,
            mouse(0, &[(hid::MOUSE_X, 10.0), (hid::WHEEL, 1.0)]),
        ));
        scheduler.drain_due(1_000 * NS_PER_MS);
        assert_eq!(sink.lock().unwrap().moved, 0);
        // The refused 10 counts and the notch are gone: the next state's
        // own 5 and 2 are what moves once the sink takes them.
        sink.lock().unwrap().refuse = false;
        scheduler.realize(planned(
            1,
            mouse(0, &[(hid::MOUSE_X, 5.0), (hid::WHEEL, 2.0)]),
        ));
        scheduler.drain_due(1_000 * NS_PER_MS);
        let sink = sink.lock().unwrap();
        assert_eq!((sink.moved, sink.notches), (5, 2));
    }

    /// Fails every notch, takes everything else.
    #[derive(Default)]
    struct Broken {
        moved: i32,
    }

    impl Machine for Broken {
        fn apply(&mut self, action: &Action) -> anyhow::Result<bool> {
            match action {
                Action::Move { dx, .. } => self.moved += dx,
                Action::Axis { .. } => return Err(anyhow::anyhow!("broken")),
                Action::Button { .. } => {}
            }
            Ok(true)
        }
    }

    /// Run on its thread with the steps still coming, the scheduler
    /// returns the sink's failure, and no state after it reaches a sink.
    #[test]
    fn run_returns_a_sinks_failure_and_realizes_nothing_after_it() {
        let sink = Arc::new(Mutex::new(Broken::default()));
        let scheduler = scheduler(sink.clone());
        let now = scheduler.clock.now();
        let (steps, queued) = mpsc::channel();
        let (ended, end) = mpsc::channel();
        std::thread::spawn(move || ended.send(scheduler.run(queued)));
        // A notch, which fails, then a move 20 ms later.
        let states = vec![
            mouse(0, &[(hid::WHEEL, 1.0)]),
            mouse(20, &[(hid::MOUSE_X, 5.0)]),
        ];
        steps.send(step(now, states)).unwrap();
        let failed = end
            .recv_timeout(Duration::from_secs(2))
            .expect("ended by the failure, the steps still open")
            .unwrap_err();
        assert_eq!(failed.device, "mouse");
        assert_eq!(sink.lock().unwrap().moved, 0);
        drop(steps);
    }

    #[test]
    fn a_sink_that_fails_ends_the_scheduler() {
        let sink = Arc::new(Mutex::new(Broken::default()));
        let mut scheduler = scheduler(sink.clone());
        scheduler.trajectory.push_back(planned(
            0,
            mouse(0, &[(hid::MOUSE_X, 10.0), (hid::WHEEL, 1.0)]),
        ));
        scheduler
            .trajectory
            .push_back(planned(1, mouse(20, &[(hid::MOUSE_X, 5.0)])));
        // The notch fails: nothing of the state's motion, and no state
        // after it.
        scheduler.drain_due(1_000 * NS_PER_MS);
        assert_eq!(sink.lock().unwrap().moved, 0);
        assert_eq!(scheduler.trajectory.len(), 1);
        let failed = scheduler.failed.take().unwrap();
        assert_eq!(failed.device, "mouse");
        assert_eq!(failed.to_string(), "device \"mouse\": broken");
    }

    /// The states a sink was given: each the buttons, and the axes.
    type Given = Arc<Mutex<Vec<(Vec<u32>, Vec<(u32, i32)>)>>>;

    /// A sink that keeps the states it is given.
    struct States(Given);

    impl DeviceSink for States {
        fn apply(&mut self, buttons: &[u32], axes: &[(u32, i32)]) -> Result<(), ApplyError> {
            self.0
                .lock()
                .unwrap()
                .push((buttons.to_vec(), axes.to_vec()));
            Ok(())
        }
    }

    /// A scheduler, and what its mouse's sink gets.
    fn mouse_states() -> (ActionScheduler, Given) {
        let given = Given::default();
        let sink = |given: &Given| -> Box<dyn DeviceSink> { Box::new(States(given.clone())) };
        let sinks = [
            ("mouse".to_owned(), sink(&given)),
            ("keyboard".to_owned(), sink(&Given::default())),
        ];
        let devices = bind(&kbm(), sinks)
            .unwrap()
            .into_iter()
            .map(|(spec, sink)| Bound {
                spec,
                sink,
                hooks: Arc::new(()),
            })
            .collect();
        let scheduler = ActionScheduler::new(
            devices,
            CancellationToken::new(),
            Duration::from_millis(20),
            Duration::from_millis(100),
            SessionClock::new(),
        );
        (scheduler, given)
    }

    /// A sink is given its device's state: the buttons held, all of
    /// them, and every declared axis with its count, which only grows by
    /// what the states moved, and nothing of another device's.
    #[test]
    fn a_sink_is_given_its_devices_buttons_and_its_axes_counts() {
        let (mut scheduler, given) = mouse_states();
        let mut first = mouse(0, &[(hid::MOUSE_X, 10.0), (hid::WHEEL, 1.0)]);
        first.devices[usize::from(KEYBOARD)].buttons = vec![KEY_W];
        first.devices[usize::from(MOUSE)].buttons = vec![hid::BUTTON_1];
        scheduler.realize(planned(0, first));
        scheduler.drain_due(1_000 * NS_PER_MS);
        scheduler.realize(planned(1, mouse(0, &[(hid::MOUSE_X, -4.0)])));
        scheduler.drain_due(2_000 * NS_PER_MS);
        let given = given.lock().unwrap();
        let count = |axes: &[(u32, i32)], usage| axes.iter().find(|a| a.0 == usage).unwrap().1;
        // The state's start: the button and the notch, no motion yet.
        let (buttons, axes) = &given[0];
        assert_eq!(buttons, &[hid::BUTTON_1]);
        assert_eq!(
            axes.iter().map(|a| a.0).collect::<Vec<_>>(),
            DeviceSpec::MOUSE_AXES
        );
        assert_eq!((count(axes, hid::MOUSE_X), count(axes, hid::WHEEL)), (0, 1));
        // Its sub-moves (4 on the 20 ms grid): the same button, the count on
        // its way to 10.
        let xs: Vec<i32> = given.iter().map(|g| count(&g.1, hid::MOUSE_X)).collect();
        assert!(xs.windows(2).take(4).all(|w| w[1] >= w[0]), "{xs:?}");
        assert!(given[1..=4].iter().all(|g| g.0 == [hid::BUTTON_1]));
        assert_eq!(count(&given[4].1, hid::MOUSE_X), 10);
        // The next state lets the button go, and moves back by its own 4.
        let (buttons, axes) = given.last().unwrap();
        assert!(buttons.is_empty());
        assert_eq!((count(axes, hid::MOUSE_X), count(axes, hid::WHEEL)), (6, 1));
    }

    /// A device a state does not name holds nothing in it: what it held
    /// is released.
    #[test]
    fn a_device_a_state_does_not_name_holds_nothing() {
        let (mut scheduler, given) = mouse_states();
        let mut held = state(0);
        held.devices[usize::from(MOUSE)].buttons = vec![hid::BUTTON_1];
        scheduler.realize(planned(0, held));
        let mut keyboard_only = state(0);
        keyboard_only.devices.truncate(1);
        scheduler.realize(planned(1, keyboard_only));
        let given = given.lock().unwrap();
        assert_eq!(given[0].0, [hid::BUTTON_1]);
        assert!(given[1].0.is_empty());
    }

    #[test]
    fn a_sink_is_bound_to_the_device_of_its_name() {
        let sink = || -> Box<dyn DeviceSink> { Box::new(States(Arc::default())) };
        let both = [
            ("mouse".to_owned(), sink()),
            ("keyboard".to_owned(), sink()),
        ];
        let bound = bind(&kbm(), both).unwrap();
        let names: Vec<&str> = bound.iter().map(|(spec, _)| spec.name.as_str()).collect();
        assert_eq!(names, ["keyboard", "mouse"]);
        assert!(matches!(
            bind(&kbm(), [("mouse".to_owned(), sink())]),
            Err(crate::BindError::Unbound(name)) if name == "keyboard"
        ));
        assert!(matches!(
            bind(&kbm(), [("gamepad".to_owned(), sink())]),
            Err(crate::BindError::NoSuchDevice(name)) if name == "gamepad"
        ));
        assert!(matches!(
            bind(
                &kbm(),
                [("mouse".to_owned(), sink()), ("mouse".to_owned(), sink())]
            ),
            Err(crate::BindError::BoundTwice(name)) if name == "mouse"
        ));
    }

    #[test]
    fn a_state_whose_instant_has_passed_is_stale_at_arrival() {
        let start = 1_000 * NS_PER_MS;
        let chunk = || vec![state(0), state(20), state(40)];
        // On time: every state planned, at its instant.
        let (planned, stale) = plan_states(chunk(), start, start, 7, start);
        assert!(stale.is_empty());
        assert_eq!(
            planned.iter().map(|p| p.at).collect::<Vec<_>>(),
            [0, 20, 40].map(|ms| start + ms * NS_PER_MS)
        );
        assert!(planned.iter().all(|p| p.anchor == 7));
        // Arriving 5 ms into the first state's period: that state is stale,
        // the rest stand. A state already started at `start` by an older
        // step is thus never started a second time.
        let (planned, stale) = plan_states(chunk(), start, start + 5 * NS_PER_MS, 8, start);
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].0, start);
        assert_eq!(
            planned
                .iter()
                .map(|p| p.state.offset_ms)
                .collect::<Vec<_>>(),
            [20, 40]
        );
        // Arriving past every instant: nothing to plan.
        let (planned, stale) = plan_states(chunk(), start, start + 41 * NS_PER_MS, 9, start);
        assert!(planned.is_empty());
        assert_eq!(stale.len(), 3);
    }

    /// A press the sink refuses is asked again at every state until the
    /// sink takes it (the applier's, as its filter clears), and a press
    /// refused for good is asked for good; neither is ever released.
    #[test]
    fn refused_presses_are_asked_again_until_taken() {
        use std::sync::atomic::{AtomicBool, Ordering};

        /// The applier's contract on a refused press: `Ok(false)`, not
        /// held, so no release is owed. F is refused for good, W while
        /// `locked`.
        struct Refusing {
            locked: Arc<AtomicBool>,
            taken: Vec<Action>,
        }

        impl Machine for Refusing {
            fn apply(&mut self, action: &Action) -> anyhow::Result<bool> {
                if let Action::Button {
                    control,
                    pressed: true,
                } = action
                    && (control.usage == KEY_F
                        || (control.usage == KEY_W && self.locked.load(Ordering::Relaxed)))
                {
                    return Ok(false);
                }
                self.taken.push(*action);
                Ok(true)
            }
        }

        let locked = Arc::new(AtomicBool::new(true));
        let sink = Arc::new(Mutex::new(Refusing {
            locked: locked.clone(),
            taken: Vec::new(),
        }));
        let mut scheduler = scheduler(sink.clone());
        let taken = || std::mem::take(&mut sink.lock().unwrap().taken);
        let realize = |scheduler: &mut ActionScheduler, step, held: &[u32]| {
            scheduler.realize(planned(step, keys(0, held)));
        };
        let edge = |usage, pressed| Action::Button {
            control: Control {
                device: KEYBOARD,
                usage,
            },
            pressed,
        };

        let held = [KEY_W, KEY_D, KEY_F];
        realize(&mut scheduler, 0, &held);
        assert_eq!(taken(), [edge(KEY_D, true)]);
        realize(&mut scheduler, 1, &held);
        assert!(taken().is_empty());

        locked.store(false, Ordering::Relaxed);
        realize(&mut scheduler, 2, &held);
        assert_eq!(taken(), [edge(KEY_W, true)]);
        realize(&mut scheduler, 3, &held);
        assert!(taken().is_empty());

        realize(&mut scheduler, 4, &[]);
        let releases = taken();
        assert_eq!(releases.len(), 2);
        assert!(releases.contains(&edge(KEY_W, false)));
        assert!(releases.contains(&edge(KEY_D, false)));

        locked.store(true, Ordering::Relaxed);
        realize(&mut scheduler, 5, &[KEY_W]);
        locked.store(false, Ordering::Relaxed);
        realize(&mut scheduler, 6, &[]);
        assert!(taken().is_empty(), "a released key must not be replayed");
    }

    /// The scheduler injects, for a fixed scenario, what main's did:
    /// `tests/golden/scheduler.json` was generated on main (013cdb5914,
    /// the stack's base) by realizing the same states, as key names and
    /// per-frame deltas, through the scheduler with a hook recording every
    /// action and its instant, then translated edge for edge into the
    /// wire's vocabulary when the sink took usages: the same key by its
    /// usage, a sub-move's f64 delta as the counts it was. The devices'
    /// sinks here make the same edges of the states they are given. Its
    /// sub-moves were regenerated when they went from 5 per 50 ms frame to
    /// one per `MOUSE_LERP_INTERVAL` (5 ms).
    #[test]
    fn the_scheduler_injects_what_mains_did() {
        type Frame = (u32, &'static [u32], &'static [u32], i32, i32, i32, i32);
        const DECISIONS: &[&[Frame]] = &[
            &[
                (0, &[KEY_W], &[], 3, -1, 0, 0),
                (50, &[KEY_W, KEY_A], &[], 2, 0, 1, 0),
            ],
            &[
                (0, &[KEY_A], &[hid::BUTTON_1], 0, 0, 0, 0),
                (50, &[], &[hid::BUTTON_1], -7, 4, 0, -1),
            ],
            &[
                (0, &[], &[], 1, 1, 2, 0),
                (50, &[TAB, SHIFT_LEFT], &[], 0, 0, 0, 0),
            ],
            &[
                (0, &[SHIFT_LEFT], &[], 12, -3, -1, 1),
                (50, &[], &[hid::BUTTON_4], 0, 0, 0, 0),
            ],
        ];
        const GOLDEN: &str = include_str!("../tests/golden/scheduler.json");

        /// Every action the machine is asked, with the instant of the
        /// state the sinks were given it for: the apply's record follows
        /// the actions it made.
        #[derive(Default)]
        struct Trace {
            actions: Mutex<Vec<(Option<i64>, String)>>,
        }
        impl DeviceHooks for Trace {
            fn on_apply(&self, apply: &ApplyRecord<'_>) {
                let mut actions = self.actions.lock().unwrap();
                for action in actions.iter_mut().rev().take_while(|a| a.0.is_none()) {
                    action.0 = Some(apply.at_ns);
                }
            }
        }
        struct Traced(Arc<Trace>);
        impl Machine for Traced {
            fn apply(&mut self, action: &Action) -> anyhow::Result<bool> {
                let mut actions = self.0.actions.lock().unwrap();
                actions.push((None, format!("{action:?}")));
                Ok(true)
            }
        }
        let trace = Arc::new(Trace::default());
        // Main's generator ran on a 50 ms action grid, as the arcade does.
        let mut scheduler = scheduler_hooked(
            Arc::new(Mutex::new(Traced(trace.clone()))),
            CancellationToken::new(),
            trace.clone(),
        );
        scheduler.action_period = Duration::from_millis(50);
        let base = 1_000_000 * NS_PER_MS;
        for (k, decision) in DECISIONS.iter().enumerate() {
            for (offset_ms, keys, buttons, dx, dy, wy, wx) in decision.iter().copied() {
                let at = base + (k as i64 * 100 + i64::from(offset_ms)) * NS_PER_MS;
                let mut state = state(offset_ms);
                state.devices[usize::from(KEYBOARD)].buttons = keys.to_vec();
                state.devices[usize::from(MOUSE)].buttons = buttons.to_vec();
                state.devices[usize::from(MOUSE)].axes =
                    [dx, dy, wy, wx].map(|v| v as f32).to_vec();
                scheduler.realize(Planned {
                    at,
                    anchor: k as u64,
                    frame_timestamp: base,
                    state,
                });
                scheduler.drain_due(at + 49 * NS_PER_MS);
            }
        }
        scheduler.drain_due(i64::MAX / 2);
        let golden: Vec<(i64, String)> = serde_json::from_str(GOLDEN).unwrap();
        let got: Vec<(i64, String)> = trace
            .actions
            .lock()
            .unwrap()
            .iter()
            .map(|(at, a)| ((at.expect("applied") - base) / NS_PER_MS, a.clone()))
            .collect();
        assert_eq!(got, golden);
    }
}

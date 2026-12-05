//! The actions plane's consumer: turn the policy's control states into
//! input the machine actually sees.
//!
//! An [`ActionsSink`] is the injection itself — `policy_input`'s
//! `ActionsApplier` for this machine's OS, a host's own for a game that
//! takes input another way. The session's scheduler is the policy around the
//! sink, in two layers. The trajectory: the states the policy wants, each
//! step's chunk overwriting it from its start on. The motion queue: once a
//! state's time has come, its edges are derived from what the scheduler
//! holds through the sink and injected, and the sub-moves its mouse delta
//! is spread over go on the queue at their times, which no later chunk
//! cuts — a started state completes. The loop waits on nothing but the
//! next due time of either. Reported to the policy: each state once, as
//! it starts, with its whole delta (the lerp is how the state is realized,
//! not what it is), stamped at its instant on the action grid; each state
//! dropped why.
//!
//! The vocabulary is the wire's: HID extended usages on the session's
//! devices ([`policy_proto::hid`]). A state's buttons are levels, the
//! usages held; its axes are the frame's deltas over the device's declared
//! axes (`Ready`'s table), each state's its own: a state dropped on the
//! way takes its motion with it. The mouse's X and Y
//! ([`policy_proto::hid::MOUSE_X`], [`MOUSE_Y`](policy_proto::hid::MOUSE_Y))
//! are spread over the state's window; every other axis is applied whole
//! at its start, in whole units — the wheel's notches — a delta that
//! rounds to none being no edge rather than a blocked one.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use policy_proto::hid;
use policy_proto::{ActionsMsg, ControlState, DeviceSpec, DropReason, NS_PER_MS, ns_from_duration};
use tokio_util::sync::CancellationToken;

use crate::ActionReporter;
use crate::lead::{LeadLoop, Observation};

/// A control on one of the session's devices: the device's index in the
/// table `Ready` gave, and the control's HID extended usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Control {
    pub device: u8,
    pub usage: u32,
}

/// What the scheduler asks a sink to inject, one at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// A key or button's edge: pressed, or released.
    Button { control: Control, pressed: bool },
    /// One sub-move of a state's mouse delta, in counts, on `device`.
    Move { device: u8, dx: i32, dy: i32 },
    /// Another axis's whole delta for the state, in the axis's units: the
    /// wheel's notches, + up; AC Pan's, + right.
    Axis { control: Control, delta: i32 },
}

/// Spread `(delta_x, delta_y)` over `steps` moves that sum to it exactly:
/// each move is the difference between consecutive rounded cumulative
/// targets. (A running float accumulator truncated per step does not: 3
/// over 5 steps accumulates to 2.9999999999999996 and sends 2 — one pixel
/// lost on ~40% of integer deltas, a large share of the motion at fine
/// action steps where a frame carries 1-7 counts.) Zero moves are kept in
/// place, so the i-th move is the i-th sub-tick's.
pub fn lerp(delta_x: f64, delta_y: f64, steps: u32) -> Vec<(f64, f64)> {
    if steps == 0 || (delta_x == 0.0 && delta_y == 0.0) {
        return Vec::new();
    }
    let (mut sent_x, mut sent_y) = (0.0f64, 0.0f64);
    (0..steps)
        .map(|i| {
            let frac = f64::from(i + 1) / f64::from(steps);
            let (target_x, target_y) = ((delta_x * frac).round(), (delta_y * frac).round());
            let step = (target_x - sent_x, target_y - sent_y);
            sent_x = target_x;
            sent_y = target_y;
            step
        })
        .collect()
}

/// Keys no policy injected before the usage wire. The scheduler parsed
/// key names then, and these are the keys every Medal spelling of which
/// its table lacked, so a press of one was skipped. It still is, before
/// the sink, warned about once, so the vocabulary executes as it did;
/// delete an entry to let the key through. (PrintScreen is not here: the
/// table lacked `Snapshot` but read `PrintScreen`, the same key.)
pub const NEVER_INJECTED: &[u32] = &[
    0x0007_0074, // Open (Execute)
    0x0007_007f, // AudioVolumeMute
    0x0007_0080, // AudioVolumeUp
    0x0007_0081, // AudioVolumeDown
    0x0007_0085, // NumpadComma (AbntC2)
    0x0007_0087, // IntlRo (AbntC1)
    0x0007_008a, // Convert (IMEConvert)
    0x0007_008b, // NonConvert (IMENonconvert)
    0x0007_0090, // Lang1 (HangulMode)
    0x0007_0091, // Lang2 (HanjaMode)
    0x000c_00b5, // MediaTrackNext
    0x000c_00b6, // MediaTrackPrevious
    0x000c_0183, // MediaSelect
    0x000c_0192, // LaunchApp2
    0x000c_0194, // LaunchApp1
];

/// Whether the scheduler injects presses of `usage` ([`NEVER_INJECTED`]).
fn injectable(usage: u32) -> bool {
    use std::sync::{Mutex, PoisonError};
    if !NEVER_INJECTED.contains(&usage) {
        return true;
    }
    static WARNED: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    let mut warned = WARNED.lock().unwrap_or_else(PoisonError::into_inner);
    if !warned.contains(&usage) {
        warned.push(usage);
        log::warn!(
            "control {} is never injected: skipped (logged once)",
            hid::describe(usage)
        );
    }
    false
}

/// Sub-moves a frame's mouse delta is spread over within its window, so
/// the motion happens inside the frame it was predicted for rather than as
/// one jump at its start.
pub const MOUSE_LERP_STEPS: u32 = 5;

const LATE_WARN_EVERY: Duration = Duration::from_secs(1);

/// How long the scheduler sleeps between looks at the cancel token once
/// the steps have ended and only due actions remain.
const CANCEL_WAIT: Duration = Duration::from_millis(10);

/// The action path's measurement points, for callers that record them.
pub trait ActionHooks: Send + Sync {
    /// A chunk arrived, `frame_to_received_ns` after the capture of the
    /// frame the policy consumed for it — the full capture → transport →
    /// inference → transport round trip. Signed: negative means the wall
    /// clock jumped backwards. Not called for a chunk that names no frame.
    fn on_chunk_received(&self, _frame_to_received_ns: i64) {}
    /// A chunk with states was scheduled, `ahead_ns` of its start;
    /// negative means it was already late. Not called for a step with no
    /// states, which has no start to be late for.
    fn on_chunk_scheduled(&self, _ahead_ns: i64) {}
    /// An action is about to be injected, for the state due at `at_ns` on
    /// the capture clock.
    fn on_action_commanded(&self, _at_ns: i64, _action: &Action) {}
    /// One state's edges were injected, taking `elapsed`.
    /// `frame_to_applied_ns` is set for a step's *first* state only: the
    /// signed span from the consumed frame's capture to the injection. Later
    /// states are excluded — their offset is intentional pacing, not latency.
    fn on_actions_applied(&self, _elapsed: Duration, _frame_to_applied_ns: Option<i64>) {}
    /// A step arrived: its word on the client's pacing, with what the
    /// client knows of the step, or `None` for a step whose anchor the
    /// client never sent — a tick skipped, or a frame the encode or the
    /// send lost — which says nothing of the lead.
    fn on_decision(&self, _observation: Option<&Observation>) {}
    /// A step was scheduled: the states still to realize, by ascending
    /// instant, each with the instant it is due.
    fn on_trajectory(&self, _planned: &[(i64, &ControlState)]) {}
    /// A state's edges were injected: the state as the policy asked for
    /// it, at its instant.
    fn on_state_realized(&self, _at: i64, _state: &ControlState) {}
}

/// A caller that measures nothing.
impl ActionHooks for () {}

/// Where the scheduler injects. `policy_input::ActionsApplier` is the OS's; a host
/// whose game takes input another way (an engine, an SDK lane forwarding
/// to the game) implements it itself. The scheduler keeps what it holds
/// from what it injected and injects no releases of its own at the end:
/// a sink releases whatever is still down when it is dropped, whether it
/// owns its device or shares it (`policy_desktop::SharedApplier`).
pub trait ActionsSink: Send {
    /// Inject `action` as the policy's: a key or button edge, a mouse
    /// sub-move, a wheel's notches. `Ok(false)` means it was refused and
    /// not injected — a blocked key, a usage the sink does not know — as
    /// opposed to an injection that failed, after which what is held is
    /// unknown.
    fn apply(&mut self, action: &Action) -> Result<bool, Box<dyn std::error::Error>>;
}

/// One state on the trajectory: when it is due and which window's it is,
/// by the window's anchor.
struct Planned {
    /// When it is due, on the capture clock.
    at: i64,
    anchor: u64,
    /// The anchor's instant.
    frame_timestamp: i64,
    state: ControlState,
}

/// One sub-move of a started state's mouse delta, due at `at`.
struct Move {
    at: i64,
    device: u8,
    dx: i32,
    dy: i32,
}

/// The connection's steps, made into injected input. One trajectory holds
/// the states the policy wants, on the action grid, each tagged with its
/// step; a chunk overwrites it from its start on, since a newer step knows
/// more about the same future than an older one. Each state is realized at
/// its time — the edges from what the applier holds to what the state holds
/// — and its mouse delta is spread over its window as sub-moves on a motion
/// queue of its own, injected at their times and cut by no later chunk: a
/// started state completes. What the policy gets back through the
/// [`ActionReporter`] is each state as it starts — what is held after its
/// edges and the delta it sets in motion, at its instant — while a state
/// or edge dropped is counted, by why. One per connection.
pub(crate) struct ActionScheduler {
    sink: Box<dyn ActionsSink>,
    /// The session's devices, as `Ready` listed them: what a state's
    /// entries and axes are read by.
    devices: Vec<DeviceSpec>,
    /// The keys and mouse buttons down through the sink: each press it
    /// took, less each release. What a state's edges are derived from,
    /// and what is reported as the state realized.
    down: HashSet<Control>,
    cancel: CancellationToken,
    reporter: ActionReporter,
    hooks: Arc<dyn ActionHooks>,
    /// The leads the frame source's ticks were on: what judges a step's
    /// word on its anchor.
    leads: Arc<LeadLoop>,
    /// The model's delay: a step's first state is due this long after its
    /// anchor.
    delay: Duration,
    /// The action grid's spacing: a state's window.
    action_period: Duration,
    /// States still to realize, by ascending `at`.
    trajectory: VecDeque<Planned>,
    /// Sub-moves of started states still to inject, by ascending `at`.
    motion: VecDeque<Move>,
    /// The newest step scheduled, by its anchor; one arriving with an
    /// older anchor is stale, and dropped whole.
    newest_anchor: Option<u64>,
    /// The anchor of the step whose state was realized last, for
    /// `frame_to_applied`.
    last_anchor_applied: Option<u64>,
    late: LateStates,
    /// In lockstep, the sim clock's now, which stands in for the capture
    /// clock's: set as the world steps. `None`, the capture clock runs.
    sim_now: Option<i64>,
}

impl ActionScheduler {
    /// Inject through `sink`, abandoning what is still planned when
    /// `cancel` fires (so nothing straddles a teardown), and reporting what
    /// became of each state to the policy through `reporter`.
    /// `action_period` is the model's action grid: a state's window.
    /// Steps are placed `delay` past their anchor's stamp.
    pub(crate) fn new(
        sink: Box<dyn ActionsSink>,
        devices: Vec<DeviceSpec>,
        cancel: CancellationToken,
        reporter: ActionReporter,
        action_period: Duration,
        leads: Arc<LeadLoop>,
        delay: Duration,
    ) -> Self {
        Self {
            sink,
            devices,
            down: HashSet::new(),
            cancel,
            reporter,
            hooks: Arc::new(()),
            leads,
            delay,
            action_period,
            trajectory: VecDeque::new(),
            motion: VecDeque::new(),
            newest_anchor: None,
            last_anchor_applied: None,
            late: LateStates::default(),
            sim_now: None,
        }
    }

    /// Now, on the clock the steps are placed on.
    fn now(&self) -> i64 {
        self.sim_now.unwrap_or_else(crate::clock::now_ns)
    }

    /// In lockstep: `msg` arrived with the sim clock at `now`.
    pub(crate) fn schedule_at(&mut self, msg: ActionsMsg, now: i64) {
        self.sim_now = Some(now);
        self.schedule(msg);
    }

    /// In lockstep: the sim clock reached `now`; realize what is due by then.
    pub(crate) fn advance_to(&mut self, now: i64) {
        self.sim_now = Some(now);
        self.drain_due(now);
    }

    pub(crate) fn with_hooks(mut self, hooks: Arc<dyn ActionHooks>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Take each step off `steps` onto the trajectory, realize its
    /// states at their times and inject their sub-moves at theirs, until
    /// `cancel` fires — what is still planned is dropped, the states
    /// reported `Cancelled` — or the steps end and both queues are done.
    /// Blocks: the caller's thread is the scheduler's, woken by a step or
    /// the next due instant.
    pub(crate) fn run(mut self, steps: mpsc::Receiver<ActionsMsg>) {
        let mut receiving = true;
        while !self.cancel.is_cancelled() {
            // The next thing due, on either queue.
            let next_state = self.trajectory.front().map(|p| p.at);
            let next_move = self.motion.front().map(|m| m.at);
            let due = match (next_state, next_move) {
                (Some(s), Some(m)) => Some(s.min(m)),
                (s, m) => s.or(m),
            }
            .map(|at| policy_proto::ns_to_duration(at - crate::clock::now_ns()));
            if !receiving && due.is_none() {
                return;
            }
            if receiving {
                // The sender drops with the reader, which ends with the
                // session: the wait for a step is bounded by that.
                match steps.recv_timeout(due.unwrap_or(Duration::MAX)) {
                    Ok(msg) => self.schedule(msg),
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        self.drain_due(crate::clock::now_ns());
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => receiving = false,
                }
            } else {
                std::thread::sleep(due.expect("something due").min(CANCEL_WAIT));
                self.drain_due(crate::clock::now_ns());
            }
        }
        self.abandon();
    }

    /// Drop what is still planned, the states reported `Cancelled`.
    pub(crate) fn abandon(&mut self) {
        for _ in self.trajectory.drain(..) {
            self.reporter.report_dropped(DropReason::Cancelled);
        }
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
        while !self.cancel.is_cancelled() {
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
    /// older than the newest scheduled has nothing to add.
    fn schedule(&mut self, msg: ActionsMsg) {
        let now = self.now();
        self.reporter.report_step_received();
        // Steps travel on streams of their own and may overtake each
        // other: one older than the newest scheduled is stale, and dropped
        // whole — its word on its window included, so the observations
        // stay in window order.
        if self
            .newest_anchor
            .is_some_and(|newest| msg.anchor <= newest)
        {
            log::debug!(
                "dropping superseded step at {} (newest {:?})",
                msg.anchor,
                self.newest_anchor
            );
            for _ in &msg.states {
                self.reporter.report_dropped(DropReason::Superseded);
            }
            return;
        }
        // The step starts the delay past its anchor's stamp, on this
        // clock: the tick the frame the decision was about was taken at,
        // whether or not the decision got it.
        let frame_timestamp = self.leads.offset().from_wire(msg.anchor_at);
        let delay = ns_from_duration(self.delay);
        let start_time = frame_timestamp + delay;
        self.hooks.on_chunk_received(now - frame_timestamp);
        // A step with no states — a settling one, an empty window's — has
        // no start to be measured against.
        if !msg.states.is_empty() {
            self.hooks.on_chunk_scheduled(start_time - now);
        }
        // In lockstep nothing paces the frames: there is no lead to judge,
        // and no word on one to report.
        if self.sim_now.is_none() {
            let observation = self.leads.observe(&msg, start_time - now, delay);
            self.hooks.on_decision(observation.as_ref());
        }
        let ActionsMsg { states, anchor, .. } = msg;
        self.newest_anchor = Some(anchor);
        let (entries, stale) = plan_states(states, start_time, now, anchor, frame_timestamp);
        for _ in &stale {
            self.reporter.report_dropped(DropReason::Stale);
        }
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
        for _ in self.trajectory.drain(kept..) {
            self.reporter.report_dropped(DropReason::Superseded);
        }
        self.trajectory.extend(entries);
        // Overdue entries of the old step and late ones of this step may
        // interleave; the front must be the next due.
        self.trajectory.make_contiguous().sort_by_key(|p| p.at);
        let planned: Vec<(i64, &ControlState)> =
            self.trajectory.iter().map(|p| (p.at, &p.state)).collect();
        self.hooks.on_trajectory(&planned);

        // Counted by the reporter; the client's lead log carries the rate.
        if !stale.is_empty() {
            log::debug!(
                "dropping stale states (step at {anchor}, {} states past their instant)",
                stale.len()
            );
        }
    }

    /// Release outgoing buttons before pressing new ones to avoid transient
    /// OS chords, then apply the other axes and schedule the mouse motion
    /// within this state.
    fn realize(&mut self, planned: Planned) {
        let Planned {
            at,
            anchor,
            frame_timestamp,
            state,
        } = planned;
        let started = std::time::Instant::now();

        let target: Vec<Control> = state
            .devices
            .iter()
            .enumerate()
            .flat_map(|(device, d)| {
                d.buttons.iter().map(move |&usage| Control {
                    device: device as u8,
                    usage,
                })
            })
            .filter(|c| injectable(c.usage))
            .collect();
        let mut edges: Vec<Action> = {
            let held = &self.down;
            let mut released: Vec<Control> = held
                .iter()
                .filter(|c| !target.contains(c))
                .copied()
                .collect();
            released.sort();
            // A press the sink refused is not down, so it is asked again
            // every state until it goes through or the policy lets go.
            let presses =
                target
                    .iter()
                    .filter(|c| !held.contains(c))
                    .map(|&control| Action::Button {
                        control,
                        pressed: true,
                    });
            released
                .iter()
                .map(|&control| Action::Button {
                    control,
                    pressed: false,
                })
                .chain(presses)
                .collect()
        };
        // Every axis but the mouse's motion, whole, at the state's start, in
        // whole units: what is injected, recorded and reported alike, and a
        // delta that rounds to none is no edge rather than a blocked one.
        let mut motion: Vec<(u8, f64, f64)> = Vec::new();
        for (device, usage, delta) in self.deltas(&state) {
            match usage {
                hid::MOUSE_X | hid::MOUSE_Y => {
                    let entry = match motion.iter_mut().find(|(d, _, _)| *d == device) {
                        Some(entry) => entry,
                        None => {
                            motion.push((device, 0.0, 0.0));
                            motion.last_mut().expect("just pushed")
                        }
                    };
                    if usage == hid::MOUSE_X {
                        entry.1 += delta;
                    } else {
                        entry.2 += delta;
                    }
                }
                _ => {
                    let delta = delta.round();
                    if delta != 0.0 {
                        edges.push(Action::Axis {
                            control: Control { device, usage },
                            delta: delta as i32,
                        });
                    }
                }
            }
        }

        for (i, action) in edges.iter().enumerate() {
            self.hooks.on_action_commanded(at, action);
            match self.inject(action) {
                Ok(_) => {}
                Err(()) => {
                    // The rest of the state's edges are not attempted; what
                    // is held now is still what the policy should know.
                    for _ in &edges[i + 1..] {
                        self.reporter.report_dropped(DropReason::Failed);
                    }
                    self.reporter.report_applied(anchor);
                    return;
                }
            }
        }
        self.check_deadline(at);
        let frame_to_applied =
            (self.last_anchor_applied != Some(anchor)).then(|| self.now() - frame_timestamp);
        self.last_anchor_applied = Some(anchor);
        self.hooks
            .on_actions_applied(started.elapsed(), frame_to_applied);
        self.hooks.on_state_realized(at, &state);

        // The mouse delta, spread over sub-moves on the motion queue: a
        // started state's, which no later chunk cuts. The state reports the
        // whole delta: the sub-moves are its realization.
        let interval = self.action_period / MOUSE_LERP_STEPS.max(1);
        for (device, dx, dy) in motion {
            for (i, (x, y)) in lerp(dx, dy, MOUSE_LERP_STEPS).into_iter().enumerate() {
                if x != 0.0 || y != 0.0 {
                    self.motion.push_back(Move {
                        at: at + ns_from_duration(interval * i as u32),
                        device,
                        dx: x as i32,
                        dy: y as i32,
                    });
                }
            }
        }
        // A state realized late, or a superseding chunk's first state near
        // the last kept one's, can queue moves due before earlier ones.
        self.motion.make_contiguous().sort_by_key(|m| m.at);
        self.reporter.report_applied(anchor);
    }

    /// A state's delta on each declared axis, by device and usage, zero
    /// deltas left out. A device or axes the table did not declare are
    /// skipped, logged once.
    fn deltas(&self, state: &ControlState) -> Vec<(u8, u32, f64)> {
        let mut deltas = Vec::new();
        for (device, d) in state.devices.iter().enumerate() {
            let Some(spec) = self.devices.get(device) else {
                warn_undeclared(device, None);
                continue;
            };
            if d.axes.len() != spec.axes.len() {
                warn_undeclared(device, Some((d.axes.len(), spec.axes.len())));
            }
            for (&usage, &delta) in spec.axes.iter().zip(&d.axes) {
                if delta != 0.0 {
                    deltas.push((device as u8, usage, f64::from(delta)));
                }
            }
        }
        deltas
    }

    fn check_deadline(&mut self, at: i64) {
        let late_ns = self.now() - at - ns_from_duration(self.action_period);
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

    /// Inject one sub-move of a started state's mouse delta.
    fn inject_move(&mut self, m: Move) {
        let action = Action::Move {
            device: m.device,
            dx: m.dx,
            dy: m.dy,
        };
        self.hooks.on_action_commanded(m.at, &action);
        let _ = self.inject(&action);
    }

    /// Inject one edge, keeping `down` by what became of it, and count
    /// it when it was not applied: blocked, or failed. `Ok(false)` when it
    /// was blocked; `Err` on a failure, which ends the state and leaves
    /// what is held unknown, so the next state presses its whole target.
    fn inject(&mut self, action: &Action) -> Result<bool, ()> {
        match self.sink.apply(action) {
            Ok(injected) => {
                match *action {
                    Action::Button {
                        control,
                        pressed: true,
                    } if injected => {
                        self.down.insert(control);
                    }
                    Action::Button {
                        control,
                        pressed: false,
                    } => {
                        self.down.remove(&control);
                    }
                    _ => {}
                }
                if !injected {
                    self.reporter.report_dropped(DropReason::Blocked);
                }
                Ok(injected)
            }
            Err(e) => {
                log::error!("Failed to apply action: {e}");
                self.down.clear();
                self.reporter.report_dropped(DropReason::Failed);
                Err(())
            }
        }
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

    /// A sink of the trait alone: records what it is asked, refuses
    /// nothing.
    #[derive(Default)]
    struct Recording {
        actions: Vec<Action>,
    }

    impl ActionsSink for Recording {
        fn apply(&mut self, action: &Action) -> Result<bool, Box<dyn std::error::Error>> {
            self.actions.push(*action);
            Ok(true)
        }
    }

    /// The sub-moves the sink got since last asked.
    fn moves(sink: &Mutex<Recording>) -> usize {
        std::mem::take(&mut sink.lock().unwrap().actions)
            .iter()
            .filter(|a| matches!(a, Action::Move { .. }))
            .count()
    }

    /// A sink the test keeps a handle on: lock and forward.
    struct Locked<S>(Arc<Mutex<S>>);

    impl<S: ActionsSink> ActionsSink for Locked<S> {
        fn apply(&mut self, action: &Action) -> Result<bool, Box<dyn std::error::Error>> {
            self.0.lock().unwrap().apply(action)
        }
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

    fn scheduler(sink: Box<dyn ActionsSink>) -> ActionScheduler {
        ActionScheduler::new(
            sink,
            kbm(),
            CancellationToken::new(),
            crate::ActionReporter::new(),
            Duration::from_millis(20),
            Arc::new(LeadLoop::new(
                Box::new(crate::lead::QuantileLead::default()),
                crate::clock::Offset::new(),
            )),
            Duration::from_millis(100),
        )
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
        let mut scheduler = scheduler(Box::new(Locked(sink.clone())));
        // Each state moves the mouse 10 counts.
        for step in 0..2 {
            scheduler
                .trajectory
                .push_back(planned(step, mouse(0, &[(hid::MOUSE_Y, 10.0)])));
        }
        // A tick late: all the first state's sub-moves, none of the second's.
        scheduler.drain_due(16 * NS_PER_MS);
        assert_eq!(moves(&sink), MOUSE_LERP_STEPS as usize);
        scheduler.drain_due(1_000 * NS_PER_MS);
        assert_eq!(moves(&sink), MOUSE_LERP_STEPS as usize);
    }

    #[test]
    fn a_cancelled_scheduler_injects_nothing_more() {
        let sink = Arc::new(Mutex::new(Recording::default()));
        let mut scheduler = scheduler(Box::new(Locked(sink.clone())));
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
        let mut scheduler = scheduler(Box::new(Locked(sink.clone())));
        for (step, held) in [vec![KEY_W], Vec::new()].into_iter().enumerate() {
            scheduler
                .trajectory
                .push_back(planned(step as u64, keys(0, &held)));
        }
        let names = |scheduler: &ActionScheduler| -> Vec<&str> {
            scheduler
                .down
                .iter()
                .map(|c| hid::name(c.usage).unwrap())
                .collect()
        };
        scheduler.drain_due(0);
        assert_eq!(names(&scheduler), ["KeyW"]);
        scheduler.drain_due(20 * NS_PER_MS);
        assert!(names(&scheduler).is_empty());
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
        let mut scheduler = scheduler(Box::new(Locked(sink.clone())));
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
        impl ActionsSink for Still {
            fn apply(&mut self, action: &Action) -> Result<bool, Box<dyn std::error::Error>> {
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
        let mut scheduler = scheduler(Box::new(Locked(sink.clone())));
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

    #[test]
    fn a_failed_states_motion_is_lost() {
        /// Fails every notch once, takes everything else.
        struct Flaky {
            fail: bool,
            moved: i32,
            notches: i32,
        }
        impl ActionsSink for Flaky {
            fn apply(&mut self, action: &Action) -> Result<bool, Box<dyn std::error::Error>> {
                match action {
                    Action::Move { dx, .. } => self.moved += dx,
                    Action::Axis { delta, .. } => {
                        if std::mem::take(&mut self.fail) {
                            return Err("broken".into());
                        }
                        self.notches += delta;
                    }
                    Action::Button { .. } => {}
                }
                Ok(true)
            }
        }
        let sink = Arc::new(Mutex::new(Flaky {
            fail: true,
            moved: 0,
            notches: 0,
        }));
        let mut scheduler = scheduler(Box::new(Locked(sink.clone())));
        // The notch fails, which ends the state: its motion is never queued.
        scheduler.realize(planned(
            0,
            mouse(0, &[(hid::MOUSE_X, 10.0), (hid::WHEEL, 1.0)]),
        ));
        scheduler.drain_due(1_000 * NS_PER_MS);
        assert_eq!(sink.lock().unwrap().moved, 0);
        // Both are lost: the next state moves its own.
        scheduler.realize(planned(
            1,
            mouse(0, &[(hid::MOUSE_X, 5.0), (hid::WHEEL, 1.0)]),
        ));
        scheduler.drain_due(1_000 * NS_PER_MS);
        let sink = sink.lock().unwrap();
        assert_eq!((sink.moved, sink.notches), (5, 1));
    }

    #[test]
    fn never_injected_keys_are_skipped_before_the_sink() {
        let sink = Arc::new(Mutex::new(Recording::default()));
        let mut scheduler = scheduler(Box::new(Locked(sink.clone())));
        let next_track = 0x000c_00b5;
        assert!(NEVER_INJECTED.contains(&next_track));
        scheduler.realize(planned(0, keys(0, &[next_track, KEY_W])));
        let w = Control {
            device: KEYBOARD,
            usage: KEY_W,
        };
        assert_eq!(
            sink.lock().unwrap().actions,
            [Action::Button {
                control: w,
                pressed: true
            }]
        );
        assert_eq!(scheduler.down.iter().copied().collect::<Vec<_>>(), [w]);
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

        impl ActionsSink for Refusing {
            fn apply(&mut self, action: &Action) -> Result<bool, Box<dyn std::error::Error>> {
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
        let mut scheduler = scheduler(Box::new(Locked(sink.clone())));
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
        assert!(scheduler.down.is_empty());

        locked.store(true, Ordering::Relaxed);
        realize(&mut scheduler, 5, &[KEY_W]);
        locked.store(false, Ordering::Relaxed);
        realize(&mut scheduler, 6, &[]);
        assert!(taken().is_empty(), "a released key must not be replayed");
        assert!(scheduler.down.is_empty());
    }

    /// The scheduler injects, for a fixed scenario, what main's did:
    /// `tests/golden/scheduler.json` was generated on main (013cdb5914,
    /// the stack's base) by realizing the same states, as key names and
    /// per-frame deltas, through the scheduler with a hook recording every
    /// action and its instant, then translated edge for edge into the
    /// wire's vocabulary when the sink took usages: the same key by its
    /// usage, a sub-move's f64 delta as the counts it was.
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

        struct Trace(Mutex<Vec<(i64, String)>>);
        impl ActionHooks for Trace {
            fn on_action_commanded(&self, at_ns: i64, action: &Action) {
                self.0.lock().unwrap().push((at_ns, format!("{action:?}")));
            }
        }
        let trace = Arc::new(Trace(Mutex::new(Vec::new())));
        // Main's generator ran on a 50 ms action grid, as the arcade does.
        let mut scheduler = ActionScheduler::new(
            Box::new(Recording::default()),
            kbm(),
            CancellationToken::new(),
            crate::ActionReporter::new(),
            Duration::from_millis(50),
            Arc::new(LeadLoop::new(
                Box::new(crate::lead::QuantileLead::default()),
                crate::clock::Offset::new(),
            )),
            Duration::from_millis(100),
        )
        .with_hooks(trace.clone());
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
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(at, a)| ((at - base) / NS_PER_MS, a.clone()))
            .collect();
        assert_eq!(got, golden);
    }
}

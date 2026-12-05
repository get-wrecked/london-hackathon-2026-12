//! One session: the connection, what it was told at `Ready`, and the
//! tasks it runs for the sources and the sink it is given.

use std::collections::BTreeMap;
use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use log::{info, warn};
use policy_proto::{ClientStats, Codec, StreamId};
use quinn::Endpoint;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::clock::Offset;
use crate::lead::{self, LeadLoop};
use crate::{
    ACTIONS_LIVENESS_TIMEOUT, ActionReporter, PumpStats, SEND_FRAME_TIMEOUT, STATS_EVERY,
    SendError, audio, input, packet, video,
};

/// How long [`Session::close_with_stats`] waits for the server to take
/// the final snapshot before closing regardless.
const FINAL_STATS_WAIT: Duration = Duration::from_secs(1);

/// Dial attempts before [`Session::connect`] gives up (5s apart).
const CONNECT_ATTEMPTS: u32 = 12;

/// One policy connection to open: where to dial, what to present — the
/// controller-minted admission token naming this client's identity,
/// placement, and session, and the server's certificate to pin — and what
/// the session opens with. The grant is single-use and short-lived: it
/// admits one connection. (For arcade this is the content of an
/// `arcade_game_api::PolicyConnection`, delivered per cut.)
pub struct Target {
    /// `ip:port` of the policy server.
    pub addr: String,
    /// The signed connection token, presented in the `Handshake`.
    pub token: String,
    /// The server's exact (self-signed) certificate, PEM.
    pub cert_pem: String,
}

/// Build a client QUIC endpoint for dialing policy servers, for a host
/// that dials many sessions through one socket ([`ConnectOptions::endpoint`]).
/// Deliberately configless: the trust set is per-dial (each [`Target`]
/// carries the certificate to pin), so `connect` passes its own pinned
/// config and nothing sensible exists to default to.
pub fn make_client_endpoint() -> Result<Endpoint, Box<dyn Error + Send + Sync>> {
    Ok(Endpoint::client("0.0.0.0:0".parse()?)?)
}

/// How to connect: what to send in, through which socket, and what the
/// session's tasks report to.
#[derive(Clone)]
pub struct ConnectOptions {
    /// What this client allows itself to send, per modality; a stream the
    /// server offers in none of them fails the connect. Every codec the
    /// client can produce, by default.
    pub codecs: AllowedCodecs,
    /// The endpoint to dial through; the session makes one of its own
    /// otherwise, and keeps it for its life.
    pub endpoint: Option<Endpoint>,
    /// Where the video tasks report their measures; `()` for nowhere.
    pub capture_hooks: Arc<dyn video::CaptureHooks>,
    /// Where the scheduler reports its measures; `()` for nowhere.
    pub action_hooks: Arc<dyn input::ActionHooks>,
    /// The quantiser (0–51) the video streams are encoded at when their
    /// codec is H.264; the encoder's default otherwise.
    pub h264_qp: Option<u8>,
    /// The share of decisions the lead loop lets miss, above 0 and below
    /// 1 (the connect refuses the rest): [`lead::QuantileLead::miss_rate`];
    /// its default otherwise.
    pub lead_miss_rate: Option<f64>,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            codecs: AllowedCodecs::default(),
            endpoint: None,
            capture_hooks: Arc::new(()),
            action_hooks: Arc::new(()),
            h264_qp: None,
            lead_miss_rate: None,
        }
    }
}

/// A client config pinned to `server_cert_pem` — the server's exact
/// (self-signed) certificate, delivered per dial on the [`Target`].
/// There is deliberately no CA mode: the trust set is exactly this
/// certificate, so a certificate any authority ever issued to anyone else is
/// rejected.
fn pinned_client_config(
    server_cert_pem: &str,
) -> Result<quinn::ClientConfig, Box<dyn Error + Send + Sync>> {
    use quinn::rustls::pki_types::{CertificateDer, pem::PemObject};

    let mut roots = quinn::rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(server_cert_pem.as_bytes()) {
        roots.add(cert.map_err(|e| format!("invalid connection cert_pem: {e}"))?)?;
    }
    if roots.is_empty() {
        return Err("connection carries no certificate to pin".into());
    }
    let mut client_config =
        quinn::ClientConfig::with_root_certificates(std::sync::Arc::new(roots))?;
    // Keep matched with the policy server's transport config: a fixed
    // 1200-byte MTU — Windows VPN/virtual adapters reject larger UDP
    // datagrams — and a 10s keep-alive.
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(10)));
    transport.mtu_discovery_config(None);
    transport.initial_mtu(1200);
    client_config.transport_config(std::sync::Arc::new(transport));
    Ok(client_config)
}

/// How a connection ended, once it has ([`Session::close_reason`]).
/// A session is its connection, so this is also who ended the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseReason {
    /// This side closed it ([`Session::close`], the liveness timeout,
    /// or the drop).
    Local,
    /// The server closed it, with its reason ([`policy_proto::close`]).
    Peer { code: u64, reason: String },
    /// Neither side closed it: the transport died (idle timeout, reset,
    /// protocol error).
    Lost(String),
}

impl CloseReason {
    fn from_error(err: &quinn::ConnectionError) -> Self {
        use quinn::ConnectionError as E;
        match err {
            E::LocallyClosed => CloseReason::Local,
            E::ApplicationClosed(close) => CloseReason::Peer {
                code: close.error_code.into_inner(),
                reason: String::from_utf8_lossy(&close.reason).into_owned(),
            },
            other => CloseReason::Lost(other.to_string()),
        }
    }
}

impl std::fmt::Display for CloseReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CloseReason::Local => write!(f, "closed locally"),
            CloseReason::Peer { reason, .. } => write!(f, "closed by the server: {reason}"),
            CloseReason::Lost(detail) => write!(f, "connection lost: {detail}"),
        }
    }
}

/// One authenticated connection to a policy server — one session. The
/// server's table ([`Self::streams`]) says which streams the model reads;
/// the host binds a source to each by name ([`Self::set_video_source`],
/// [`Self::set_audio_source`]) and the session samples, encodes and sends
/// from it in tasks of its own, for as long as the connection stands, and
/// realizes the model's steps through the sink the host sets
/// ([`Self::set_actions_sink`]). Dropping the client (or [`Self::close`])
/// closes the connection and ends the session, its tasks with it.
pub struct Session {
    account: Account,
    /// The session's own endpoint, when it made one: it lives as long as
    /// the connection.
    _endpoint: Option<Endpoint>,
    /// The control stream's receiving half, read once for `Ready`; held so
    /// the stream stays open.
    _control_recv: quinn::RecvStream,
    /// What this client sends, per modality: the server's offer is picked
    /// from among these.
    codecs: AllowedCodecs,
    /// The model's sample streams, from `Ready`.
    streams: policy_proto::StreamTable,
    /// The model this connection talks to, from `Ready`.
    model_id: String,
    /// The model's action grid, from `Ready`.
    action_period: Duration,
    /// The model's decision period, from `Ready`: its windows are this far
    /// apart.
    decision_period: Duration,
    /// The model's thinking time, from `Ready`: a decision's actions start
    /// this long after its anchor frame's capture.
    delay: Duration,
    /// The stream decisions anchor on, from `Ready`.
    pacing: StreamId,
    /// The model's output devices, from `Ready`: what a state's entries
    /// name by index.
    devices: Vec<policy_proto::DeviceSpec>,
    /// The session's tasks — each bound source's, the scheduler's —
    /// cancelled with the connection.
    cancel: CancellationToken,
    tasks: TaskTracker,
    /// Where each task's handle goes, for the supervisor to watch.
    outcomes: mpsc::UnboundedSender<(&'static str, JoinHandle<Outcome>)>,
    /// The loops on threads of their own, joined in [`Self::closed`].
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// The lead loop: one per session, on the pacing stream's grid.
    leads: Arc<LeadLoop>,
    capture_hooks: Arc<dyn video::CaptureHooks>,
    h264_qp: Option<u8>,
    action_hooks: Arc<dyn input::ActionHooks>,
    sink_set: Mutex<bool>,
}

/// What ends a session and says how it went: the connection, the control
/// stream's send half for the stats, and what the stats are made of. Held
/// by the handle and by the supervisor, which closes the session when a
/// task fails.
#[derive(Clone)]
struct Account {
    connection: quinn::Connection,
    control: Arc<tokio::sync::Mutex<quinn::SendStream>>,
    /// The actions plane's account, for the stats.
    actions: ActionReporter,
    /// The streams fed, each with its task's stats.
    bound: Arc<Mutex<BTreeMap<StreamId, Stats>>>,
    /// Why a task ended the session, when one did: it closed with
    /// [`policy_proto::close::CAPTURE_FAILED`].
    capture_error: Arc<Mutex<Option<String>>>,
    /// The wire's offset, taken at connect: what every stamp crosses.
    offset: Offset,
}

/// How a session task ended: on its own terms, or with a failure that
/// ends the session.
type Outcome = Result<(), String>;

/// A bound stream's task stats, by kind.
enum Stats {
    Video(video::VideoStats),
    Audio(audio::AudioStats),
}

impl Stats {
    fn snapshot(&self) -> PumpStats {
        match self {
            Stats::Video(s) => s.snapshot(),
            Stats::Audio(s) => s.snapshot(),
        }
    }
}

/// Why a source could not be bound to a stream.
#[derive(Debug)]
pub enum BindError {
    /// The table declares no stream of that name.
    NoSuchStream(String),
    /// The stream of that name is fed already.
    AlreadyBound(String),
    /// The session's actions sink is set already.
    SinkSet,
    /// The stream of that name carries another modality.
    WrongKind {
        name: String,
        is: policy_proto::ModalityKind,
        wanted: policy_proto::ModalityKind,
    },
    /// The stream cannot be fed this way.
    Unsupported(String),
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSuchStream(name) => write!(f, "the table declares no stream {name:?}"),
            Self::AlreadyBound(name) => write!(f, "stream {name:?} is fed already"),
            Self::SinkSet => write!(f, "the actions sink is set already"),
            Self::WrongKind { name, is, wanted } => {
                write!(f, "stream {name:?} carries {is:?}, not {wanted:?}")
            }
            Self::Unsupported(why) => write!(f, "{why}"),
        }
    }
}

impl Error for BindError {}

impl Session {
    /// Dial `target` and complete the handshake: connect with retries
    /// ([`CONNECT_ATTEMPTS`] × 5s), pinning the target's certificate and
    /// validating the protocol's fixed TLS name — servers are dialed by
    /// bare IP; identity comes from the pinned certificate, delivered
    /// alongside the token — then present the token as the `Handshake`,
    /// the first message on the connection's first bi stream (the control
    /// stream), and wait for the server's `Ready` on it. What the session
    /// opens with is not the connection's to say: its params are staged on
    /// the server over its control API, ahead of the dial. Nothing streams
    /// yet: the sources and the sink come after.
    pub async fn connect(
        target: &Target,
        options: &ConnectOptions,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        // A share: NaN and anything outside (0, 1) would turn the lead's
        // steps around.
        let share = |r: f64| r > 0.0 && r < 1.0;
        if let Some(rate) = options.lead_miss_rate.filter(|r| !share(*r)) {
            return Err(format!("lead_miss_rate must be above 0 and below 1, not {rate}").into());
        }
        let codecs = options.codecs.clone();
        let (endpoint, owned) = match &options.endpoint {
            Some(endpoint) => (endpoint.clone(), None),
            None => {
                let endpoint = make_client_endpoint()?;
                (endpoint.clone(), Some(endpoint))
            }
        };
        let pin = pinned_client_config(&target.cert_pem)?;
        let sockaddr: std::net::SocketAddr = target.addr.parse()?;
        let mut attempt = 0u32;
        let connection = loop {
            match endpoint
                .connect_with(pin.clone(), sockaddr, policy_proto::TLS_SERVER_NAME)?
                .await
            {
                Ok(c) => break c,
                Err(e) => {
                    attempt += 1;
                    if attempt >= CONNECT_ATTEMPTS {
                        return Err(format!(
                            "failed to connect to policy server at {} after {attempt} attempts: {e}",
                            target.addr
                        )
                        .into());
                    }
                    warn!(
                        "Failed to connect to policy server at {}: {e}; retrying in 5s \
                         (attempt {attempt}/{CONNECT_ATTEMPTS})",
                        target.addr
                    );
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        };
        info!(
            "Connected to policy server: {:?}",
            connection.remote_address()
        );

        let (mut control_send, mut control_recv) = connection.open_bi().await?;
        let handshake = policy_proto::ControlMessage::Handshake {
            token: target.token.clone(),
        };
        policy_proto::write_message(&mut control_send, &handshake).await?;

        let ready = tokio::time::timeout(
            Duration::from_secs(30),
            policy_proto::read_message(&mut control_recv),
        )
        .await
        .map_err(|_| "timed out waiting for Ready from policy server")??;
        let (model_id, streams, action_every_ms, decision_every_ms, delay_ms, pacing, devices) =
            match ready {
                policy_proto::ControlMessage::Ready {
                    model_id,
                    streams,
                    action_every_ms,
                    decision_every_ms,
                    delay_ms,
                    pacing,
                    devices,
                } => (
                    model_id,
                    streams,
                    action_every_ms,
                    decision_every_ms,
                    delay_ms,
                    pacing,
                    devices,
                ),
                other => {
                    return Err(format!("expected Ready from policy server, got {other:?}").into());
                }
            };
        streams.check_offer()?;
        for (i, spec) in streams.streams().iter().enumerate() {
            if pick(spec, &codecs).is_none() {
                return Err(format!(
                    "policy server offers sample stream {i} ({}) only in {:?}, none of which this client sends ({:?})",
                    spec.name,
                    spec.codecs,
                    codecs.for_modality(spec.modality.kind())
                )
                .into());
            }
        }
        let sending: Vec<String> = streams
            .streams()
            .iter()
            .map(|s| format!("{} as {:?}", s.name, pick(s, &codecs).expect("checked")))
            .collect();
        info!(
            "Policy server ready: model {model_id}, streams {:?}; sending {}",
            streams.streams(),
            sending.join(", ")
        );
        let decision_period = Duration::from_millis(u64::from(decision_every_ms));
        // The lead loop starts where the first anchor cannot be late: a
        // decision period less a frame period of the pacing stream.
        let pacing_period = streams
            .streams()
            .get(usize::from(pacing.0))
            .map_or(decision_period, |s| s.period());
        let mut policy = lead::QuantileLead::default();
        if let Some(rate) = options.lead_miss_rate {
            policy.miss_rate = rate;
        }
        // The wire's offset: one pair of readings, the session's for good.
        let offset = Offset::new();
        let leads = Arc::new(LeadLoop::new(
            Box::new(policy.starting_ahead(decision_period, pacing_period)),
            offset,
        ));
        leads.watch_video(pacing);
        let account = Account {
            connection,
            control: Arc::new(tokio::sync::Mutex::new(control_send)),
            actions: ActionReporter::new(),
            bound: Arc::new(Mutex::new(BTreeMap::new())),
            capture_error: Arc::new(Mutex::new(None)),
            offset,
        };
        let (outcomes, watched) = mpsc::unbounded_channel();
        let client = Self {
            account,
            _endpoint: owned,
            _control_recv: control_recv,
            codecs,
            streams,
            model_id,
            action_period: Duration::from_millis(u64::from(action_every_ms)),
            decision_period,
            delay: Duration::from_millis(u64::from(delay_ms)),
            pacing,
            devices,
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            outcomes,
            threads: Mutex::new(Vec::new()),
            leads,
            capture_hooks: Arc::clone(&options.capture_hooks),
            h264_qp: options.h264_qp,
            action_hooks: Arc::clone(&options.action_hooks),
            sink_set: Mutex::new(false),
        };
        // The tasks end with the connection, whichever side closes it.
        client.tasks.spawn({
            let connection = client.account.connection.clone();
            let cancel = client.cancel.clone();
            async move {
                connection.closed().await;
                cancel.cancel();
            }
        });
        // A task that fails, or panics, ends the session with the final
        // account.
        client.tasks.spawn(supervise(
            watched,
            client.account.clone(),
            client.cancel.clone(),
        ));
        // The session's account of itself, every STATS_EVERY; the close
        // sends the last.
        client.tasks.spawn({
            let account = client.account.clone();
            let cancel = client.cancel.clone();
            async move {
                let mut every = tokio::time::interval(STATS_EVERY);
                every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                every.tick().await;
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        _ = every.tick() => {
                            if let Err(e) = account.send_stats().await {
                                warn!("{e}; the stats task ends");
                                return;
                            }
                        }
                    }
                }
            }
        });
        Ok(client)
    }

    /// The stream named `name` in the table, with its id.
    fn stream_named(&self, name: &str) -> Result<(StreamId, &policy_proto::StreamSpec), BindError> {
        self.streams
            .streams()
            .iter()
            .enumerate()
            .find(|(_, s)| s.name == name)
            .map(|(i, s)| (StreamId(i as u8), s))
            .ok_or_else(|| BindError::NoSuchStream(name.to_owned()))
    }

    /// Feed the video stream named `name` from `source`, from now on: the
    /// session samples it at the stream's ticks, encodes in the stream's
    /// codec and sends, in tasks of its own. Once per stream. A source that
    /// ends — fatal, or failed past the budget — closes the session with
    /// [`policy_proto::close::CAPTURE_FAILED`] ([`Self::capture_error`]).
    pub fn set_video_source(
        &self,
        name: &str,
        source: impl video::VideoSource + 'static,
    ) -> Result<(), BindError> {
        let (id, spec) = self.stream_named(name)?;
        let policy_proto::Modality::Video { width, height } = spec.modality else {
            return Err(BindError::WrongKind {
                name: name.to_owned(),
                is: spec.modality.kind(),
                wanted: policy_proto::ModalityKind::Video,
            });
        };
        let mut bound = self.account.bound.lock().unwrap();
        if bound.contains_key(&id) {
            return Err(BindError::AlreadyBound(name.to_owned()));
        }
        let codec = pick(spec, &self.codecs).expect("the connect checked every stream");
        let task = video::VideoTask::new(
            Box::new(source),
            video::VideoFormat { width, height },
            spec.period(),
            codec,
            self.account.sink(id),
            self.leads.lead(),
            self.leads.ticks(),
        )
        .with_hooks(Arc::clone(&self.capture_hooks));
        let task = match self.h264_qp {
            Some(qp) => task.with_h264_qp(qp),
            None => task,
        };
        bound.insert(id, Stats::Video(task.stats()));
        drop(bound);
        let name = name.to_owned();
        let cancel = self.cancel.child_token();
        let runtime = tokio::runtime::Handle::current();
        self.spawn_thread("video", move || {
            task.run(cancel, SEND_FRAME_TIMEOUT, runtime)
                .map_err(|e| format!("video stream {name:?}: the source stopped: {e:#}"))
        });
        Ok(())
    }

    /// Feed the audio stream named `name` from `source`, from now on: the
    /// session stamps and sends each packet as it comes, in a task of its
    /// own. Once per stream. A source that ends leaves the stream unfed:
    /// the server pads it.
    pub fn set_audio_source(
        &self,
        name: &str,
        source: impl audio::AudioSource + 'static,
    ) -> Result<(), BindError> {
        let (id, spec) = self.stream_named(name)?;
        let policy_proto::Modality::Audio { channels } = spec.modality else {
            return Err(BindError::WrongKind {
                name: name.to_owned(),
                is: spec.modality.kind(),
                wanted: policy_proto::ModalityKind::Audio,
            });
        };
        let mut bound = self.account.bound.lock().unwrap();
        if bound.contains_key(&id) {
            return Err(BindError::AlreadyBound(name.to_owned()));
        }
        let format = audio::AudioFormat {
            sample_rate: spec.sample_rate.get(),
            channels,
        };
        let codec = pick(spec, &self.codecs).expect("the connect checked every stream");
        let task = audio::AudioTask::new(Box::new(source), format, codec, self.account.sink(id));
        bound.insert(id, Stats::Audio(task.stats()));
        drop(bound);
        self.leads.feed_audio(id);
        let name = name.to_owned();
        let cancel = self.cancel.child_token();
        let runtime = tokio::runtime::Handle::current();
        self.spawn_thread("audio", move || {
            task.run(cancel, runtime)
                .map_err(|e| format!("audio stream {name:?}: the source ended: {e:#}"))
        });
        Ok(())
    }

    /// The lead loop: what judges each decision's word on the client's
    /// pacing, for the scheduler.
    pub fn leads(&self) -> Arc<LeadLoop> {
        Arc::clone(&self.leads)
    }

    /// Where the scheduler reports what became of the steps.
    pub fn action_reporter(&self) -> ActionReporter {
        self.account.actions.clone()
    }

    /// Why the video source ended, once it has: the session closed itself
    /// with [`policy_proto::close::CAPTURE_FAILED`]. The host must reopen
    /// its capture before binding it to a new session.
    pub fn capture_error(&self) -> Option<String> {
        self.account.capture_error.lock().unwrap().clone()
    }

    /// What each bound stream's pump has done so far, by stream.
    pub fn stream_stats(&self) -> Vec<(StreamId, PumpStats)> {
        self.account.stream_stats()
    }

    /// Send the client's account of the session so far — what its bound
    /// streams have done, and what became of the actions — on the control
    /// stream. Cumulative, so a snapshot lost costs nothing the next does
    /// not make up; the session sends one every [`STATS_EVERY`] itself, and
    /// the close sends the last.
    pub async fn send_stats(&self) -> Result<(), SendError> {
        self.account.send_stats().await
    }

    /// Send the final account, wait for the server to take it, then close
    /// with `reason` ([`Self::close`]).
    pub async fn close_with_stats(&self, reason: &[u8]) {
        self.account.close_with_stats(reason).await;
        self.cancel.cancel();
    }

    /// Realize the model's steps through `sink`, from now on: the session
    /// takes each step off the connection, places it by its anchor's stamp
    /// and the model's delay, and injects its states' edges and sub-moves
    /// at their times, on a thread of its own, reporting what became of
    /// each to the server. Once per session. No step for
    /// [`ACTIONS_LIVENESS_TIMEOUT`] closes the connection as wedged.
    pub fn set_actions_sink(
        &self,
        sink: impl input::ActionsSink + 'static,
    ) -> Result<(), BindError> {
        let mut set = self.sink_set.lock().unwrap();
        if *set {
            return Err(BindError::SinkSet);
        }
        *set = true;
        drop(set);
        // Steps are placed by their anchor's tick: without a video stream
        // there is none, and the server decides nothing either.
        if !self
            .streams
            .streams()
            .iter()
            .any(|s| matches!(s.modality, policy_proto::Modality::Video { .. }))
        {
            warn!("The policy declares no video stream; no step will come");
        }
        let scheduler = input::ActionScheduler::new(
            Box::new(sink),
            self.devices.clone(),
            self.cancel.clone(),
            self.action_reporter(),
            self.action_period,
            Arc::clone(&self.leads),
            self.delay,
        )
        .with_hooks(Arc::clone(&self.action_hooks));
        let mut receiver = self
            .actions_receiver()
            .with_liveness(ACTIONS_LIVENESS_TIMEOUT);
        // The steps are read on the runtime and handed to the scheduler's
        // thread; the channel ends with the reader.
        let (steps, scheduled) = std::sync::mpsc::channel();
        let cancel = self.cancel.clone();
        self.spawn("steps", async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    msg = receiver.next() => match msg {
                        Some(msg) => {
                            if steps.send(msg).is_err() {
                                break;
                            }
                        }
                        None => break,
                    },
                }
            }
            Ok(())
        });
        self.spawn_thread("actions", move || {
            scheduler.run(scheduled);
            Ok(())
        });
        Ok(())
    }

    /// Run the session in lockstep, from now on: `world` feeds the video
    /// stream named `video` frame by frame on a sim clock of `tick_hz` ticks
    /// a second, a whole multiple of the stream's rate, waiting at each
    /// window's anchor for the model's decision,
    /// whose states are realized through `sink` at the start of the ticks
    /// they fall in ([`crate::lockstep`]). Only for a server that serves in
    /// lockstep: a paced one would decide on frames that came late. In place
    /// of a video source on `video` and of [`Self::set_actions_sink`]; once
    /// per session. The world failing ends the session.
    pub fn set_lockstep_world(
        &self,
        video: &str,
        sink: impl input::ActionsSink + 'static,
        world: impl crate::lockstep::LockstepWorld,
        tick_hz: u32,
    ) -> Result<(), BindError> {
        let (id, spec) = self.stream_named(video)?;
        let policy_proto::Modality::Video { width, height } = spec.modality else {
            return Err(BindError::WrongKind {
                name: video.to_owned(),
                is: spec.modality.kind(),
                wanted: policy_proto::ModalityKind::Video,
            });
        };
        // A decision's anchor is a frame of the pacing stream: on another,
        // the loop and the server would wait for each other.
        if id != self.pacing {
            return Err(BindError::Unsupported(format!(
                "lockstep steps the stream the server paces on, and {video:?} is not it"
            )));
        }
        let rate = spec.sample_rate.get();
        let Some(ticks_per_frame) = crate::lockstep::ticks_per_frame(tick_hz, rate) else {
            return Err(BindError::Unsupported(format!(
                "lockstep needs a whole number of ticks a frame: {tick_hz} ticks a second over \
                 stream {video:?}'s {rate} frames a second is not one"
            )));
        };
        let codec = pick(spec, &self.codecs).expect("the connect checked every stream");
        let encoder = video::H264Encoder::for_stream(
            codec,
            video::VideoFormat { width, height },
            f64::from(rate),
            self.h264_qp.unwrap_or(video::DEFAULT_H264_QP),
        )
        .map_err(BindError::Unsupported)?;
        let mut bound = self.account.bound.lock().unwrap();
        if bound.contains_key(&id) {
            return Err(BindError::AlreadyBound(video.to_owned()));
        }
        let mut set = self.sink_set.lock().unwrap();
        if *set {
            return Err(BindError::SinkSet);
        }
        *set = true;
        drop(set);
        let stats = video::VideoStats::new();
        bound.insert(id, Stats::Video(stats.clone()));
        drop(bound);
        let decision = i64::try_from(self.decision_period.as_nanos()).unwrap_or(i64::MAX);
        let frames_per_decision = u64::try_from(i64::from(rate) * decision / 1_000_000_000)
            .unwrap_or(0)
            .max(1);
        let scheduler = input::ActionScheduler::new(
            Box::new(sink),
            self.devices.clone(),
            self.cancel.clone(),
            self.action_reporter(),
            self.action_period,
            Arc::clone(&self.leads),
            self.delay,
        )
        .with_hooks(Arc::clone(&self.action_hooks));
        let lockstep = crate::lockstep::Lockstep {
            world,
            tick_hz,
            scheduler,
            // The server waits on the world, which may take its time: no
            // liveness.
            steps: self.actions_receiver(),
            sink: self.account.sink(id),
            codec,
            encoder,
            ticks_per_frame,
            frames_per_decision,
            stats,
            cancel: self.cancel.clone(),
        };
        self.spawn("lockstep", lockstep.run());
        Ok(())
    }

    /// Run `task` as the session's, watched: a failure, or a panic, ends
    /// the session.
    fn spawn(&self, name: &'static str, task: impl Future<Output = Outcome> + Send + 'static) {
        let handle = self.tasks.spawn(task);
        // The supervisor ends with the session; a task spawned after is
        // the tracker's to wait for all the same.
        let _ = self.outcomes.send((name, handle));
    }

    /// Run `body` as the session's on a thread named `name`, watched as a
    /// task is: its outcome reaches the supervisor through a task that
    /// waits for it, a panic read as one. Joined in [`Self::closed`].
    fn spawn_thread(&self, name: &'static str, body: impl FnOnce() -> Outcome + Send + 'static) {
        let (outcome, watched) = tokio::sync::oneshot::channel();
        let thread = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let _ = outcome.send(body());
            })
            .expect("a thread for the session's loop");
        self.threads.lock().unwrap().push(thread);
        self.spawn(name, async move {
            watched
                .await
                .unwrap_or_else(|_| Err(format!("the {name} thread panicked")))
        });
    }

    /// The connection's steps, as the receiver they are pulled from. One
    /// per connection (a second would race it for streams).
    fn actions_receiver(&self) -> ActionsReceiver {
        ActionsReceiver {
            connection: self.account.connection.clone(),
            reads: futures_util::stream::FuturesUnordered::new(),
            liveness: None,
            last_step_at: tokio::time::Instant::now(),
        }
    }

    /// The model the server declared at connect.
    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    /// The model's sample streams, as the server declared them at connect:
    /// what [`Self::set_video_source`] and [`Self::set_audio_source`] bind
    /// by name.
    pub fn streams(&self) -> &[policy_proto::StreamSpec] {
        self.streams.streams()
    }

    /// The model's output devices, as the server declared them at connect:
    /// what a state's entries, and a sink's [`input::Control`]s, name by
    /// index.
    pub fn devices(&self) -> &[policy_proto::DeviceSpec] {
        &self.devices
    }

    /// The model's action grid, as the server declared it at connect: the
    /// spacing of a step's control states.
    pub fn action_period(&self) -> Duration {
        self.action_period
    }

    /// The model's decision period: the server's windows are this far
    /// apart, each `sample_rate × period` samples of a stream.
    pub fn decision_period(&self) -> Duration {
        self.decision_period
    }

    /// The model's thinking time: a decision's actions start this long
    /// after its anchor frame's capture.
    pub fn delay(&self) -> Duration {
        self.delay
    }

    /// The stream decisions anchor on: whose frames' indices the steps
    /// name as their anchor.
    pub fn pacing_stream(&self) -> StreamId {
        self.pacing
    }

    /// Whether the connection has closed (either side, any reason).
    pub fn is_closed(&self) -> bool {
        self.account.connection.close_reason().is_some()
    }

    /// The transport's view of the path to the server: its smoothed RTT
    /// estimate, loss and congestion counters, current MTU. Measured on the
    /// connection's own packets, so it is the latency of the path the
    /// samples and steps actually take, updated as acks come in.
    pub fn path_stats(&self) -> quinn::PathStats {
        self.account.connection.stats().path
    }

    /// The transport's counters for the connection so far: the path's
    /// ([`Self::path_stats`]), the datagrams each way, and the frames sent
    /// and received by kind. [`crate::describe_transport`] reads two of them.
    pub fn connection_stats(&self) -> quinn::ConnectionStats {
        self.account.connection.stats()
    }

    /// How the connection ended, `None` while it stands.
    pub fn close_reason(&self) -> Option<CloseReason> {
        self.account
            .connection
            .close_reason()
            .as_ref()
            .map(CloseReason::from_error)
    }

    /// Resolves once the session is over, with how the connection closed:
    /// the connection has closed, by either side, and every task of the
    /// session has ended, so nothing still reads a source or injects
    /// through the sink. Can be awaited more than once.
    pub async fn closed(&self) -> CloseReason {
        let reason = CloseReason::from_error(&self.account.connection.closed().await);
        self.tasks.close();
        self.tasks.wait().await;
        // Each loop's outcome is in, so its thread is exiting; the join
        // waits for the source's drop.
        let threads = std::mem::take(&mut *self.threads.lock().unwrap());
        if !threads.is_empty() {
            let _ = tokio::task::spawn_blocking(move || {
                for thread in threads {
                    let _ = thread.join();
                }
            })
            .await;
        }
        reason
    }

    /// Close the connection with an application reason (see
    /// [`policy_proto::close`]), ending the session and its tasks. Also
    /// what ends the scheduler's receiver (its accept errors), so nothing
    /// stale applies after the caller decided the connection is over.
    pub fn close(&self, reason: &[u8]) {
        self.account.close(reason);
        self.cancel.cancel();
    }
}

/// Watch the session's tasks as their handles come in on `watched`; the
/// first to fail — or panic — ends the session with the final account,
/// as [`policy_proto::close::CAPTURE_FAILED`]. Ends with the session.
async fn supervise(
    mut watched: mpsc::UnboundedReceiver<(&'static str, JoinHandle<Outcome>)>,
    account: Account,
    cancel: CancellationToken,
) {
    let mut running = FuturesUnordered::new();
    let mut spawning = true;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            handle = watched.recv(), if spawning => match handle {
                Some((name, handle)) => running.push(async move { (name, handle.await) }),
                None => spawning = false,
            },
            // Guarded: `next` on an empty set resolves to `None` at once.
            Some((name, joined)) = running.next(), if !running.is_empty() => {
                let failure = match joined {
                    Ok(Ok(())) => continue,
                    Ok(Err(failure)) => failure,
                    Err(e) if e.is_panic() => format!("the {name} task panicked"),
                    Err(_) => continue,
                };
                log::error!("{failure}; ending the session");
                *account.capture_error.lock().unwrap() = Some(failure);
                account
                    .close_with_stats(policy_proto::close::CAPTURE_FAILED)
                    .await;
                cancel.cancel();
                return;
            }
        }
    }
}

impl Account {
    /// The sink the task of stream `id` sends through.
    fn sink(&self, id: StreamId) -> Arc<dyn packet::StreamSink> {
        Arc::new(packet::QuicStreamSink {
            connection: self.connection.clone(),
            stream: id,
            offset: self.offset,
        })
    }

    fn stream_stats(&self) -> Vec<(StreamId, PumpStats)> {
        self.bound
            .lock()
            .unwrap()
            .iter()
            .map(|(id, stats)| (*id, stats.snapshot()))
            .collect()
    }

    async fn send_stats(&self) -> Result<(), SendError> {
        let stats = ClientStats {
            streams: self
                .stream_stats()
                .into_iter()
                .map(|(id, stats)| stats.for_stream(id))
                .collect(),
            actions: self.actions.actions_stats(),
        };
        let mut send = self.control.lock().await;
        policy_proto::write_message(&mut *send, &policy_proto::ControlMessage::Stats(stats))
            .await
            .map_err(|e| SendError::Broken(format!("failed to send the stats snapshot: {e}")))
    }

    /// Send the final account, wait for the server to take it, then close
    /// with `reason`. A write only buffers, and a close discards what is
    /// buffered, so the control stream's send half is finished and held
    /// until the server has read it to its end — or [`FINAL_STATS_WAIT`]
    /// has passed.
    async fn close_with_stats(&self, reason: &[u8]) {
        if self.send_stats().await.is_ok() {
            let mut send = self.control.lock().await;
            if send.finish().is_ok() {
                let _ = tokio::time::timeout(FINAL_STATS_WAIT, send.stopped()).await;
            }
        }
        self.close(reason);
    }

    fn close(&self, reason: &[u8]) {
        self.connection.close(0u32.into(), reason);
    }
}

/// The codecs this client can produce, per modality.
const CODECS: &[Codec] = &[Codec::Rgb24, Codec::H264, Codec::Pcm32, Codec::Pcm16];

/// What a client sends, per modality: of the codecs the server offers a
/// stream, the first that is in here is the one, so the server's preference
/// decides among what the client allows. Every codec this client can
/// produce, by default; narrowed to send in a chosen codec whatever the
/// server prefers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedCodecs {
    pub video: Vec<Codec>,
    pub audio: Vec<Codec>,
}

impl Default for AllowedCodecs {
    fn default() -> Self {
        Self {
            video: CODECS
                .iter()
                .copied()
                .filter(|c| c.modality() == policy_proto::ModalityKind::Video)
                .collect(),
            audio: CODECS
                .iter()
                .copied()
                .filter(|c| c.modality() == policy_proto::ModalityKind::Audio)
                .collect(),
        }
    }
}

impl AllowedCodecs {
    /// `video` and `audio` as given, each checked to be codecs this client
    /// can produce, of the right modality, and not empty.
    pub fn new(video: Vec<Codec>, audio: Vec<Codec>) -> Result<Self, String> {
        for (list, kind) in [
            (&video, policy_proto::ModalityKind::Video),
            (&audio, policy_proto::ModalityKind::Audio),
        ] {
            if list.is_empty() {
                return Err(format!("no {kind:?} codec to send in"));
            }
            if let Some(c) = list
                .iter()
                .find(|c| c.modality() != kind || !CODECS.contains(c))
            {
                return Err(format!("{c} is not a {kind:?} codec this client produces"));
            }
        }
        Ok(Self { video, audio })
    }

    fn for_modality(&self, kind: policy_proto::ModalityKind) -> &[Codec] {
        match kind {
            policy_proto::ModalityKind::Video => &self.video,
            policy_proto::ModalityKind::Audio => &self.audio,
        }
    }
}

/// The codec to send `spec`'s stream in: the first the server offers that
/// `codecs` allows, `None` when it offers none of them.
fn pick(spec: &policy_proto::StreamSpec, codecs: &AllowedCodecs) -> Option<Codec> {
    let allowed = codecs.for_modality(spec.modality.kind());
    spec.codecs.iter().copied().find(|c| allowed.contains(c))
}

impl Drop for Session {
    /// The handles share the connection, so this is what ends it — and with
    /// it every pump and receiver still on it.
    fn drop(&mut self) {
        self.close(policy_proto::close::DROPPED);
    }
}

/// The server-opened step streams' reader: one [`ActionsMsg`] per stream,
/// read concurrently — a step lost to a packet holds no other — so
/// [`Self::next`] yields steps in completion order; applying them in step
/// order is the scheduler's (see `policy_proto`'s stream conventions).
/// `None` once the connection closes, or once no step has come for the
/// liveness timeout, in which case the receiver closed it.
pub(crate) struct ActionsReceiver {
    connection: quinn::Connection,
    /// The streams being read; each yields its step, or nothing when the
    /// server abandoned it.
    reads: futures_util::stream::FuturesUnordered<
        futures_util::future::BoxFuture<'static, Option<policy_proto::ActionsMsg>>,
    >,
    liveness: Option<Duration>,
    last_step_at: tokio::time::Instant,
}

impl ActionsReceiver {
    /// Close the connection as wedged when no step arrives for `timeout`
    /// ([`ACTIONS_LIVENESS_TIMEOUT`]).
    fn with_liveness(mut self, timeout: Duration) -> Self {
        self.liveness = Some(timeout);
        self
    }

    pub async fn next(&mut self) -> Option<policy_proto::ActionsMsg> {
        use futures_util::StreamExt;
        loop {
            let silent_by = match self.liveness {
                Some(timeout) => self.last_step_at + timeout,
                None => tokio::time::Instant::now() + Duration::from_secs(365 * 24 * 60 * 60),
            };
            tokio::select! {
                accepted = self.connection.accept_uni() => match accepted {
                    Ok(stream) => self.reads.push(Box::pin(read_step(stream))),
                    Err(quinn::ConnectionError::ApplicationClosed(_))
                    | Err(quinn::ConnectionError::LocallyClosed) => return None,
                    Err(e) => {
                        info!("step-stream accept ended: {e}");
                        return None;
                    }
                },
                // Guarded: `next` on an empty set resolves to `None` at once.
                Some(step) = self.reads.next(), if !self.reads.is_empty() => {
                    if let Some(msg) = step {
                        self.last_step_at = tokio::time::Instant::now();
                        return Some(msg);
                    }
                }
                _ = tokio::time::sleep_until(silent_by) => {
                    warn!(
                        "no step for {:?}; closing the connection as wedged",
                        self.liveness.unwrap_or_default()
                    );
                    self.connection.close(0u32.into(), policy_proto::close::WEDGED);
                    return None;
                }
            }
        }
    }
}

/// One step stream to its end: its step, or `None` when it carried none —
/// reset by the server as undeliverable in time, or undecodable, which is
/// a wire-format problem (e.g. version skew) worth surfacing.
async fn read_step(mut stream: quinn::RecvStream) -> Option<policy_proto::ActionsMsg> {
    match policy_proto::read_framed::<_, policy_proto::ActionsMsg>(
        &mut stream,
        policy_proto::MAX_ACTIONS_MESSAGE_SIZE,
    )
    .await
    {
        Ok(msg) => Some(msg),
        Err(e @ (policy_proto::ProtoError::Decode(_) | policy_proto::ProtoError::TooLarge(_))) => {
            warn!("step stream carried an undecodable message: {e}");
            None
        }
        Err(e) => {
            log::debug!("step stream ended without a step: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use policy_proto::StreamSpec;

    #[test]
    fn the_pick_is_the_servers_first_offer_the_client_allows() {
        let video = |codecs: Vec<Codec>| StreamSpec {
            name: "video".into(),
            modality: policy_proto::Modality::Video {
                width: 16,
                height: 16,
            },
            sample_rate: std::num::NonZeroU32::new(10).unwrap(),
            codecs,
        };
        let offer = video(vec![Codec::Rgb24, Codec::H264]);
        assert_eq!(pick(&offer, &AllowedCodecs::default()), Some(Codec::Rgb24));
        let h264_only = AllowedCodecs::new(vec![Codec::H264], vec![Codec::Pcm16]).unwrap();
        assert_eq!(pick(&offer, &h264_only), Some(Codec::H264));
        let raw_only = AllowedCodecs::new(vec![Codec::Rgb24], vec![Codec::Pcm16]).unwrap();
        // The server's order decides among what the client allows.
        assert_eq!(
            pick(
                &video(vec![Codec::H264, Codec::Rgb24]),
                &AllowedCodecs::default()
            ),
            Some(Codec::H264)
        );
        assert_eq!(pick(&video(vec![Codec::H264]), &raw_only), None);
        assert_eq!(pick(&video(vec![Codec::Rgb24]), &h264_only), None);
        assert!(AllowedCodecs::new(vec![], vec![Codec::Pcm16]).is_err());
        assert!(AllowedCodecs::new(vec![Codec::Pcm16], vec![Codec::Pcm16]).is_err());
    }
}

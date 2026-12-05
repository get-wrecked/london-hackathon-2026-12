//! One session: what it is dialed with, and the loops it runs for the
//! sources and the sink it is given over the transport's two halves
//! ([`crate::transport`]).

use std::collections::BTreeSet;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use log::warn;
use policy_proto::{Codec, ProtoError, StreamId};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::clock::SessionClock;
use crate::lead::{self, LeadLoop};
use crate::transport::{Connection, Receiver, RecvError, Sender, SessionSpec, Step};
use crate::{ACTIONS_LIVENESS_TIMEOUT, audio, input, video};

/// One policy connection to open: where to dial, what to present — the
/// controller-minted admission token naming this client's identity,
/// placement, and session, and the server's certificate to pin. The
/// grant is single-use and short-lived: it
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

/// Why [`SessionBuilder::connect`] or [`SessionBuilder::start`] did not
/// give a session: what a host does next depends on which.
#[derive(Debug)]
pub enum ConnectError {
    /// An option is out of range ([`SessionBuilder::lead_miss_rate`]
    /// outside (0, 1)).
    Options(String),
    /// The grant cannot be used: its certificate or address does not parse.
    Grant(String),
    /// The endpoint cannot dial: no socket, or a dial the transport refuses.
    Endpoint(String),
    /// The dial to `addr` failed so: the server is not there, or not
    /// reachable from here. Dialling again is the host's call.
    Unreachable {
        addr: String,
        error: quinn::ConnectionError,
    },
    /// The server closed the connection during the handshake, with its
    /// reason as [`policy_proto::close`] names it, for the host to read:
    /// `AUTH_FAILED` (the token refused), `TOKEN_USED` (spent already),
    /// `NO_SUCH_SLOT`, `SHUTTING_DOWN` (the server draining; this one does
    /// not spend the token), or empty, the server having dropped the
    /// connection without a word when its own handshake failed.
    Refused { code: u64, reason: String },
    /// The handshake failed on the wire.
    Handshake(ProtoError),
    /// The server's first message was not `Ready`, or a `Ready` whose
    /// action period is not a multiple of
    /// [`crate::input::MOUSE_LERP_INTERVAL`].
    Unexpected(String),
    /// No `Ready` within the wait.
    Timeout,
    /// The server's table of streams or of devices is ill-formed.
    Offer(ProtoError),
    /// What the host bound does not fit what the server declared, or
    /// itself.
    Bind(BindError),
    /// A loop of the session's could not be started: no thread to be
    /// had. The connection is closed (`internal_error`).
    Spawn(std::io::Error),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Options(why) => write!(f, "{why}"),
            Self::Spawn(e) => write!(f, "the session's loops cannot start: {e}"),
            Self::Grant(why) => write!(f, "the grant cannot be used: {why}"),
            Self::Endpoint(why) => write!(f, "the endpoint cannot dial: {why}"),
            Self::Unreachable { addr, error } => {
                write!(f, "failed to connect to policy server at {addr}: {error}")
            }
            Self::Refused { code, reason } => {
                write!(f, "the server refused the connection ({code}): {reason}")
            }
            Self::Handshake(e) => write!(f, "the handshake failed: {e}"),
            Self::Unexpected(what) => write!(f, "expected Ready from the server, got {what}"),
            Self::Timeout => write!(f, "timed out waiting for Ready from the server"),
            Self::Offer(e) => write!(f, "the server's table is ill-formed: {e}"),
            Self::Bind(e) => write!(f, "{e}"),
        }
    }
}

impl Error for ConnectError {}

/// What the connection closing during the handshake says: the server's
/// reason when it closed, else the wire failure as it came.
pub(crate) fn handshake_failed(connection: &quinn::Connection, e: ProtoError) -> ConnectError {
    match connection.close_reason() {
        Some(quinn::ConnectionError::ApplicationClosed(close)) => ConnectError::Refused {
            code: close.error_code.into_inner(),
            reason: String::from_utf8_lossy(&close.reason).into_owned(),
        },
        _ => ConnectError::Handshake(e),
    }
}

/// A client config pinned to `server_cert_pem` — the server's exact
/// (self-signed) certificate, delivered per dial on the [`Target`].
/// There is deliberately no CA mode: the trust set is exactly this
/// certificate, so a certificate any authority ever issued to anyone else is
/// rejected.
pub(crate) fn pinned_client_config(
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

/// How a connection ended, once it has.
/// A session is its connection, so this is also who ended the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseReason {
    /// This side closed it: the host ([`Session::close`], or the
    /// drop), or the session ending itself.
    Local,
    /// The server closed it, with its reason ([`policy_proto::close`]).
    Peer { code: u64, reason: String },
    /// Neither side closed it: the transport died (idle timeout, reset,
    /// protocol error), or a send failed on it while it stood.
    Lost(String),
}

impl CloseReason {
    pub(crate) fn from_error(err: &quinn::ConnectionError) -> Self {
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

impl Error for CloseReason {}

impl std::fmt::Display for CloseReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CloseReason::Local => write!(f, "closed locally"),
            CloseReason::Peer { reason, .. } => write!(f, "closed by the server: {reason}"),
            CloseReason::Lost(detail) => write!(f, "connection lost: {detail}"),
        }
    }
}

/// One authenticated connection to a policy server — one session — with
/// its loops running: each bound source sampled, encoded and sent, the
/// model's steps realized through the devices' sinks, for as long as the
/// connection stands. Made by a [`SessionBuilder`] ([`Session::builder`]).
/// [`Self::join`] says how it ended, [`Self::ended`] that it has.
/// Dropping it (or [`Self::close`]) closes the connection and ends the
/// session, its loops with it.
pub struct Session {
    /// What the server declared at connect.
    spec: SessionSpec,
    /// The sending half: the connection's account, and its close.
    sender: Sender,
    /// Made as the loops start: what they put a source's stamp on as they
    /// take it, read time on, and place the steps on.
    clock: SessionClock,
    /// What ends the loops.
    cancel: CancellationToken,
    /// Fired once the session is over: its loops ended, its connection
    /// closed.
    over: CancellationToken,
    /// How the session ended, for the one who joins.
    outcome: Option<oneshot::Receiver<Result<(), SessionError>>>,
}

/// How one of a session's loops ended.
enum Ended {
    Video(String, Result<(), video::VideoError>),
    Audio(String, Result<(), audio::AudioError>),
    Scheduler(Result<(), input::SchedulerError>),
    Dispatcher(Result<(), DispatchError>),
    /// The loop of that name panicked.
    Panicked(&'static str),
}

/// Steps held for a scheduler that is behind, one per decision: a few
/// seconds. Past it the newest is dropped; a backlog this deep is a sink
/// that stopped taking actions, not one catching up.
const STEPS_BACKLOG: usize = 64;

/// Why a dispatcher stopped of itself.
#[derive(Debug)]
pub enum DispatchError {
    /// The receiver gave no step: the connection is over, or the server
    /// sent what is not one.
    Recv(RecvError),
    /// No step came for this long, on a connection still up.
    Timeout(Duration),
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Recv(e) => write!(f, "{e}"),
            Self::Timeout(limit) => write!(f, "no step for {limit:?}"),
        }
    }
}

impl Error for DispatchError {}

/// A session's dispatcher, a task: what the server sends, read as it
/// comes off the connection and handed to what takes it — a step's word
/// on the pacing to the lead loop at once, whatever the scheduler's
/// thread is busy with, then the step to that thread. No step for `limit`
/// is a server that stopped deciding, which QUIC's keep-alives would hide.
pub struct Dispatcher {
    receiver: Receiver,
    steps: std::sync::mpsc::SyncSender<Step>,
    leads: Arc<LeadLoop>,
    hooks: Arc<dyn input::ActionHooks>,
    /// The model's delay: a step starts this long after its anchor.
    delay: Duration,
    limit: Duration,
    clock: SessionClock,
}

impl Dispatcher {
    /// A dispatcher of `receiver`'s steps to the scheduler behind `steps`
    /// and to `leads`, reporting each decision to `hooks`. A step starts
    /// `delay` after its anchor, on `clock`; none for `limit` ends it.
    pub fn new(
        receiver: Receiver,
        steps: std::sync::mpsc::SyncSender<Step>,
        leads: Arc<LeadLoop>,
        hooks: Arc<dyn input::ActionHooks>,
        delay: Duration,
        limit: Duration,
        clock: SessionClock,
    ) -> Self {
        Self {
            receiver,
            steps,
            leads,
            hooks,
            delay,
            limit,
            clock,
        }
    }

    /// Dispatch until `cancel` fires or the scheduler is gone (`Ok`).
    /// `Err` says why it stopped of itself; it neither closes the
    /// connection nor cancels `cancel`.
    pub async fn run(mut self, cancel: CancellationToken) -> Result<(), DispatchError> {
        use std::sync::mpsc::TrySendError;
        let delay = policy_proto::ns_from_duration(self.delay);
        let mut dropped = 0u64;
        loop {
            let step = tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                read = tokio::time::timeout(self.limit, self.receiver.recv()) => match read {
                    Err(_) => return Err(DispatchError::Timeout(self.limit)),
                    Ok(Err(e)) => return Err(DispatchError::Recv(e)),
                    Ok(Ok(step)) => step,
                },
            };
            // Whether a step comes too late to count is each consumer's
            // to say: the lead loop here, the scheduler on its thread.
            let action_lead = step.anchor_at + delay - self.clock.now();
            if let Ok(observation) = self.leads.observe(&step, action_lead, delay) {
                self.hooks.on_decision(observation.as_ref());
            }
            match self.steps.try_send(step) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    dropped += 1;
                    if dropped.is_power_of_two() {
                        warn!("{dropped} steps dropped: the device sinks are behind");
                    }
                }
                Err(TrySendError::Disconnected(_)) => return Ok(()),
            }
        }
    }
}

/// Why what a host bound cannot make a session.
#[derive(Debug)]
pub enum BindError {
    /// The table declares no stream of that name.
    NoSuchStream(String),
    /// The stream or the device of that name is bound twice.
    BoundTwice(String),
    /// The source given for the stream of that name is in another format
    /// than the stream's.
    WrongFormat(String),
    /// The table declares no device of that name.
    NoSuchDevice(String),
    /// The device of that name is given no sink.
    Unbound(String),
    /// The stream of that name, which the server's decisions pace on, is
    /// given no source.
    Unfed(String),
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
            Self::BoundTwice(name) => write!(f, "{name:?} is bound twice"),
            Self::WrongFormat(name) => {
                write!(f, "the source for stream {name:?} is not in its format")
            }
            Self::NoSuchDevice(name) => write!(f, "the table declares no device {name:?}"),
            Self::Unbound(name) => write!(f, "device {name:?} is given no sink"),
            Self::Unfed(name) => write!(
                f,
                "stream {name:?}, which the decisions pace on, is given no source"
            ),
            Self::WrongKind { name, is, wanted } => {
                write!(f, "stream {name:?} carries {is:?}, not {wanted:?}")
            }
            Self::Unsupported(why) => write!(f, "{why}"),
        }
    }
}

impl Error for BindError {}

impl From<BindError> for ConnectError {
    fn from(e: BindError) -> Self {
        Self::Bind(e)
    }
}

/// One of the host's sources or sinks failed.
#[derive(Debug)]
pub enum IoError {
    /// The video stream of that name: its source, or its encoder.
    Video {
        stream: String,
        error: video::VideoError,
    },
    /// The audio stream of that name: its source.
    Audio {
        stream: String,
        error: audio::AudioError,
    },
    /// The device of that name: its sink.
    Device {
        device: String,
        error: input::ApplyError,
    },
}

impl std::fmt::Display for IoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Video { stream, error } => write!(f, "video stream {stream:?}: {error:#}"),
            Self::Audio { stream, error } => write!(f, "audio stream {stream:?}: {error:#}"),
            Self::Device { device, error } => write!(f, "device {device:?}: {error}"),
        }
    }
}

impl Error for IoError {}

/// Why a session ended, when it was not the host closing it
/// ([`Session::join`]). Where the session is the one that closes the
/// connection, each names the reason it closes with
/// ([`policy_proto::close`]).
#[derive(Debug)]
pub enum SessionError {
    /// One of the host's sources or sinks failed (`io_error`).
    Io(IoError),
    /// The connection, or the server on it.
    Link(LinkError),
    /// The loop of that name, one of the session's own, panicked
    /// (`internal_error`).
    Panicked(&'static str),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Link(e) => write!(f, "{e}"),
            Self::Panicked(name) => write!(f, "the {name} loop panicked"),
        }
    }
}

impl Error for SessionError {}

/// What ended a session from the other side of it.
#[derive(Debug)]
pub enum LinkError {
    /// The server closed the connection, or it was lost.
    Closed(CloseReason),
    /// No step came for this long, on a connection still up (`timeout`).
    Timeout(Duration),
    /// The server sent what is not a step (`protocol_error`).
    Protocol(ProtoError),
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed(reason) => write!(f, "{reason}"),
            Self::Timeout(limit) => write!(f, "no step for {limit:?}"),
            Self::Protocol(e) => write!(f, "what the server sent is not a step: {e}"),
        }
    }
}

impl Error for LinkError {}

/// What feeds one of the server's streams, for
/// [`SessionBuilder::stream`]: a [`Video`] or an [`Audio`].
#[non_exhaustive]
pub enum StreamInput {
    Video(Video),
    Audio(Audio),
}

impl From<Video> for StreamInput {
    fn from(video: Video) -> Self {
        Self::Video(video)
    }
}

impl From<Audio> for StreamInput {
    fn from(audio: Audio) -> Self {
        Self::Audio(audio)
    }
}

/// A video stream's input: its source, sampled at each tick of the
/// stream's grid at the lead the session's loop sets, and what the loop
/// reports to.
pub struct Video {
    source: Box<dyn video::VideoSource>,
    encoder: Option<Box<dyn video::VideoEncoder>>,
    hooks: Arc<dyn video::VideoHooks>,
}

impl Video {
    /// Frames from `source`, sent in the first codec the server takes the
    /// stream in that this client encodes: H.264, or the frames as they
    /// are.
    pub fn new(source: impl video::VideoSource + 'static) -> Self {
        Self {
            source: Box::new(source),
            encoder: None,
            hooks: Arc::new(()),
        }
    }

    /// The frames made into payloads by `encoder`, in a codec the server
    /// takes the stream in.
    pub fn encoder(mut self, encoder: impl video::VideoEncoder + 'static) -> Self {
        self.encoder = Some(Box::new(encoder));
        self
    }

    /// Where the stream's loop reports its measures.
    pub fn hooks(mut self, hooks: Arc<dyn video::VideoHooks>) -> Self {
        self.hooks = hooks;
        self
    }
}

/// An audio stream's input: its source, each packet stamped and sent as
/// it comes, and what the loop reports to.
pub struct Audio {
    source: Box<dyn audio::AudioSource>,
    encoder: Option<Box<dyn audio::AudioEncoder>>,
    hooks: Arc<dyn audio::AudioHooks>,
}

impl Audio {
    /// Samples from `source`, sent in the first PCM codec the server takes
    /// the stream in.
    pub fn new(source: impl audio::AudioSource + 'static) -> Self {
        Self {
            source: Box::new(source),
            encoder: None,
            hooks: Arc::new(()),
        }
    }

    /// The samples made into payloads by `encoder`, in a codec the server
    /// takes the stream in.
    pub fn encoder(mut self, encoder: impl audio::AudioEncoder + 'static) -> Self {
        self.encoder = Some(Box::new(encoder));
        self
    }

    /// Where the stream's loop reports its measures.
    pub fn hooks(mut self, hooks: Arc<dyn audio::AudioHooks>) -> Self {
        self.hooks = hooks;
        self
    }
}

/// What realizes one of the model's devices, for
/// [`SessionBuilder::device`]: its sink, and what its realization reports
/// to. A sink alone converts into one.
pub struct DeviceOutput {
    sink: Box<dyn input::DeviceSink>,
    hooks: Arc<dyn input::DeviceHooks>,
}

impl DeviceOutput {
    pub fn new(sink: impl input::DeviceSink + 'static) -> Self {
        Self {
            sink: Box::new(sink),
            hooks: Arc::new(()),
        }
    }

    /// Where the device's realization reports.
    pub fn hooks(mut self, hooks: Arc<dyn input::DeviceHooks>) -> Self {
        self.hooks = hooks;
        self
    }
}

impl<T: input::DeviceSink + 'static> From<T> for DeviceOutput {
    fn from(sink: T) -> Self {
        Self::new(sink)
    }
}

/// What a session is made of, before it exists: an input for each stream
/// the host feeds and an output for each device, by the names the model
/// gives them. Nothing runs and nothing is checked until
/// [`Self::connect`] or [`Self::start`], which check all of it at once.
pub struct SessionBuilder {
    streams: Vec<(String, StreamInput)>,
    devices: Vec<(String, DeviceOutput)>,
    action_hooks: Arc<dyn input::ActionHooks>,
    lead_miss_rate: Option<f64>,
}

impl SessionBuilder {
    fn new() -> Self {
        Self {
            streams: Vec::new(),
            devices: Vec::new(),
            action_hooks: Arc::new(()),
            lead_miss_rate: None,
        }
    }

    /// Feed the stream named `name` from `input`: a [`Video`] or an
    /// [`Audio`], of the stream's kind.
    pub fn stream(mut self, name: impl Into<String>, input: impl Into<StreamInput>) -> Self {
        self.streams.push((name.into(), input.into()));
        self
    }

    /// Realize the device named `name` through `output`: a
    /// [`DeviceOutput`], or a sink alone. Every device the model has is
    /// given one.
    pub fn device(mut self, name: impl Into<String>, output: impl Into<DeviceOutput>) -> Self {
        self.devices.push((name.into(), output.into()));
        self
    }

    /// Where the scheduler reports its measures.
    pub fn action_hooks(mut self, hooks: Arc<dyn input::ActionHooks>) -> Self {
        self.action_hooks = hooks;
        self
    }

    /// The share of decisions the lead loop lets miss, above 0 and below
    /// 1: [`lead::QuantileLead::miss_rate`]; its default otherwise.
    pub fn lead_miss_rate(mut self, rate: f64) -> Self {
        self.lead_miss_rate = Some(rate);
        self
    }

    /// What can be checked with no server: a grant is spent by its dial,
    /// so a mistake seen here costs none.
    fn check(&self) -> Result<(), ConnectError> {
        // A share: NaN and anything outside (0, 1) would turn the lead's
        // steps around.
        if let Some(rate) = self.lead_miss_rate.filter(|r| !(*r > 0.0 && *r < 1.0)) {
            return Err(ConnectError::Options(format!(
                "lead_miss_rate must be above 0 and below 1, not {rate}"
            )));
        }
        let streams = self.streams.iter().map(|s| &s.0);
        let devices = self.devices.iter().map(|d| &d.0);
        for names in [streams.collect::<Vec<_>>(), devices.collect()] {
            for (i, name) in names.iter().enumerate() {
                if names[..i].contains(name) {
                    return Err(BindError::BoundTwice((*name).clone()).into());
                }
            }
        }
        Ok(())
    }

    /// Dial `target`, complete the handshake ([`crate::connect`]) and
    /// start the session: the loops run from here on. What does not need
    /// the server is checked before the dial; the rest against what the
    /// server declares, a mismatch closing the connection. Nothing is
    /// sampled or sent before the handshake.
    pub async fn connect(self, target: &Target) -> Result<Session, ConnectError> {
        self.check()?;
        let connection = crate::transport::connect(target).await?;
        self.start_checked(connection)
    }

    /// Start the session on a connection already made
    /// ([`crate::connect`]), for a host that reads what the server
    /// declared before it makes its sources. In a tokio runtime's
    /// context. A session that is refused closes the connection
    /// (`bind_failed`). This entry may go: it is here for hosts that have
    /// no description of the model before they dial.
    pub fn start(self, connection: Connection) -> Result<Session, ConnectError> {
        if let Err(e) = self.check() {
            connection.sender.close(policy_proto::close::BIND_FAILED);
            return Err(e);
        }
        self.start_checked(connection)
    }

    /// [`Self::start`], what needs no server having been checked.
    fn start_checked(self, connection: Connection) -> Result<Session, ConnectError> {
        // A host may hold the connection's sender too: a session that
        // does not start closes the connection rather than leave it to
        // a drop.
        let bound = match self.bind(&connection.spec) {
            Ok(bound) => bound,
            Err(e) => {
                connection.sender.close(policy_proto::close::BIND_FAILED);
                return Err(e.into());
            }
        };
        let closing = connection.sender.clone();
        bound.launch(connection).map_err(|e| {
            closing.close(policy_proto::close::INTERNAL_ERROR);
            ConnectError::Spawn(e)
        })
    }

    /// Every binding against the server's tables: nothing runs yet.
    fn bind(self, spec: &SessionSpec) -> Result<Bound, BindError> {
        // Decisions pace on the table's first stream, by its frames.
        if let Some(first) = spec.streams.streams().first()
            && first.modality.kind() != policy_proto::ModalityKind::Video
        {
            return Err(BindError::Unsupported(format!(
                "the server's first stream, {:?}, is not video: decisions pace on its frames",
                first.name
            )));
        }
        let stream = |name: &str, wanted: policy_proto::ModalityKind| {
            let (id, stream) = spec
                .streams
                .named(name)
                .ok_or_else(|| BindError::NoSuchStream(name.to_owned()))?;
            if stream.modality.kind() != wanted {
                return Err(BindError::WrongKind {
                    name: name.to_owned(),
                    is: stream.modality.kind(),
                    wanted,
                });
            }
            Ok((id, stream))
        };
        let mut fed = BTreeSet::new();
        let mut videos = Vec::new();
        let mut audios = Vec::new();
        for (name, input) in self.streams {
            match input {
                StreamInput::Video(input) => {
                    let (id, stream) = stream(&name, policy_proto::ModalityKind::Video)?;
                    let policy_proto::Modality::Video { width, height } = stream.modality else {
                        unreachable!("checked to be video");
                    };
                    if input.source.format() != (video::VideoFormat { width, height }) {
                        return Err(BindError::WrongFormat(name));
                    }
                    let encoder = match input.encoder {
                        Some(encoder) => offered(stream, encoder, |e| e.codec())?,
                        None => default_encoder(stream)?,
                    };
                    fed.insert(id);
                    videos.push(BoundVideo {
                        id,
                        name,
                        source: input.source,
                        encoder,
                        period: stream.period(),
                        hooks: input.hooks,
                    });
                }
                StreamInput::Audio(input) => {
                    let (id, stream) = stream(&name, policy_proto::ModalityKind::Audio)?;
                    let policy_proto::Modality::Audio { channels } = stream.modality else {
                        unreachable!("checked to be audio");
                    };
                    let format = audio::AudioFormat {
                        sample_rate: stream.sample_rate.get(),
                        channels,
                    };
                    if input.source.format() != format {
                        return Err(BindError::WrongFormat(name));
                    }
                    let encoder = match input.encoder {
                        Some(encoder) => offered(stream, encoder, |e| e.codec())?,
                        None => default_audio_encoder(stream)?,
                    };
                    fed.insert(id);
                    audios.push(BoundAudio {
                        id,
                        name,
                        source: input.source,
                        encoder,
                        hooks: input.hooks,
                    });
                }
            }
        }
        // Decisions anchor on the table's first stream.
        if !fed.contains(&StreamId(0)) {
            let name = spec
                .streams
                .streams()
                .first()
                .map_or_else(String::new, |s| s.name.clone());
            return Err(BindError::Unfed(name));
        }
        let devices = input::bind(&spec.devices, self.devices)?
            .into_iter()
            .map(|(spec, output)| input::Bound {
                spec,
                sink: output.sink,
                hooks: output.hooks,
            })
            .collect();
        Ok(Bound {
            videos,
            audios,
            devices,
            action_hooks: self.action_hooks,
            lead_miss_rate: self.lead_miss_rate,
        })
    }
}

/// `encoder`, when the server takes `stream` in its codec.
fn offered<E: ?Sized>(
    stream: &policy_proto::StreamSpec,
    encoder: Box<E>,
    codec: impl Fn(&E) -> Codec,
) -> Result<Box<E>, BindError> {
    let codec = codec(&*encoder);
    if stream.codecs.contains(&codec) {
        return Ok(encoder);
    }
    Err(BindError::Unsupported(format!(
        "stream {:?} does not take {codec}; it offers {:?}",
        stream.name, stream.codecs
    )))
}

/// A video stream checked against the server's table: its stream, its
/// input and its period.
struct BoundVideo {
    id: StreamId,
    name: String,
    source: Box<dyn video::VideoSource>,
    encoder: Box<dyn video::VideoEncoder>,
    period: Duration,
    hooks: Arc<dyn video::VideoHooks>,
}

/// An audio stream checked against the server's table.
struct BoundAudio {
    id: StreamId,
    name: String,
    source: Box<dyn audio::AudioSource>,
    encoder: Box<dyn audio::AudioEncoder>,
    hooks: Arc<dyn audio::AudioHooks>,
}

/// What a session runs on, each binding checked against the server's
/// tables and given its stream.
struct Bound {
    videos: Vec<BoundVideo>,
    audios: Vec<BoundAudio>,
    devices: Vec<input::Bound>,
    action_hooks: Arc<dyn input::ActionHooks>,
    lead_miss_rate: Option<f64>,
}

impl Bound {
    /// Start the loops and their supervisor on `connection`: the session.
    /// `Err` when a loop's thread could not be had: the loops already
    /// started are told to stop.
    fn launch(self, connection: Connection) -> std::io::Result<Session> {
        let Connection {
            spec,
            sender,
            receiver,
        } = connection;
        let runtime = tokio::runtime::Handle::current();
        let clock = SessionClock::new();
        let mut policy = lead::QuantileLead::default();
        if let Some(rate) = self.lead_miss_rate {
            policy.miss_rate = rate;
        }
        // The lead starts where the anchor frame arrives on the tick: a
        // decision period less a frame period of the pacing stream.
        let leads = Arc::new(LeadLoop::new(Box::new(
            policy.starting_ahead(spec.decision_period, spec.pacing_period()),
        )));
        leads.watch_video(StreamId(0));

        let cancel = CancellationToken::new();
        // Until the session exists to do it: a start that fails stops
        // the loops it had started.
        let unwinding = cancel.clone().drop_guard();
        let (endings, ended) = mpsc::unbounded_channel();
        let mut threads = Vec::new();
        for BoundVideo {
            id,
            name,
            source,
            encoder,
            period,
            hooks,
        } in self.videos
        {
            let task = video::VideoTask::new(
                source,
                period,
                encoder,
                sender.sink(id, policy_proto::ModalityKind::Video),
                leads.lead(),
                leads.ticks(),
                clock,
            )
            .with_hooks(hooks);
            let cancel = cancel.clone();
            threads.push(spawn_loop("video", &endings, move || {
                Ended::Video(name, task.run(cancel))
            })?);
        }
        for BoundAudio {
            id,
            name,
            source,
            encoder,
            hooks,
        } in self.audios
        {
            let task = audio::AudioTask::new(
                source,
                encoder,
                sender.sink(id, policy_proto::ModalityKind::Audio),
                clock,
            )
            .with_hooks(hooks);
            leads.feed_audio(id);
            let cancel = cancel.clone();
            threads.push(spawn_loop("audio", &endings, move || {
                Ended::Audio(name, task.run(cancel))
            })?);
        }
        let scheduler = input::ActionScheduler::new(
            self.devices,
            cancel.clone(),
            spec.action_period,
            spec.delay,
            clock,
        )
        .with_hooks(Arc::clone(&self.action_hooks));
        let (steps, queued) = std::sync::mpsc::sync_channel(STEPS_BACKLOG);
        threads.push(spawn_loop("actions", &endings, move || {
            Ended::Scheduler(scheduler.run(queued))
        })?);
        let dispatcher = Dispatcher::new(
            receiver,
            steps,
            Arc::clone(&leads),
            Arc::clone(&self.action_hooks),
            spec.delay,
            ACTIONS_LIVENESS_TIMEOUT,
            clock,
        );
        let dispatching = runtime.spawn({
            let (cancel, endings) = (cancel.clone(), endings.clone());
            async move {
                let run = std::panic::AssertUnwindSafe(dispatcher.run(cancel));
                let ended = match run.catch_unwind().await {
                    Ok(ended) => Ended::Dispatcher(ended),
                    Err(_) => Ended::Panicked("dispatcher"),
                };
                let _ = endings.send(ended);
            }
        });
        // The loops hold the other ends: the channel closes once every
        // one of them has ended.
        drop(endings);
        let (result, outcome) = oneshot::channel();
        let over = CancellationToken::new();
        runtime.spawn({
            let (sender, cancel) = (sender.clone(), cancel.clone());
            // Dropped last, a panic included: `ended` always resolves.
            let over = over.clone().drop_guard();
            // Dropped with the task, a runtime shut down under the session
            // included: the loops stop and the connection closes.
            let teardown = Teardown(cancel.clone(), sender.clone());
            async move {
                let _teardown = teardown;
                let watch = supervise(ended, sender.clone(), cancel.clone());
                let how = supervised(watch, sender, cancel, threads, vec![dispatching]).await;
                // The outcome first: whoever joins on `ended` finds it.
                let _ = result.send(how);
                drop(over);
            }
        });
        unwinding.disarm();
        Ok(Session {
            spec,
            sender,
            clock,
            cancel,
            over,
            outcome: Some(outcome),
        })
    }
}

/// The encoder for an audio stream the host chose none for: of the
/// codecs the server takes the stream in, in its order of preference, the
/// first this client encodes.
fn default_audio_encoder(
    stream: &policy_proto::StreamSpec,
) -> Result<Box<dyn audio::AudioEncoder>, BindError> {
    for codec in &stream.codecs {
        match codec {
            Codec::Pcm32 => return Ok(Box::new(audio::Pcm32)),
            Codec::Pcm16 => return Ok(Box::new(audio::Pcm16::default())),
            _ => {}
        }
    }
    Err(BindError::Unsupported(format!(
        "stream {:?} offers no codec this client sends audio in: {:?}",
        stream.name, stream.codecs
    )))
}

/// The encoder for a stream the host chose none for: of the codecs the
/// server takes the stream in, in its order of preference, the first
/// this client encodes.
fn default_encoder(
    stream: &policy_proto::StreamSpec,
) -> Result<Box<dyn video::VideoEncoder>, BindError> {
    for codec in &stream.codecs {
        match codec {
            Codec::H264 => {
                let encoder = video::H264Encoder::new().map_err(|e| {
                    BindError::Unsupported(format!(
                        "stream {:?}: no H.264 encoder: {e}",
                        stream.name
                    ))
                })?;
                return Ok(Box::new(encoder));
            }
            Codec::Rgb24 => return Ok(Box::new(video::Rgb24)),
            _ => {}
        }
    }
    Err(BindError::Unsupported(format!(
        "stream {:?} offers no codec this client sends video in: {:?}",
        stream.name, stream.codecs
    )))
}

/// Stops a session's loops and closes its connection when dropped: what
/// the supervisor's task leaves behind however it ends. Both are no-ops
/// on a session that ended of itself.
struct Teardown(CancellationToken, Sender);

impl Drop for Teardown {
    fn drop(&mut self) {
        self.0.cancel();
        self.1.close(&[]);
    }
}

/// Run `body`, one of a session's loops, on a thread named `name`: how it
/// ended goes to the supervisor, a panic as one.
fn spawn_loop(
    name: &'static str,
    endings: &mpsc::UnboundedSender<Ended>,
    body: impl FnOnce() -> Ended + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let endings = endings.clone();
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body))
                .unwrap_or(Ended::Panicked(name));
            let _ = endings.send(ended);
        })
}

/// What a loop's ending makes of the session, when it ends it: the error,
/// and the reason the connection is closed with. A loop that stopped on
/// a cancel, or on the connection's own end (a send that found it over),
/// ends nothing: the close says how.
fn failure(ended: Ended) -> Option<(SessionError, &'static [u8])> {
    use policy_proto::close::{INTERNAL_ERROR, IO_ERROR, PROTOCOL_ERROR, TIMEOUT};
    let io = |e: IoError| Some((SessionError::Io(e), IO_ERROR));
    match ended {
        Ended::Video(_, Ok(()) | Err(video::VideoError::Broken(_)))
        | Ended::Audio(_, Ok(()) | Err(audio::AudioError::Broken(_))) => None,
        Ended::Video(stream, Err(error)) => io(IoError::Video { stream, error }),
        Ended::Audio(stream, Err(error)) => io(IoError::Audio { stream, error }),
        Ended::Scheduler(Ok(())) => None,
        Ended::Scheduler(Err(input::SchedulerError { device, error })) => {
            io(IoError::Device { device, error })
        }
        Ended::Dispatcher(Ok(()))
        | Ended::Dispatcher(Err(DispatchError::Recv(RecvError::Closed(_)))) => None,
        Ended::Dispatcher(Err(DispatchError::Recv(RecvError::Protocol(e)))) => {
            Some((SessionError::Link(LinkError::Protocol(e)), PROTOCOL_ERROR))
        }
        Ended::Dispatcher(Err(DispatchError::Timeout(limit))) => {
            Some((SessionError::Link(LinkError::Timeout(limit)), TIMEOUT))
        }
        Ended::Panicked(name) => Some((SessionError::Panicked(name), INTERNAL_ERROR)),
    }
}

/// Run `watch`, a session's supervisor, and leave nothing of the session
/// behind it: the loops' threads and tasks are joined before this
/// answers, and a supervisor that panics has the loops cancelled and the
/// connection closed (`internal_error`) first.
async fn supervised(
    watch: impl Future<Output = Result<(), SessionError>>,
    sender: Sender,
    cancel: CancellationToken,
    threads: Vec<std::thread::JoinHandle<()>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), SessionError> {
    let how = match std::panic::AssertUnwindSafe(watch).catch_unwind().await {
        Ok(how) => how,
        Err(_) => {
            cancel.cancel();
            sender.close(policy_proto::close::INTERNAL_ERROR);
            Err(SessionError::Panicked("supervisor"))
        }
    };
    // Each loop has reported or been cancelled, so its thread is exiting;
    // the join waits for its source's or its sink's drop.
    let _ = tokio::task::spawn_blocking(move || {
        for thread in threads {
            let _ = thread.join();
        }
    })
    .await;
    for task in tasks {
        let _ = task.await;
    }
    how
}

/// Watch a session's loops and its connection until all are over, and say
/// how the session ended: the first failure, which closes the connection
/// with its reason and ends the other loops; the server's close, or the
/// connection lost; or nothing, when the host closed it.
async fn supervise(
    mut endings: mpsc::UnboundedReceiver<Ended>,
    sender: Sender,
    cancel: CancellationToken,
) -> Result<(), SessionError> {
    let mut error: Option<SessionError> = None;
    let closed = sender.closed();
    tokio::pin!(closed);
    let mut over = false;
    let mut running = true;
    while running || !over {
        tokio::select! {
            reason = &mut closed, if !over => {
                over = true;
                if error.is_none() && reason != CloseReason::Local {
                    error = Some(SessionError::Link(LinkError::Closed(reason)));
                }
                cancel.cancel();
            }
            ended = endings.recv(), if running => match ended
                .map(failure)
            {
                None => {
                    // Every loop has ended: nothing is left to hold the
                    // connection for. Under a cancel the close is its
                    // author's, with its reason.
                    running = false;
                    if !cancel.is_cancelled() {
                        cancel.cancel();
                        sender.close(&[]);
                    }
                }
                // Under a cancel the session is ending already, by the
                // host's close or the connection's: what a loop fails
                // on from then is the teardown's. A panic is still said.
                Some(Some((e, reason)))
                    if error.is_none()
                        && (!cancel.is_cancelled() || matches!(e, SessionError::Panicked(_))) =>
                {
                    log::error!("{e}; ending the session");
                    error = Some(e);
                    cancel.cancel();
                    sender.close(reason);
                }
                Some(Some((e, _))) => log::debug!("{e}, as the session was ending"),
                Some(None) => {}
            },
        }
    }
    error.map_or(Ok(()), Err)
}

impl Session {
    /// What a session is made of: bind the sources and the sinks, then
    /// [`SessionBuilder::connect`] (or [`SessionBuilder::start`]).
    pub fn builder() -> SessionBuilder {
        SessionBuilder::new()
    }

    /// Resolves once the session is over: the connection has closed and
    /// every loop has ended, so nothing still reads a source or drives a
    /// sink. It says nothing of how: that is [`Self::join`]'s, which
    /// answers at once from then on. For a host that waits on something
    /// else too, and can be awaited any number of times. (A runtime shut
    /// down under the session resolves it too: the loops are then told
    /// to stop, and not waited for.)
    pub async fn ended(&self) {
        self.over.cancelled().await;
    }

    /// Wait for the session to be over ([`Self::ended`]) and say how it
    /// ended: `Ok` when the host closed it ([`Self::close`]), else why.
    /// A wait that is dropped closes the session.
    pub async fn join(mut self) -> Result<(), SessionError> {
        let outcome = self.outcome.take().expect("taken by the one join");
        outcome
            .await
            .unwrap_or(Err(SessionError::Panicked("supervisor")))
    }

    /// What the server declared at connect: the model, its streams, its
    /// devices, its grids.
    pub fn spec(&self) -> &SessionSpec {
        &self.spec
    }

    /// Now on the session's clock: the client's clock at the wire's
    /// origin ([`crate::clock::SessionClock`]), which the steps' instants
    /// ([`input::ActionHooks`]) are on.
    pub fn now(&self) -> i64 {
        self.clock.now()
    }

    /// End the session: its loops are told to stop first, so nothing
    /// more is realized, then the connection, with an application reason
    /// (see [`policy_proto::close`]), which a drop does not give.
    /// [`Self::join`] then answers `Ok`, unless the session had failed
    /// already or a loop panics on its way out.
    pub fn close(&self, reason: &[u8]) {
        self.cancel.cancel();
        self.sender.close(reason);
    }
}

impl Drop for Session {
    /// The handles share the connection, so this is what ends it — and with
    /// it every loop still on it.
    fn drop(&mut self) {
        self.close(&[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Counts the decisions the dispatcher reports.
    #[derive(Default)]
    struct Decisions(std::sync::atomic::AtomicU64);

    impl input::ActionHooks for Decisions {
        fn on_decision(&self, _: Option<&lead::Observation>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// A dispatcher with `limit` over the client's end of a loopback
    /// connection, handing over a queue of `backlog`, running; with the
    /// server's end, the queue, and the decisions it reports.
    async fn reading(
        limit: Duration,
        backlog: usize,
    ) -> (
        tokio::task::JoinHandle<Result<(), DispatchError>>,
        quinn::Connection,
        std::sync::mpsc::Receiver<Step>,
        Arc<Decisions>,
    ) {
        let (client, server) = crate::testing::connected().await;
        let (steps, queued) = std::sync::mpsc::sync_channel(backlog);
        let decisions = Arc::new(Decisions::default());
        let dispatcher = Dispatcher::new(
            Receiver::over(client),
            steps,
            Arc::new(LeadLoop::new(Box::new(lead::QuantileLead::default()))),
            decisions.clone(),
            Duration::from_millis(100),
            limit,
            SessionClock::new(),
        );
        let running = tokio::spawn(dispatcher.run(CancellationToken::new()));
        (running, server, queued, decisions)
    }

    /// A step the server sends, anchored at frame `anchor`.
    fn send_step(server: &quinn::Connection, anchor: u64) {
        let step = policy_proto::ActionsMsg {
            states: Vec::new(),
            anchor,
            anchor_at: 0,
            slack: Vec::new(),
        };
        server
            .send_datagram(policy_proto::encode(&step).unwrap().into())
            .unwrap();
    }

    /// The next step handed over, waited for off the runtime's threads.
    async fn handed(
        queued: std::sync::mpsc::Receiver<Step>,
    ) -> (Step, std::sync::mpsc::Receiver<Step>) {
        tokio::task::spawn_blocking(move || {
            let step = queued
                .recv_timeout(Duration::from_secs(5))
                .expect("no step handed over");
            (step, queued)
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn the_dispatcher_gives_up_on_steps_silent_past_the_limit() {
        let limit = Duration::from_millis(100);
        let started = std::time::Instant::now();
        let (dispatcher, _server, _queued, _) = reading(limit, 8).await;
        assert!(matches!(dispatcher.await.unwrap(), Err(DispatchError::Timeout(l)) if l == limit));
        assert!(started.elapsed() >= limit);
    }

    #[tokio::test]
    async fn a_loop_that_fails_under_the_hosts_close_does_not_fail_the_session() {
        let (client, server) = crate::testing::connected().await;
        let sender = Connection::over(spec(), client).sender;
        let cancel = CancellationToken::new();
        let (endings, ended) = mpsc::unbounded_channel();
        // The host's close, then a loop's failure and a loop's panic.
        cancel.cancel();
        sender.close(b"done");
        let gone = audio::AudioError::Source(anyhow::anyhow!("unplugged"));
        endings
            .send(Ended::Audio("audio".into(), Err(gone)))
            .unwrap();
        drop(endings);
        assert!(supervise(ended, sender, cancel).await.is_ok());
        assert_eq!(seen_by(&server).await, "done");

        let (client, _server) = crate::testing::connected().await;
        let sender = Connection::over(spec(), client).sender;
        let cancel = CancellationToken::new();
        let (endings, ended) = mpsc::unbounded_channel();
        cancel.cancel();
        sender.close(b"done");
        endings.send(Ended::Panicked("video")).unwrap();
        drop(endings);
        assert!(matches!(
            supervise(ended, sender, cancel).await,
            Err(SessionError::Panicked("video"))
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_supervisor_that_panics_still_ends_the_session() {
        async fn panicking() -> Result<(), SessionError> {
            panic!("the supervisor's own")
        }
        let (client, server) = crate::testing::connected().await;
        let sender = Connection::over(spec(), client).sender;
        let cancel = CancellationToken::new();
        // A loop that runs until it is cancelled.
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread = std::thread::spawn({
            let (cancel, stopped) = (cancel.clone(), Arc::clone(&stopped));
            move || {
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                stopped.store(true, std::sync::atomic::Ordering::Release);
            }
        });
        // And a task that does, as the dispatcher is one.
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task = tokio::spawn({
            let (cancel, done) = (cancel.clone(), Arc::clone(&done));
            async move {
                cancel.cancelled().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                done.store(true, std::sync::atomic::Ordering::Release);
            }
        });
        let how = supervised(panicking(), sender, cancel, vec![thread], vec![task]).await;
        assert!(matches!(how, Err(SessionError::Panicked("supervisor"))));
        // Joined before the answer, not merely told to stop.
        assert!(stopped.load(std::sync::atomic::Ordering::Acquire));
        assert!(done.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(seen_by(&server).await, "internal_error");
    }

    #[test]
    fn a_video_stream_goes_in_the_first_codec_the_server_takes_that_we_encode() {
        let offering = |codecs: &[Codec]| policy_proto::StreamSpec {
            name: "video".into(),
            modality: policy_proto::Modality::Video {
                width: FORMAT.width,
                height: FORMAT.height,
            },
            sample_rate: std::num::NonZeroU32::new(20).unwrap(),
            codecs: codecs.to_vec(),
        };
        let picked = |codecs: &[Codec]| default_encoder(&offering(codecs)).map(|e| e.codec());
        // The server's order, not ours.
        assert_eq!(picked(&[Codec::Rgb24, Codec::H264]).unwrap(), Codec::Rgb24);
        assert_eq!(picked(&[Codec::H264, Codec::Rgb24]).unwrap(), Codec::H264);
        // What we do not encode is passed over.
        assert_eq!(picked(&[Codec::Pcm16, Codec::Rgb24]).unwrap(), Codec::Rgb24);
        assert!(matches!(
            picked(&[Codec::Pcm16]),
            Err(BindError::Unsupported(_))
        ));
    }

    #[test]
    fn each_ending_is_the_error_and_the_close_reason_it_should_be() {
        use policy_proto::close::{INTERNAL_ERROR, IO_ERROR, PROTOCOL_ERROR, TIMEOUT};
        let unplugged = || anyhow::anyhow!("unplugged");
        let (error, reason) = failure(Ended::Video(
            "video".into(),
            Err(video::VideoError::Source(unplugged())),
        ))
        .unwrap();
        assert!(
            matches!(error, SessionError::Io(IoError::Video { stream, .. }) if stream == "video")
        );
        assert_eq!(reason, IO_ERROR);
        let (error, reason) = failure(Ended::Audio(
            "audio".into(),
            Err(audio::AudioError::Source(unplugged())),
        ))
        .unwrap();
        assert!(
            matches!(error, SessionError::Io(IoError::Audio { stream, .. }) if stream == "audio")
        );
        assert_eq!(reason, IO_ERROR);
        // A sink that fails is the session's end too.
        let sink = input::SchedulerError {
            device: "mouse".into(),
            error: unplugged().into(),
        };
        let (error, reason) = failure(Ended::Scheduler(Err(sink))).unwrap();
        assert!(
            matches!(error, SessionError::Io(IoError::Device { device, .. }) if device == "mouse")
        );
        assert_eq!(reason, IO_ERROR);
        let silent = DispatchError::Timeout(Duration::from_secs(30));
        let (error, reason) = failure(Ended::Dispatcher(Err(silent))).unwrap();
        assert!(matches!(error, SessionError::Link(LinkError::Timeout(_))));
        assert_eq!(reason, TIMEOUT);
        let garbled = RecvError::Protocol(ProtoError::TooLarge(1));
        let garbled = DispatchError::Recv(garbled);
        let (error, reason) = failure(Ended::Dispatcher(Err(garbled))).unwrap();
        assert!(matches!(error, SessionError::Link(LinkError::Protocol(_))));
        assert_eq!(reason, PROTOCOL_ERROR);
        let (error, reason) = failure(Ended::Panicked("video")).unwrap();
        assert!(matches!(error, SessionError::Panicked("video")));
        assert_eq!(reason, INTERNAL_ERROR);
        // What ends nothing: a loop that stopped as asked, and the
        // connection's own end.
        assert!(failure(Ended::Video("video".into(), Ok(()))).is_none());
        assert!(failure(Ended::Scheduler(Ok(()))).is_none());
        let closed = DispatchError::Recv(RecvError::Closed(CloseReason::Local));
        assert!(failure(Ended::Dispatcher(Err(closed))).is_none());
    }

    #[tokio::test]
    async fn a_loop_that_fails_ends_the_session_with_its_error_and_reason() {
        let (client, server) = crate::testing::connected().await;
        let sender = Connection::over(spec(), client).sender;
        let cancel = CancellationToken::new();
        let (endings, ended) = mpsc::unbounded_channel();
        let gone = audio::AudioError::Source(anyhow::anyhow!("unplugged"));
        endings
            .send(Ended::Audio("audio".into(), Err(gone)))
            .unwrap();
        drop(endings);
        let how = supervise(ended, sender, cancel.clone()).await;
        assert!(matches!(how, Err(SessionError::Io(IoError::Audio { .. }))));
        // The other loops are told to stop, and the server why.
        assert!(cancel.is_cancelled());
        assert_eq!(seen_by(&server).await, "io_error");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_loop_that_panics_ends_the_session_as_an_internal_error() {
        /// A source whose read panics.
        struct Panics;
        impl video::VideoSource for Panics {
            fn format(&self) -> video::VideoFormat {
                FORMAT
            }
            fn grab(&mut self) -> Result<video::VideoFrame, video::GrabError> {
                panic!("the source's own")
            }
        }
        let (client, server) = crate::testing::connected().await;
        let session = Session::builder()
            .stream("video", Video::new(Panics))
            .device("keyboard", Taking)
            .start(Connection::over(spec(), client))
            .unwrap();
        let end = session.join().await.unwrap_err();
        assert!(matches!(end, SessionError::Panicked("video")), "{end}");
        assert_eq!(seen_by(&server).await, "internal_error");
    }

    /// A runtime shut down under a session: its supervisor is dropped
    /// with it, and the loops must not go on sampling.
    #[test]
    fn a_runtime_shut_down_under_a_session_stops_its_loops() {
        /// Counts its reads.
        struct Counting(Arc<std::sync::atomic::AtomicUsize>);
        impl video::VideoSource for Counting {
            fn format(&self) -> video::VideoFormat {
                FORMAT
            }
            fn grab(&mut self) -> Result<video::VideoFrame, video::GrabError> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(video::VideoFrame {
                    width: FORMAT.width,
                    height: FORMAT.height,
                    data: vec![0u8; (FORMAT.width * FORMAT.height * 3) as usize].into(),
                    at_ns: crate::clock::now_ns(),
                })
            }
        }
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let session = runtime.block_on(async {
            let (client, server) = crate::testing::connected().await;
            // The server's side stands for the test's length.
            std::mem::forget(server);
            Session::builder()
                .stream("video", Video::new(Counting(Arc::clone(&reads))))
                .device("keyboard", Taking)
                .start(Connection::over(spec(), client))
                .unwrap()
        });
        // The loop is running.
        std::thread::sleep(Duration::from_millis(200));
        assert!(reads.load(std::sync::atomic::Ordering::Relaxed) > 0);
        runtime.shutdown_background();
        std::thread::sleep(Duration::from_millis(300));
        let after = reads.load(std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), after);
        // What is left of it is no use, and dropping it is no trouble.
        std::mem::forget(session);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_that_is_dropped_closes_its_connection() {
        let (client, server) = crate::testing::connected().await;
        let session = whole().start(Connection::over(spec(), client)).unwrap();
        drop(session);
        assert_eq!(seen_by(&server).await, "");
    }

    #[tokio::test]
    async fn a_start_refused_before_the_tables_are_read_closes_the_connection_too() {
        let (client, server) = crate::testing::connected().await;
        let twice = whole().stream("video", Video::new(video::LatestFrame::new(FORMAT)));
        assert!(matches!(
            twice.start(Connection::over(spec(), client)),
            Err(ConnectError::Bind(BindError::BoundTwice(name))) if name == "video"
        ));
        assert_eq!(seen_by(&server).await, "bind_failed");
    }

    #[test]
    fn a_table_whose_first_stream_is_not_video_is_refused() {
        let mut spec = spec();
        let mut streams = spec.streams.streams().to_vec();
        streams.reverse();
        spec.streams = policy_proto::StreamTable::new(streams);
        assert!(matches!(
            whole().bind(&spec),
            Err(BindError::Unsupported(why)) if why.contains("\"audio\"")
        ));
    }

    #[test]
    fn an_audio_stream_goes_in_the_first_pcm_codec_the_server_takes() {
        let offering = |codecs: &[Codec]| policy_proto::StreamSpec {
            name: "audio".into(),
            modality: policy_proto::Modality::Audio { channels: 1 },
            sample_rate: std::num::NonZeroU32::new(16_000).unwrap(),
            codecs: codecs.to_vec(),
        };
        let picked = |codecs: &[Codec]| {
            default_audio_encoder(&offering(codecs)).map(|encoder| encoder.codec())
        };
        // The server's order, not ours.
        assert_eq!(picked(&[Codec::Pcm32, Codec::Pcm16]).unwrap(), Codec::Pcm32);
        assert_eq!(picked(&[Codec::Pcm16, Codec::Pcm32]).unwrap(), Codec::Pcm16);
        assert!(picked(&[Codec::H264]).is_err());
    }

    #[tokio::test]
    async fn what_is_no_step_ends_the_dispatcher_as_a_protocol_error() {
        let (dispatcher, server, _queued, _) = reading(Duration::from_secs(5), 8).await;
        server.send_datagram(vec![0xff; 3].into()).unwrap();
        let end = dispatcher.await.unwrap();
        assert!(matches!(
            end,
            Err(DispatchError::Recv(RecvError::Protocol(_)))
        ));
    }

    #[tokio::test]
    async fn steps_keep_the_dispatcher_from_going_silent_until_the_close_ends_it() {
        let limit = Duration::from_secs(1);
        let (dispatcher, server, _queued, _) = reading(limit, 64).await;
        // A limit and a half of steps, each well inside the limit.
        for anchor in 0..30 {
            send_step(&server, anchor);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!dispatcher.is_finished());
        server.close(0u32.into(), b"");
        let end = dispatcher.await.unwrap();
        assert!(matches!(
            end,
            Err(DispatchError::Recv(RecvError::Closed(_)))
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_step_older_than_the_newest_is_handed_over_but_not_reported() {
        let (dispatcher, server, queued, decisions) = reading(Duration::from_secs(5), 8).await;
        send_step(&server, 3);
        let (step, queued) = handed(queued).await;
        assert_eq!(step.anchor, 3);
        // The scheduler gets both, to drop the older by its own rule; the
        // lead loop takes the newer alone.
        send_step(&server, 2);
        send_step(&server, 4);
        let (one, queued) = handed(queued).await;
        let (other, queued) = handed(queued).await;
        let mut anchors = [one.anchor, other.anchor];
        anchors.sort_unstable();
        assert_eq!(anchors, [2, 4]);
        assert_eq!(decisions.0.load(std::sync::atomic::Ordering::Relaxed), 2);
        server.close(0u32.into(), b"");
        let end = dispatcher.await.unwrap();
        assert!(matches!(
            end,
            Err(DispatchError::Recv(RecvError::Closed(_)))
        ));
        assert!(queued.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_scheduler_that_is_behind_costs_the_newest_steps_not_the_dispatcher() {
        let (dispatcher, server, queued, decisions) = reading(Duration::from_secs(5), 1).await;
        for anchor in 1..=3 {
            send_step(&server, anchor);
        }
        // All three are read, the backlog of one holding the first.
        while decisions.0.load(std::sync::atomic::Ordering::Relaxed) < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!dispatcher.is_finished());
        assert_eq!(queued.try_recv().unwrap().anchor, 1);
        assert!(queued.try_recv().is_err());
        drop(queued);
        send_step(&server, 4);
        // The scheduler gone is its owner's end, not a failure.
        assert!(dispatcher.await.unwrap().is_ok());
    }

    #[test]
    fn a_connect_error_names_what_the_host_decides_on() {
        let refused = ConnectError::Refused {
            code: 0,
            reason: "auth_failed".into(),
        };
        assert_eq!(
            refused.to_string(),
            "the server refused the connection (0): auth_failed"
        );
        let unfed = ConnectError::from(BindError::Unfed("video".into()));
        assert!(unfed.to_string().starts_with("stream \"video\""));
    }

    const FORMAT: video::VideoFormat = video::VideoFormat {
        width: 16,
        height: 16,
    };
    const AUDIO: audio::AudioFormat = audio::AudioFormat {
        sample_rate: 16_000,
        channels: 1,
    };

    /// A model of a raw video stream the decisions pace on, an audio
    /// stream, and a keyboard.
    fn spec() -> SessionSpec {
        use policy_proto::{DeviceSpec, Modality, StreamSpec, StreamTable};
        let rate = |hz| std::num::NonZeroU32::new(hz).unwrap();
        SessionSpec {
            model_id: "model".into(),
            streams: StreamTable::new(vec![
                StreamSpec {
                    name: "video".into(),
                    modality: Modality::Video {
                        width: FORMAT.width,
                        height: FORMAT.height,
                    },
                    sample_rate: rate(20),
                    codecs: vec![Codec::Rgb24],
                },
                StreamSpec {
                    name: "audio".into(),
                    modality: Modality::Audio {
                        channels: AUDIO.channels,
                    },
                    sample_rate: rate(AUDIO.sample_rate),
                    codecs: vec![Codec::Pcm16],
                },
            ]),
            action_period: Duration::from_millis(50),
            decision_period: Duration::from_millis(100),
            delay: Duration::from_millis(100),
            devices: vec![DeviceSpec {
                name: "keyboard".into(),
                kind: policy_proto::hid::KEYBOARD,
                axes: vec![],
            }],
        }
    }

    /// A sink that takes every state.
    struct Taking;

    impl input::DeviceSink for Taking {
        fn apply(&mut self, _: &[u32], _: &[(u32, i32)]) -> Result<(), input::ApplyError> {
            Ok(())
        }
    }

    /// A source that is gone at its first grab.
    struct Gone;

    impl video::VideoSource for Gone {
        fn format(&self) -> video::VideoFormat {
            FORMAT
        }

        fn grab(&mut self) -> Result<video::VideoFrame, video::GrabError> {
            Err(video::GrabError::Fatal(anyhow::anyhow!("unplugged")))
        }
    }

    /// The bindings a session of [`spec`] takes.
    fn whole() -> SessionBuilder {
        Session::builder()
            .stream("video", Video::new(video::LatestFrame::new(FORMAT)))
            .device("keyboard", Taking)
    }

    /// What `builder` is refused for, started over a loopback connection.
    async fn refused(builder: SessionBuilder) -> BindError {
        let (client, _server) = crate::testing::connected().await;
        match builder.start(Connection::over(spec(), client)) {
            Err(ConnectError::Bind(e)) => e,
            Err(e) => panic!("{e}"),
            Ok(_) => panic!("started"),
        }
    }

    /// How the server saw the connection end.
    async fn seen_by(server: &quinn::Connection) -> String {
        let end = tokio::time::timeout(Duration::from_secs(5), server.closed())
            .await
            .expect("the session's end closes the connection");
        match end {
            quinn::ConnectionError::ApplicationClosed(close) => {
                String::from_utf8_lossy(&close.reason).into_owned()
            }
            other => panic!("{other}"),
        }
    }

    #[tokio::test]
    async fn a_name_bound_twice_is_refused_before_the_dial() {
        let target = Target {
            addr: "not an address".into(),
            token: String::new(),
            cert_pem: String::new(),
        };
        let twice = whole().stream("video", Audio::new(audio::ring(AUDIO).0));
        let Err(refused) = twice.connect(&target).await else {
            panic!("connected");
        };
        assert!(
            matches!(&refused, ConnectError::Bind(BindError::BoundTwice(name)) if name == "video"),
            "{refused}"
        );
        let twice = whole().device("keyboard", Taking);
        assert!(matches!(
            twice.connect(&target).await,
            Err(ConnectError::Bind(BindError::BoundTwice(_)))
        ));
        let rate = whole().lead_miss_rate(1.5);
        assert!(matches!(
            rate.connect(&target).await,
            Err(ConnectError::Options(_))
        ));
    }

    #[tokio::test]
    async fn what_does_not_fit_the_servers_tables_is_refused() {
        let other = video::VideoFormat {
            width: 8,
            height: 8,
        };
        let keyboard = || Session::builder().device("keyboard", Taking);
        let video = || video::LatestFrame::new(FORMAT);
        assert!(matches!(
            refused(whole().stream("left", Video::new(video()))).await,
            BindError::NoSuchStream(name) if name == "left"
        ));
        assert!(matches!(
            refused(keyboard().stream("audio", Video::new(video()))).await,
            BindError::WrongKind { .. }
        ));
        assert!(matches!(
            refused(keyboard().stream("video", Video::new(video::LatestFrame::new(other)))).await,
            BindError::WrongFormat(name) if name == "video"
        ));
        // The stream offers raw frames alone.
        let h264 = video::H264Encoder::new().unwrap();
        assert!(matches!(
            refused(keyboard().stream("video", Video::new(video()).encoder(h264))).await,
            BindError::Unsupported(_)
        ));
        // The stream offers 16-bit samples alone.
        assert!(matches!(
            refused(whole().stream(
                "audio",
                Audio::new(audio::ring(AUDIO).0).encoder(audio::Pcm32)
            ))
            .await,
            BindError::Unsupported(_)
        ));
        // The stream the decisions pace on must be fed; the audio need not.
        assert!(matches!(
            refused(keyboard().stream("audio", Audio::new(audio::ring(AUDIO).0))).await,
            BindError::Unfed(name) if name == "video"
        ));
        assert!(matches!(
            refused(Session::builder().stream("video", Video::new(video()))).await,
            BindError::Unbound(name) if name == "keyboard"
        ));
        assert!(matches!(
            refused(whole().device("mouse", Taking)).await,
            BindError::NoSuchDevice(name) if name == "mouse"
        ));
    }

    #[tokio::test]
    async fn a_session_that_is_refused_closes_the_connection() {
        let (client, server) = crate::testing::connected().await;
        let unbound =
            Session::builder().stream("video", Video::new(video::LatestFrame::new(FORMAT)));
        assert!(unbound.start(Connection::over(spec(), client)).is_err());
        assert_eq!(seen_by(&server).await, "bind_failed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_the_host_closes_ends_well() {
        let (client, server) = crate::testing::connected().await;
        let (ring, feed) = audio::ring(AUDIO);
        let session = whole()
            .stream("audio", Audio::new(ring))
            .start(Connection::over(spec(), client))
            .unwrap();
        session.close(b"done");
        // A source that ends under the close is no failure.
        drop(feed);
        // Any number may wait for the end; one is told how it went.
        tokio::join!(session.ended(), session.ended());
        assert!(session.join().await.is_ok());
        assert_eq!(seen_by(&server).await, "done");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_servers_close_is_the_sessions_error() {
        let (client, server) = crate::testing::connected().await;
        let session = whole().start(Connection::over(spec(), client)).unwrap();
        server.close(0u32.into(), b"shutting_down");
        let end = session.join().await.unwrap_err();
        assert!(
            matches!(&end, SessionError::Link(LinkError::Closed(CloseReason::Peer { reason, .. })) if reason == "shutting_down"),
            "{end}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_source_that_fails_ends_the_session_as_an_io_error() {
        let (client, server) = crate::testing::connected().await;
        let session = Session::builder()
            .stream("video", Video::new(Gone))
            .device("keyboard", Taking)
            .start(Connection::over(spec(), client))
            .unwrap();
        let end = session.join().await.unwrap_err();
        assert!(
            matches!(&end, SessionError::Io(IoError::Video { stream, .. }) if stream == "video"),
            "{end}"
        );
        assert_eq!(end.to_string(), "video stream \"video\": unplugged");
        assert_eq!(seen_by(&server).await, "io_error");
    }
}

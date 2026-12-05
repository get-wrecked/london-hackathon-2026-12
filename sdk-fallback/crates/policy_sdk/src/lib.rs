//! The client side of the policy connection: dial a policy server, prove
//! placement with the controller-minted token, and exchange the protocol's
//! payloads — samples out, action chunks in, and an account of what became
//! of them in the client's stats. `policy_proto` defines the
//! wire; this crate is the machinery every client integration shares (the
//! arcade game machine today; native sims and local demo clients next).
//!
//! [`Session::connect`] is one connection's lifetime: dial with retry
//! (pinning the certificate the grant carries), complete the
//! `Handshake`/`Ready` exchange — the token; what the session opens with
//! is staged on the server over its control API — and hold the control
//! stream open.
//! A connection is a session: the token admits it once, and the session
//! ends when the connection does, by either side's close
//! ([`Session::close_reason`] says whose). There is no redial — a
//! caller that wants another session presents another token.
//!
//! The server's `Ready` names the streams the model reads; the client
//! binds a source to each by name ([`Session::set_video_source`],
//! [`Session::set_audio_source`]) and a sink for the steps
//! ([`Session::set_actions_sink`]), and the session samples, encodes and
//! sends from the sources, and realizes the steps through the sink, in
//! tasks of its own. A client with its own observations and its own idea
//! of what an action does implements the traits ([`video::VideoSource`],
//! [`audio::AudioSource`], [`input::ActionsSink`]) — or, for audio, takes
//! the SDK's ring ([`audio::ring`]) and pushes into it from the device's
//! callback; one that plays a game
//! on the machine it runs on takes the platform's backends behind them
//! from `policy_desktop` (`ScreenSource`, `DeviceAudio`, and
//! `SharedApplier` over `policy_input`'s applier as the sink).

use std::error::Error;
use std::time::Duration;

use policy_proto::{SampleStreamStats, StreamId};

pub mod audio;
pub mod clock;
pub mod input;
pub mod lead;
pub mod lockstep;
pub mod packet;
pub mod report;
pub mod session;
pub mod video;

pub use report::ActionReporter;
pub use session::{
    AllowedCodecs, BindError, CloseReason, ConnectOptions, Session, Target, make_client_endpoint,
};

/// How long a connection may go without a step before the session closes
/// it as wedged, once a sink is set. A server sends one every decision
/// period as long as frames reach it, so silence this long is a server
/// that stopped deciding — which QUIC keep-alives would otherwise hide
/// indefinitely. For clients that pace the server; a lockstep client,
/// whose server waits on it, has no sink.
pub const ACTIONS_LIVENESS_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a frame has to reach the server before it is abandoned. A
/// frame is worth what it says about now, and a newer capture is behind
/// it, so one that has not landed by then is not worth retransmitting. A
/// constant for now, rather than the stream's period, which is what the
/// model consumes and says nothing about how long delivery may take.
pub const SEND_FRAME_TIMEOUT: Duration = Duration::from_millis(50);

/// How often a session sends its account of itself to the server
/// ([`Session::send_stats`]), from a task of its own.
pub const STATS_EVERY: Duration = Duration::from_secs(10);

/// What a source's pumps have done so far, cumulative, for callers to
/// sample and for the client's snapshots ([`Session::send_stats`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct PumpStats {
    /// Samples the server acknowledged, and their framed bytes.
    pub sent: u64,
    pub sent_bytes: u64,
    /// Samples not delivered by their deadline ([`SendError::Late`]).
    pub late: u64,
    /// Audio samples beyond full scale, clamped on the wire by a 16-bit
    /// codec.
    pub clipped: u64,
    /// Audio packets the source counted that never reached the pump: a gap
    /// in its sequence with nothing lost at the device.
    pub lost: u64,
    /// Audio packets the source refused for lack of room.
    pub dropped: u64,
    /// Audio packets past the send deadline when the drain took them.
    pub stale: u64,
    /// The audio device's rate off nominal, once the timeline has measured
    /// it; positive: fast.
    pub audio_skew_ppm: Option<f64>,
}

impl PumpStats {
    /// Count one send's outcome; a [`SendError::Broken`] is the caller's.
    pub(crate) fn record(&mut self, outcome: Result<usize, SendError>) -> Result<(), SendError> {
        match outcome {
            Ok(bytes) => {
                self.sent += 1;
                self.sent_bytes += bytes as u64;
            }
            Err(SendError::Late) => self.late += 1,
            Err(e @ SendError::Broken(_)) => return Err(e),
        }
        Ok(())
    }

    fn for_stream(self, id: StreamId) -> SampleStreamStats {
        SampleStreamStats {
            id,
            sent: self.sent,
            sent_bytes: self.sent_bytes,
            dropped_pending: self.dropped,
            late: self.late,
            clipped: self.clipped,
        }
    }
}

/// Why one sample send failed — the cases callers treat differently.
#[derive(Debug)]
pub enum SendError {
    /// Not delivered by its deadline: its stream was reset, so nothing
    /// stale is retransmitted, and it is dropped. The connection stands.
    Late,
    /// The send failed: the connection is dead, and the session with it.
    Broken(String),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Late => write!(f, "sample missed its deadline; its stream was reset"),
            Self::Broken(e) => write!(f, "{e}"),
        }
    }
}

impl Error for SendError {}

/// The transport between two readings of [`Session::connection_stats`],
/// `last` the earlier: the path's window, loss and congestion, the
/// acknowledgements each way, the frames that said a sender was waiting on
/// the peer, and the connection's totals. What says whether a frame's way
/// to the server is the window's or the path's.
pub fn describe_transport(now: &quinn::ConnectionStats, last: &quinn::ConnectionStats) -> String {
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let d = |a: u64, b: u64| a.saturating_sub(b);
    let (p, q) = (&now.path, &last.path);
    let (tx, ltx, rx, lrx) = (&now.frame_tx, &last.frame_tx, &now.frame_rx, &last.frame_rx);
    format!(
        "quic: rtt {:.2} ms, cwnd {} B, mtu {}; since last: {} packets sent, {} lost ({} B), \
         {} congestion events, {} black holes; acks tx {} rx {}; blocked on: data {}, stream \
         data {}, uni streams {}; credit rx: max_data {}, max_stream_data {}, max_streams_uni \
         {}; streams opened {}, reset {}; udp tx {} datagrams {} B in {} ios, rx {} datagrams \
         {} B; connection: {} lost of {} sent, {} congestion events",
        ms(p.rtt),
        p.cwnd,
        p.current_mtu,
        d(p.sent_packets, q.sent_packets),
        d(p.lost_packets, q.lost_packets),
        d(p.lost_bytes, q.lost_bytes),
        d(p.congestion_events, q.congestion_events),
        d(p.black_holes_detected, q.black_holes_detected),
        d(tx.acks, ltx.acks),
        d(rx.acks, lrx.acks),
        d(tx.data_blocked, ltx.data_blocked),
        d(tx.stream_data_blocked, ltx.stream_data_blocked),
        d(tx.streams_blocked_uni, ltx.streams_blocked_uni),
        d(rx.max_data, lrx.max_data),
        d(rx.max_stream_data, lrx.max_stream_data),
        d(rx.max_streams_uni, lrx.max_streams_uni),
        d(tx.stream, ltx.stream),
        d(tx.reset_stream, ltx.reset_stream),
        d(now.udp_tx.datagrams, last.udp_tx.datagrams),
        d(now.udp_tx.bytes, last.udp_tx.bytes),
        d(now.udp_tx.ios, last.udp_tx.ios),
        d(now.udp_rx.datagrams, last.udp_rx.datagrams),
        d(now.udp_rx.bytes, last.udp_rx.bytes),
        p.lost_packets,
        p.sent_packets,
        p.congestion_events,
    )
}

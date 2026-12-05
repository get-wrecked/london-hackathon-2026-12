//! The client side of the policy connection: dial a policy server, prove
//! placement with the controller-minted token, and exchange the protocol's
//! payloads — samples out, action chunks in, and a record of what became
//! of each for the host's hooks. `policy_proto` defines the
//! wire; this crate is the machinery every client integration shares (the
//! arcade game machine today; native sims and local demo clients next).
//!
//! A [`Session`] ([`Session::builder`]) is one connection's lifetime: dial once
//! (pinning the certificate the grant carries), complete the
//! `Handshake`/`Ready` exchange, which the token opens.
//! A connection is a session: the token admits it once, and the session
//! ends when the connection does, by either side's close
//! ([`Session::join`] says whose). There is no redial — a
//! caller that wants another session presents another token.
//!
//! The server's `Ready` names the streams the model reads; the client
//! binds an input to each by name ([`SessionBuilder::stream`], a
//! [`Video`] or an [`Audio`]) and an output to each device the steps
//! are realized on ([`SessionBuilder::device`]), and the session
//! samples, encodes and sends from the sources, and realizes the steps
//! through the sinks, in threads of its own. A client with its own
//! observations and its own idea of what an action does implements the traits ([`video::VideoSource`],
//! [`audio::AudioSource`], [`input::DeviceSink`]) — or, for audio, takes
//! the SDK's ring ([`audio::ring`]) and pushes into it from the device's
//! callback; one that plays a game
//! on the machine it runs on takes the platform's backends behind them
//! from `policy_desktop` (`ScreenSource`, `DeviceAudio`, and
//! `device_sink` over `policy_input`'s applier as the sinks).

use std::error::Error;
use std::time::Duration;

pub mod audio;
pub mod clock;
pub mod input;
pub mod lead;
pub mod packet;
pub mod session;
#[cfg(test)]
pub(crate) mod testing;
pub mod transport;
pub mod video;

pub use session::{
    Audio, BindError, CloseReason, ConnectError, DeviceOutput, DispatchError, Dispatcher, IoError,
    LinkError, Session, SessionBuilder, SessionError, StreamInput, Target, Video,
};
pub use transport::{Connection, Receiver, RecvError, Sender, SessionSpec, Step, connect};

/// How long a connection may go without a step before the session closes
/// it ([`policy_proto::close::TIMEOUT`]). A server sends one every decision
/// period as long as frames reach it, so silence this long is a server
/// that stopped deciding — which QUIC keep-alives would otherwise hide
/// indefinitely.
pub const ACTIONS_LIVENESS_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a video frame has to reach the server before it is
/// abandoned, on two clocks: the loop's from the grab, an encode that
/// takes it all making the frame late before it is sent, and the sink's
/// from the send, past which the send is abandoned. A frame is worth what
/// it says about now, and a newer capture is behind it, so one that has
/// not landed by then is not worth retransmitting. A constant for now,
/// rather than the stream's period, which is what the model consumes and
/// says nothing about how long delivery may take.
pub const SEND_FRAME_TIMEOUT: Duration = Duration::from_millis(50);

/// Why a sample was not sent.
#[derive(Debug)]
pub enum SendError {
    /// The connection is over, and how it ended; or, on the reliable
    /// transport, the server refused the sample on one it kept
    /// ([`CloseReason::Lost`] then). A session ends on either.
    Broken(CloseReason),
}

impl SendError {
    /// A send that failed on `connection`: how the connection ended if it
    /// has, else lost with `detail`, the failure as the sender saw it.
    pub(crate) fn broken(connection: &quinn::Connection, detail: String) -> Self {
        Self::Broken(match connection.close_reason() {
            Some(e) => CloseReason::from_error(&e),
            None => CloseReason::Lost(detail),
        })
    }
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Broken(reason) => write!(f, "{reason}"),
        }
    }
}

impl Error for SendError {}

/// The README's examples, compiled with the tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

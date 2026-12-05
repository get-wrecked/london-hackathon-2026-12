//! Base protocol of the policy-server QUIC connection: stream conventions,
//! length-delimited framing, and the control-message types. Shared by the
//! policy server (`policy_transport`) and its clients (`arcade_game_server`,
//! SDK clients), so both ends build against one definition of the wire.
//!
//! Transport-agnostic on purpose: framing runs over any tokio
//! `AsyncRead`/`AsyncWrite` and nothing here depends on quinn.
//!
//! # Stream conventions
//!
//! - The connection's **first client-opened bidirectional stream is the
//!   control stream**. It carries the connect handshake
//!   ([`ControlMessage::Handshake`] up, [`ControlMessage::Ready`] back) and,
//!   later, the client's statistics snapshots ([`ControlMessage::Stats`]),
//!   and stays open for the connection's life as the session plane. The
//!   client must not open any other stream until `Ready` arrives, which is
//!   what makes "first" unambiguous.
//! - **A connection is a session.** The token admits one connection, once;
//!   the session it opens ends with the connection — by either side closing
//!   it, with one of the reasons in [`close`] — and there is no redial. A
//!   client that wants another session presents another token. The
//!   handshake carries the token alone: what the session opens with (its
//!   instruction) is its params, set over the server's control API — staged
//!   for the session ahead of its connection, and installed on its batch row
//!   before its first sample is consumed.
//! - Every **client-opened unidirectional stream carries one sample**: one
//!   byte, the [`StreamId`] of the sample stream it belongs to, then one
//!   framed [`Sample`], then FIN. One QUIC stream per sample isolates packet
//!   loss between samples, and a sender can abandon a stale one mid-flight
//!   by resetting its stream. The ids are the checkpoint's stream table,
//!   which [`ControlMessage::Ready`] hands the client at connect: the
//!   model's streams (video at the frame grid's rate; audio as one
//!   [`AudioChunk`] per period of its grid). The sample's variant says its
//!   modality independently of the id, so a sample sent on the wrong
//!   stream is a protocol error rather than a misdecoded payload.
//! - Every **server-opened unidirectional stream carries one step's
//!   actions**: one framed [`ActionsMsg`] — the model's control states
//!   for the step, as it emitted them ([`ControlState`]), and the
//!   decision's word on the client's pacing — then FIN. One stream per step
//!   isolates packet loss between steps, and the server abandons a step
//!   not delivered by the time the client would drop it as stale
//!   ([`ACTION_LATENESS_TOLERANCE`] past its start) by resetting
//!   its stream. Steps therefore arrive in completion order, and the
//!   client applies one only if it is newer than the newest it has
//!   scheduled — which is what keeps a loss-delayed step from applying
//!   after its successor.
//!
//! The client's bidirectional stream is the control stream, by convention;
//! the client's unidirectional streams are all sample streams, told apart
//! by id, so a new modality (audio) or a second sensor is a table entry and
//! a [`Sample`] variant rather than a new convention.
//!
//! The payload types ([`Sample`], [`Frame`], [`AudioChunk`],
//! [`ActionsMsg`]) live here too, their framed sizes capped by
//! [`MAX_FRAME_MESSAGE_SIZE`], [`MAX_AUDIO_MESSAGE_SIZE`] and
//! [`MAX_ACTIONS_MESSAGE_SIZE`].
//!
//! # Framing
//!
//! Each message is a 4-byte big-endian length followed by the bincode
//! (standard config) encoding of its type, capped per stream kind
//! ([`MAX_CONTROL_MESSAGE_SIZE`], [`MAX_FRAME_MESSAGE_SIZE`],
//! [`MAX_ACTIONS_MESSAGE_SIZE`]). bincode is not self-describing, so there
//! is no protocol version and no in-place evolution of a message: both ends
//! of a connection are built from the same commit (a job's policy image, its
//! machines' `game_streamer` binary and its worker images are all pinned to
//! the job's commit), and a message that changes shape changes it for both.

use bincode::{Decode, Encode};
use std::num::NonZeroU32;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub mod hid;
mod payload;
pub use payload::*;
mod time;
pub use time::*;

/// The TLS server name of a policy server, and the SAN its certificate
/// carries. A ceremonial constant rather than a real hostname: clients pin
/// the server's exact certificate (delivered out of band by whoever bound
/// their session to it — the job's provisioning for arcade machines), so
/// identity comes from key possession; the name exists because TLS
/// validation requires one.
pub const TLS_SERVER_NAME: &str = "policy-server";

/// The application close reasons of a policy connection, as the closing
/// side writes them into QUIC's CONNECTION_CLOSE. A connection is a session,
/// so its close is the session's end, and the reason says whose decision
/// it was: the server records it on the session's row (`ended_by`,
/// `end_reason`) and a client learns from it why it was let go. Reasons
/// are bytes on the wire; the server's are all here, so every client reads
/// the same vocabulary. A client closes with whatever reason means
/// something to it (the arcade machine says `episode_change`); the server
/// records it verbatim and reads nothing into it.
pub mod close {
    // Server → client.
    /// The `Handshake` token did not validate (signature, `exp`, `aud`,
    /// claims).
    pub const AUTH_FAILED: &[u8] = b"auth_failed";
    /// The token's `jti` was already presented: tokens are single-use.
    pub const TOKEN_USED: &[u8] = b"token_used";
    /// The token names a slot this server does not have.
    pub const NO_SUCH_SLOT: &[u8] = b"no_such_slot";
    /// The client broke the stream conventions (a second `Handshake`, an
    /// unknown control message, session params past their caps).
    pub const PROTOCOL_ERROR: &[u8] = b"protocol_error";
    /// Another token took the session's slot.
    pub const SUPERSEDED: &[u8] = b"superseded";
    /// The server is going away.
    pub const SHUTTING_DOWN: &[u8] = b"shutting_down";
    /// Lockstep: the session delivered no frame within the timeout of the
    /// pod's last decision or session start. Stepping without it would
    /// step the sim twice once it caught up, so the session ends instead.
    pub const LATE: &[u8] = b"late";
    /// The server's pod-wide config changed in a way that reset the
    /// model's state under the session (`mouse_sensitivity`); a new
    /// session starts clean on the new config.
    pub const CONFIG_CHANGED: &[u8] = b"config_changed";

    // Client → server, the SDK's own.
    /// The client gave up on a server that stopped sending steps.
    pub const WEDGED: &[u8] = b"wedged";
    /// The client handle was dropped without an explicit close.
    pub const DROPPED: &[u8] = b"dropped";
    /// The client's screen capture session failed and must be recreated.
    pub const CAPTURE_FAILED: &[u8] = b"capture_failed";
}

/// Upper bound on one framed control message. Control traffic is small
/// (handshakes, session signals); anything bigger is a protocol error, not a
/// use case.
pub const MAX_CONTROL_MESSAGE_SIZE: u32 = 64 * 1024;

/// Upper bound on one framed actions message (one inference step, on a
/// policy → machine stream of its own). A step's actions are a handful of
/// timed key/mouse entries; a megabyte of them is a protocol error.
pub const MAX_ACTIONS_MESSAGE_SIZE: u32 = 1024 * 1024;

/// How far past its start a step may still be worth delivering.
/// Normal transport jitter is tens of milliseconds; anything this late was
/// superseded by later steps, and injecting it would replay stale input
/// into the live game. The server stops sending a step it cannot deliver
/// by then; the client, for its part, drops each state whose instant has
/// passed by the time its step arrives, whatever the step's lateness.
pub const ACTION_LATENESS_TOLERANCE: std::time::Duration = std::time::Duration::from_millis(1_000);

/// Upper bound on one framed frame message (a machine → policy client-opened
/// uni stream carries exactly one observation, with a frame in one of the
/// stream's codecs).
/// Per-frame streams isolate packet loss between frames, and a sender can
/// abandon a stale frame mid-flight by resetting its stream without
/// disturbing the rest.
pub const MAX_FRAME_MESSAGE_SIZE: u32 = 16 * 1024 * 1024;

/// Upper bound on one framed audio chunk (a machine → policy client-opened
/// uni stream carries one period of one audio stream). A second of 48 kHz
/// stereo `f32` is under 400 KiB; a chunk past this is a protocol error.
pub const MAX_AUDIO_MESSAGE_SIZE: u32 = 4 * 1024 * 1024;

/// A sample stream of the checkpoint's stream table — its position in the
/// table — the first byte of every client-opened unidirectional stream.
/// Which modality and rate an id carries is the table's to say
/// ([`StreamTable`], handed to the client in [`ControlMessage::Ready`]);
/// the server refuses an id the table lacks
/// ([`ProtoError::UnknownStream`]), a sample whose kind is not the id's
/// ([`ProtoError::WrongModality`]), a frame whose size is not the stream's
/// ([`ProtoError::WrongGeometry`]), and an audio chunk that is not whole
/// frames of the stream's channels ([`ProtoError::RaggedAudio`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Encode, Decode)]
pub struct StreamId(pub u8);

/// The kind of a [`Modality`] without its parameters: what a [`Sample`]
/// variant can name, and what a modality mismatch reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModalityKind {
    Video,
    Audio,
}

/// What a sample stream carries, with the parameters of that kind of
/// sample. Several streams may share a modality (two cameras); the id tells
/// them apart, the modality says how to decode and buffer them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode)]
pub enum Modality {
    /// Frames of `width` × `height` pixels, each in the [`Codec`] it
    /// names; the server holds them as tightly packed RGB8.
    Video { width: u32, height: u32 },
    /// Interleaved `f32` PCM with `channels` channels, at the stream's
    /// `sample_rate`, in [`AudioChunk`]s as the machine captured them, each
    /// stamped; the server places them by stamp and splices them by count.
    Audio { channels: u16 },
}

impl Modality {
    pub fn kind(self) -> ModalityKind {
        match self {
            Modality::Video { .. } => ModalityKind::Video,
            Modality::Audio { .. } => ModalityKind::Audio,
        }
    }
}

/// How a stream's samples are encoded on the wire. The server offers, per
/// stream of the table, the codecs it takes in its order of preference
/// ([`StreamSpec::codecs`]); the client picks one it produces and names it
/// on every sample it sends ([`Frame::codec`], [`AudioChunk::codec`]), so
/// the server needs no session state to read a sample, and one in a codec
/// the stream does not offer is refused by name
/// ([`ProtoError::CodecNotOffered`]).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Encode, Decode, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    /// Video: a tightly packed frame of the stream's geometry, 8-bit R, G,
    /// B per pixel: width × height × 3 bytes, refused at any other length
    /// ([`ProtoError::WrongGeometry`]).
    Rgb24,
    /// Video: one H.264 access unit in Annex B byte-stream form, an IDR
    /// picture with its parameter sets, decodable on its own; its decoded
    /// dimensions are the stream's geometry ([`ProtoError::WrongDimensions`]
    /// otherwise; bytes that decode to no picture are
    /// [`ProtoError::UndecodableFrame`]). The server decodes it to RGB8 on
    /// arrival. Every frame stands alone, so a frame lost or late costs
    /// only itself, at a fraction of the raw bytes.
    H264,
    /// Audio: interleaved `f32` PCM of the stream's channels.
    Pcm32,
    /// Audio: interleaved 16-bit PCM of the stream's channels, on the wire
    /// only. The client quantises its `f32` captures to send, the server
    /// reads them back as `f32`; nothing past the wire sees anything but
    /// `f32`, at half the bytes. The 16-bit step is a hundred-thousandth of
    /// full scale, far under what the sources carry.
    Pcm16,
}

impl Codec {
    /// The modality this codec encodes.
    pub fn modality(self) -> ModalityKind {
        match self {
            Codec::Rgb24 | Codec::H264 => ModalityKind::Video,
            Codec::Pcm32 | Codec::Pcm16 => ModalityKind::Audio,
        }
    }
}

impl std::fmt::Display for Codec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Codec::Rgb24 => "rgb24",
            Codec::H264 => "h264",
            Codec::Pcm32 => "pcm32",
            Codec::Pcm16 => "pcm16",
        })
    }
}

impl std::str::FromStr for Codec {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "rgb24" => Ok(Codec::Rgb24),
            "h264" => Ok(Codec::H264),
            "pcm32" => Ok(Codec::Pcm32),
            "pcm16" => Ok(Codec::Pcm16),
            other => Err(format!(
                "unknown codec {other:?}; one of rgb24, h264, pcm32, pcm16"
            )),
        }
    }
}

/// One sample stream the checkpoint describes. Its position in the table
/// is its [`StreamId`]. Every stream is sampled: the server consumes a
/// fixed window every decision, on the stream's grid of `sample_rate`
/// samples per second (the base model's video at 10, the PCM rate for
/// audio, the action rate for the action feedback), padding what did not
/// arrive. A video frame or a realized state is one sample, stamped on its
/// own; send at the source's own rate, and the server keeps the newest per
/// grid position. Audio's samples are batched on the wire: a chunk is a
/// run of consecutive samples from its stamp on ([`AudioChunk`]), which
/// the server unpacks onto the same grid by count.
#[derive(Debug, Clone, PartialEq, Encode, Decode)]
pub struct StreamSpec {
    /// The stream's name (`"video"`, `"audio"`): how it is addressed in
    /// the model's inputs.
    pub name: String,
    pub modality: Modality,
    /// Samples per second on the stream's grid.
    pub sample_rate: NonZeroU32,
    /// The codecs the server takes this stream's samples in, most preferred
    /// first: the client picks the first it produces and names it on every
    /// sample ([`Codec`]).
    pub codecs: Vec<Codec>,
}

impl StreamSpec {
    /// Whether the server takes this stream's samples in `codec`.
    pub fn offers(&self, codec: Codec) -> bool {
        self.codecs.contains(&codec)
    }

    /// The time between two samples on the stream's grid.
    pub fn period(&self) -> std::time::Duration {
        std::time::Duration::from_secs_f64(1.0 / f64::from(self.sample_rate.get()))
    }
}

/// The checkpoint's sample streams, in the model's order: a stream's id is
/// its position. The server builds it from the model's description and hands
/// it to every client in [`ControlMessage::Ready`]; the client opens sample
/// streams by those ids, and nothing else.
#[derive(Debug, Clone, PartialEq, Encode, Decode)]
pub struct StreamTable(Vec<StreamSpec>);

impl StreamTable {
    /// The table's offers are well-formed: every video and audio stream
    /// offers at least one codec, each of its own modality, and the
    /// action-feedback stream none. What the server checks of the table it
    /// builds, and the client of the one it is told.
    pub fn check_offer(&self) -> Result<(), ProtoError> {
        for (i, s) in self.0.iter().enumerate() {
            let id = StreamId(i as u8);
            let ok =
                !s.codecs.is_empty() && s.codecs.iter().all(|c| c.modality() == s.modality.kind());
            if !ok {
                return Err(ProtoError::BadOffer { id });
            }
            // H.264's 4:2:0 chroma has one sample per two pixels each way:
            // an odd side has no whole picture to code.
            if let Modality::Video { width, height } = s.modality
                && s.codecs.contains(&Codec::H264)
                && (width % 2 != 0 || height % 2 != 0)
            {
                return Err(ProtoError::OddGeometryForCodec {
                    id,
                    codec: Codec::H264,
                    width,
                    height,
                });
            }
        }
        Ok(())
    }

    pub fn new(streams: Vec<StreamSpec>) -> Self {
        Self(streams)
    }

    pub fn streams(&self) -> &[StreamSpec] {
        &self.0
    }

    /// The stream at `id`, if the table has one.
    pub fn get(&self, id: StreamId) -> Option<&StreamSpec> {
        self.0.get(usize::from(id.0))
    }

    pub fn modality(&self, id: StreamId) -> Option<Modality> {
        self.get(id).map(|s| s.modality)
    }
}

impl StreamId {
    pub async fn write<W: AsyncWrite + Unpin>(self, writer: &mut W) -> Result<(), ProtoError> {
        writer.write_u8(self.0).await?;
        Ok(())
    }

    pub async fn read<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Self, ProtoError> {
        Ok(StreamId(reader.read_u8().await?))
    }
}

/// Messages on the control stream, both directions. Session plane only —
/// deployment-specific traffic does not belong on this stream.
#[derive(Debug, Clone, Encode, Decode)]
pub enum ControlMessage {
    /// Client → server: the connection's first and only message — the
    /// admission handshake. `token` is an Ed25519-signed JWT: identity (`sub`
    /// = the client's instance name), placement (`slot`, and `aud` naming
    /// the server) and the session (`sid`) come from its claims; `jti` makes
    /// the token single-use and `exp` bounds how long it may be presented
    /// (short — it says nothing about how long the session lives). What the
    /// session opens with is not here: its params are the control API's,
    /// staged for the session ahead of the connection. Nothing is read
    /// until the token validates, and a client whose first message is
    /// anything else fails closed; a second `Handshake` on the connection is
    /// a protocol error ([`close::PROTOCOL_ERROR`]).
    Handshake { token: String },
    /// Server → client: token accepted — the connection is placed and the
    /// client may open its other streams: `model_id` names the model it is
    /// talking to, `streams` is that model's sample-stream table, the ids
    /// the client may open a sample stream under and what each carries, and
    /// `action_every_ms` the model's action grid — the spacing of a step's
    /// [`ControlState`]s, and the window each one's mouse delta is spread
    /// over; `decision_every_ms` the decision period, a window of each
    /// stream being `sample_rate × decision_every_ms / 1000` samples; and
    /// `delay_ms` the model's thinking time, a decision's actions starting
    /// that long after its anchor frame's capture; `pacing` the stream
    /// decisions anchor on, whose frames' indices the steps name; and
    /// `devices` the model's output devices, which each state's entries
    /// name by index ([`DeviceSpec`]).
    Ready {
        model_id: String,
        streams: StreamTable,
        action_every_ms: u32,
        decision_every_ms: u32,
        delay_ms: u32,
        pacing: StreamId,
        devices: Vec<DeviceSpec>,
    },
    /// Client → server: what the client has done on the session so far.
    /// Sent every few seconds and before the client closes; the server
    /// keeps the latest.
    Stats(ClientStats),
}

/// The client's account of the session, cumulative since it started
/// feeding it, so a snapshot lost is corrected by the next and the last one
/// is the total. The sample streams are lossy by design; this is where the
/// counts come from.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct ClientStats {
    /// One entry per sample stream the client feeds.
    pub streams: Vec<SampleStreamStats>,
    pub actions: ActionsStats,
}

/// What a client's pump has done on one sample stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode)]
pub struct SampleStreamStats {
    pub id: StreamId,
    /// Samples the server acknowledged, and their framed bytes.
    pub sent: u64,
    pub sent_bytes: u64,
    /// Samples never sent: too many sends were pending.
    pub dropped_pending: u64,
    /// Samples not delivered by their deadline, their stream reset.
    pub late: u64,
    /// Audio samples beyond full scale, clamped on the wire by a 16-bit
    /// codec: the capture ran hotter than the codec can carry.
    pub clipped: u64,
}

/// What became of the steps the client received.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Encode, Decode)]
pub struct ActionsStats {
    pub steps_received: u64,
    /// States realized.
    pub applied: u64,
    /// States, or edges of one, not realized, by why.
    pub dropped: DroppedCounts,
    /// The newest step a state was realized from, by its anchor.
    pub newest_applied_anchor: Option<u64>,
}

/// Actions dropped, by [`DropReason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Encode, Decode)]
pub struct DroppedCounts {
    pub stale: u64,
    pub superseded: u64,
    pub blocked: u64,
    pub failed: u64,
    pub cancelled: u64,
}

impl DroppedCounts {
    pub fn count(&mut self, reason: DropReason) {
        match reason {
            DropReason::Stale => self.stale += 1,
            DropReason::Superseded => self.superseded += 1,
            DropReason::Blocked => self.blocked += 1,
            DropReason::Failed => self.failed += 1,
            DropReason::Cancelled => self.cancelled += 1,
        }
    }

    pub fn total(&self) -> u64 {
        self.stale + self.superseded + self.blocked + self.failed + self.cancelled
    }
}

#[derive(Debug)]
pub enum ProtoError {
    Io(std::io::Error),
    /// Frame length exceeds its stream kind's size cap.
    TooLarge(u32),
    Encode(bincode::error::EncodeError),
    Decode(bincode::error::DecodeError),
    /// A frame carried this many bytes past the message it decodes as: a
    /// peer speaking another shape of the protocol.
    TrailingBytes(usize),
    /// A client-opened uni stream named a sample stream the table does not
    /// have.
    UnknownStream(StreamId),
    /// A sample names a codec its stream does not offer ([`StreamSpec::codecs`]).
    CodecNotOffered {
        id: StreamId,
        codec: Codec,
    },
    /// An encoded video frame decodes to other dimensions than its stream's.
    WrongDimensions {
        id: StreamId,
        expected: (u32, u32),
        got: (u32, u32),
    },
    /// An encoded video frame does not decode as its codec says.
    UndecodableFrame {
        id: StreamId,
        codec: Codec,
        error: String,
    },
    /// A codec offered on a video stream whose geometry it cannot code.
    OddGeometryForCodec {
        id: StreamId,
        codec: Codec,
        width: u32,
        height: u32,
    },
    /// A table offers a video or audio stream no codec, or one of another
    /// modality; the action-feedback stream is offered none.
    BadOffer {
        id: StreamId,
    },
    /// A sample's kind is not what its stream's id carries.
    WrongModality {
        id: StreamId,
        expected: ModalityKind,
        got: ModalityKind,
    },
    /// A video frame's payload is not the size of the frames its stream is
    /// declared to carry (raw RGB8, so width × height × 3 bytes).
    WrongGeometry {
        id: StreamId,
        expected: (u32, u32),
        got_bytes: usize,
    },
    /// An audio chunk is empty, or not a whole number of frames of its
    /// stream's channels.
    RaggedAudio {
        id: StreamId,
        channels: u16,
        got: usize,
    },
}

impl std::fmt::Display for ProtoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtoError::Io(e) => write!(f, "stream io error: {e}"),
            ProtoError::TooLarge(n) => {
                write!(f, "message of {n} bytes exceeds its stream kind's cap")
            }
            ProtoError::Encode(e) => write!(f, "message encode error: {e}"),
            ProtoError::Decode(e) => write!(f, "message decode error: {e}"),
            ProtoError::TrailingBytes(n) => {
                write!(
                    f,
                    "frame carries {n} bytes past its message: another protocol shape"
                )
            }
            ProtoError::UnknownStream(id) => write!(f, "unknown sample stream id {}", id.0),
            ProtoError::CodecNotOffered { id, codec } => {
                write!(f, "sample stream {} is not offered in {codec}", id.0)
            }
            ProtoError::WrongDimensions { id, expected, got } => write!(
                f,
                "sample stream {} carries {}x{} frames, got one of {}x{}",
                id.0, expected.0, expected.1, got.0, got.1
            ),
            ProtoError::UndecodableFrame { id, codec, error } => write!(
                f,
                "sample stream {}: frame does not decode as {codec}: {error}",
                id.0
            ),
            ProtoError::OddGeometryForCodec {
                id,
                codec,
                width,
                height,
            } => write!(
                f,
                "sample stream {}: {codec} offered on a {width}x{height} stream; it takes even dimensions",
                id.0
            ),
            ProtoError::BadOffer { id } => write!(
                f,
                "sample stream {}'s codec offer is not of its modality, or empty where one is needed",
                id.0
            ),
            ProtoError::WrongModality { id, expected, got } => write!(
                f,
                "sample stream {} carries {expected:?}, got a {got:?} sample",
                id.0
            ),
            ProtoError::WrongGeometry {
                id,
                expected,
                got_bytes,
            } => write!(
                f,
                "sample stream {} carries {}x{} RGB8 frames ({} bytes), got {got_bytes} bytes",
                id.0,
                expected.0,
                expected.1,
                expected.0 * expected.1 * 3
            ),
            ProtoError::RaggedAudio { id, channels, got } => write!(
                f,
                "sample stream {} carries {channels}-channel audio, got a chunk of {got} samples",
                id.0
            ),
        }
    }
}

impl std::error::Error for ProtoError {}

impl From<std::io::Error> for ProtoError {
    fn from(e: std::io::Error) -> Self {
        ProtoError::Io(e)
    }
}

/// Write one framed message: 4-byte big-endian length + bincode (standard
/// config), rejected above `cap`.
pub async fn write_framed<W: AsyncWrite + Unpin, T: Encode>(
    writer: &mut W,
    msg: &T,
    cap: u32,
) -> Result<usize, ProtoError> {
    let payload =
        bincode::encode_to_vec(msg, bincode::config::standard()).map_err(ProtoError::Encode)?;
    let len = u32::try_from(payload.len()).map_err(|_| ProtoError::TooLarge(u32::MAX))?;
    if len > cap {
        return Err(ProtoError::TooLarge(len));
    }
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(payload.len())
}

/// Read one framed message. An io error (including EOF mid-frame or before
/// one) means the stream — usually the connection — is gone.
pub async fn read_framed<R: AsyncRead + Unpin, T: bincode::Decode<()>>(
    reader: &mut R,
    cap: u32,
) -> Result<T, ProtoError> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf);
    if len > cap {
        return Err(ProtoError::TooLarge(len));
    }
    // Grow into the payload rather than trusting `len` for the allocation:
    // the length word arrives before any payload byte, so a corrupt or
    // hostile frame must not reserve its claimed size up front.
    let mut payload = Vec::with_capacity((len as usize).min(64 * 1024));
    reader.take(len as u64).read_to_end(&mut payload).await?;
    if payload.len() != len as usize {
        return Err(ProtoError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "stream ended mid-frame",
        )));
    }
    let (msg, used) = bincode::decode_from_slice(&payload, bincode::config::standard())
        .map_err(ProtoError::Decode)?;
    // The whole frame is the message: bytes past it are another message's
    // shape — a peer built from another commit, whose extra fields would
    // otherwise be dropped on the floor and the difference never noticed.
    if used != payload.len() {
        return Err(ProtoError::TrailingBytes(payload.len() - used));
    }
    Ok(msg)
}

/// Write one framed control message.
pub async fn write_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &ControlMessage,
) -> Result<(), ProtoError> {
    write_framed(writer, msg, MAX_CONTROL_MESSAGE_SIZE).await?;
    Ok(())
}

/// Read one framed control message.
pub async fn read_message<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<ControlMessage, ProtoError> {
    read_framed(reader, MAX_CONTROL_MESSAGE_SIZE).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame is its message and nothing more: a handshake of the shape
    /// the protocol used to have — a token and the session's params —
    /// decodes as today's token alone with bytes to spare, and is refused
    /// rather than admitted unconditioned.
    #[tokio::test]
    async fn a_handshake_with_params_after_the_token_is_refused() {
        #[derive(Encode)]
        struct LegacyParams {
            instruction: Option<String>,
        }
        #[derive(Encode)]
        enum LegacyControlMessage {
            Handshake { token: String, params: LegacyParams },
        }
        let mut buf = Vec::new();
        write_framed(
            &mut buf,
            &LegacyControlMessage::Handshake {
                token: "signed.jwt.token".into(),
                params: LegacyParams {
                    instruction: Some("break the glass".into()),
                },
            },
            MAX_CONTROL_MESSAGE_SIZE,
        )
        .await
        .unwrap();
        let mut reader = buf.as_slice();
        assert!(matches!(
            read_message(&mut reader).await,
            Err(ProtoError::TrailingBytes(n)) if n > 0
        ));
    }

    #[tokio::test]
    async fn roundtrip() {
        let mut buf = Vec::new();
        let msg = ControlMessage::Handshake {
            token: "signed.jwt.token".into(),
        };
        write_message(&mut buf, &msg).await.unwrap();
        let streams = StreamTable::new(vec![StreamSpec {
            name: "video".into(),
            modality: Modality::Video {
                width: 4,
                height: 2,
            },
            sample_rate: NonZeroU32::new(10).unwrap(),
            codecs: vec![Codec::Rgb24],
        }]);
        write_message(
            &mut buf,
            &ControlMessage::Ready {
                model_id: "fixture-0".into(),
                streams: streams.clone(),
                action_every_ms: 50,
                decision_every_ms: 100,
                delay_ms: 100,
                pacing: StreamId(0),
                devices: vec![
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
                ],
            },
        )
        .await
        .unwrap();

        let mut reader = buf.as_slice();
        match read_message(&mut reader).await.unwrap() {
            ControlMessage::Handshake { token } => {
                assert_eq!(token, "signed.jwt.token");
            }
            other => panic!("expected Handshake, got {other:?}"),
        }
        match read_message(&mut reader).await.unwrap() {
            ControlMessage::Ready {
                model_id,
                streams: got,
                action_every_ms,
                decision_every_ms,
                delay_ms,
                pacing,
                devices,
            } => {
                assert_eq!(model_id, "fixture-0");
                assert_eq!(
                    (action_every_ms, decision_every_ms, delay_ms, pacing),
                    (50, 100, 100, StreamId(0))
                );
                assert_eq!(got, streams);
                assert_eq!(
                    devices
                        .iter()
                        .map(|d| (d.name.as_str(), d.kind))
                        .collect::<Vec<_>>(),
                    [("keyboard", hid::KEYBOARD), ("mouse", hid::MOUSE)]
                );
                assert_eq!(devices[1].axes, DeviceSpec::MOUSE_AXES);
                assert_eq!(got.modality(StreamId(1)), None);
            }
            other => panic!("expected Ready, got {other:?}"),
        }
        // Reader drained: the next read reports the stream as gone.
        assert!(matches!(
            read_message(&mut reader).await,
            Err(ProtoError::Io(_))
        ));
    }

    #[tokio::test]
    async fn stream_id_is_one_byte() {
        let mut buf = Vec::new();
        StreamId(0).write(&mut buf).await.unwrap();
        StreamId(7).write(&mut buf).await.unwrap();
        let mut reader = buf.as_slice();
        assert_eq!(StreamId::read(&mut reader).await.unwrap(), StreamId(0));
        assert_eq!(StreamId::read(&mut reader).await.unwrap(), StreamId(7));
        assert!(matches!(
            StreamId::read(&mut reader).await,
            Err(ProtoError::Io(_))
        ));
    }

    #[tokio::test]
    async fn rejects_oversized_frame() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(MAX_CONTROL_MESSAGE_SIZE + 1).to_be_bytes());
        assert!(matches!(
            read_message(&mut buf.as_slice()).await,
            Err(ProtoError::TooLarge(_))
        ));
    }

    #[tokio::test]
    async fn a_frame_names_its_codec() {
        let mut buf = Vec::new();
        let sample = Sample::VideoFrame(Frame {
            index: 9,
            timestamp: ClientNs(42),
            codec: Codec::Rgb24,
            data: vec![1, 2, 3],
        });
        write_framed(&mut buf, &sample, MAX_FRAME_MESSAGE_SIZE)
            .await
            .unwrap();
        let read: Sample = read_framed(&mut buf.as_slice(), MAX_FRAME_MESSAGE_SIZE)
            .await
            .unwrap();
        let Sample::VideoFrame(frame) = read else {
            panic!("expected a frame");
        };
        assert_eq!(
            (frame.codec, frame.index, frame.data),
            (Codec::Rgb24, 9, vec![1, 2, 3])
        );
    }

    #[test]
    fn an_offer_is_one_codec_or_more_of_the_streams_modality() {
        let spec = |modality, codecs: Vec<Codec>| StreamSpec {
            name: "s".into(),
            modality,
            sample_rate: NonZeroU32::new(10).unwrap(),
            codecs,
        };
        let video = Modality::Video {
            width: 1,
            height: 1,
        };
        assert!(
            StreamTable::new(vec![spec(video, vec![Codec::Rgb24])])
                .check_offer()
                .is_ok()
        );
        for bad in [spec(video, vec![]), spec(video, vec![Codec::Pcm32])] {
            assert!(matches!(
                StreamTable::new(vec![bad]).check_offer(),
                Err(ProtoError::BadOffer { id: StreamId(0) })
            ));
        }
        let odd = StreamSpec {
            codecs: vec![Codec::H264, Codec::Rgb24],
            ..spec(
                Modality::Video {
                    width: 511,
                    height: 288,
                },
                vec![],
            )
        };
        assert!(matches!(
            StreamTable::new(vec![odd]).check_offer(),
            Err(ProtoError::OddGeometryForCodec {
                id: StreamId(0),
                codec: Codec::H264,
                width: 511,
                ..
            })
        ));
        let even = StreamSpec {
            codecs: vec![Codec::H264],
            ..spec(
                Modality::Video {
                    width: 512,
                    height: 288,
                },
                vec![],
            )
        };
        assert!(StreamTable::new(vec![even]).check_offer().is_ok());
        assert_eq!("av1".parse::<Codec>().ok(), None);
        assert_eq!("h264".parse::<Codec>(), Ok(Codec::H264));
        assert_eq!(Codec::H264.modality(), ModalityKind::Video);
        assert_eq!("pcm16".parse::<Codec>(), Ok(Codec::Pcm16));
        assert_eq!(Codec::Pcm16.modality(), ModalityKind::Audio);
    }
}

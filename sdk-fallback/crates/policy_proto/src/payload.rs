//! Payload types of the sample and actions planes: what the client-opened
//! sample streams and the server-opened actions lanes carry (see the
//! crate-level stream conventions).

use crate::ClientNs;
use crate::Codec;
use crate::hid;
use bincode::{Decode, Encode};

/// One frame of a video stream. Its geometry is the stream's, declared once
/// in the [`crate::StreamTable`] as the stream's [`crate::Modality::Video`],
/// not the frame's to say: `data` is raw RGB8 of exactly that size, and a
/// payload of any other length is refused by name
/// ([`crate::ProtoError::WrongGeometry`]).
///
/// A client captures on the stream's grid, one frame per tick, and numbers
/// each frame by its tick, with a gap for every tick it missed: `index` is
/// the frame's position, and the server reads a decision's window as the
/// `f` indices up to its anchor's, whatever the stamps say. The stamp is
/// the tick's instant on the client's clock, for the anchor's time and
/// the audio window that ends there.
///
/// A stale frame can be abandoned by resetting its stream. A session
/// boundary needs no message: a session is its
/// connection, named in the auth handshake (the token's `sid`) and
/// finalized when the connection closes.
#[derive(Debug, Clone, Encode, Decode)]
pub struct Frame {
    /// The frame's position: the tick of the client's grid it was captured
    /// for, numbered from the session's first, with a gap for every tick
    /// missed. A decision's window is a run of these, so a client that
    /// counts captures instead places every frame after a missed tick a
    /// position stale. Also the server's `game_frame_index`.
    pub index: u64,
    /// Capture time, on the client's clock.
    pub timestamp: ClientNs,
    /// How `data` holds the pixels: one of the codecs the stream offers.
    pub codec: Codec,
    pub data: Vec<u8>,
}

/// A run of an audio stream's samples as the machine captured them,
/// interleaved by channel in the stream's [`crate::Modality::Audio`]
/// format. Placed by `timestamp`, its first sample's capture time on the
/// client's clock — the same clock the frames are stamped on — and by count
/// from there: consecutive captures abut unless the machine lost audio
/// between them, and the server hears a lost or dropped chunk as the gap the
/// stamps show. Captures are small against the decision period — tens of
/// milliseconds — so the audio up to a decision's instant is in hand soon
/// after it. `index` is the capture's count, for bookkeeping, like a
/// [`Frame`]'s.
#[derive(Debug, Clone)]
pub struct AudioChunk {
    pub index: u64,
    pub timestamp: ClientNs,
    /// How `samples` went, or go, over the wire: one of the codecs the
    /// stream offers. In memory they are `f32` whatever the codec; the
    /// codec is the stream's to set on sending, and the receiver's to check
    /// against its offer.
    pub codec: Codec,
    pub samples: Vec<f32>,
}

/// Full scale of a 16-bit sample.
const PCM16_SCALE: f32 = 32767.0;

impl Encode for AudioChunk {
    fn encode<E: bincode::enc::Encoder>(
        &self,
        encoder: &mut E,
    ) -> Result<(), bincode::error::EncodeError> {
        self.index.encode(encoder)?;
        self.timestamp.encode(encoder)?;
        self.codec.encode(encoder)?;
        match self.codec {
            // Two bytes a sample, little-endian: as bytes, since bincode
            // would varint each integer to three.
            Codec::Pcm16 => {
                let quantised: Vec<u8> = self
                    .samples
                    .iter()
                    .flat_map(|&s| {
                        ((s.clamp(-1.0, 1.0) * PCM16_SCALE).round() as i16).to_le_bytes()
                    })
                    .collect();
                quantised.encode(encoder)
            }
            _ => self.samples.encode(encoder),
        }
    }
}

impl<Context> Decode<Context> for AudioChunk {
    fn decode<D: bincode::de::Decoder<Context = Context>>(
        decoder: &mut D,
    ) -> Result<Self, bincode::error::DecodeError> {
        let index = u64::decode(decoder)?;
        let timestamp = ClientNs::decode(decoder)?;
        let codec = Codec::decode(decoder)?;
        let samples = match codec {
            Codec::Pcm16 => {
                let bytes = Vec::<u8>::decode(decoder)?;
                if !bytes.len().is_multiple_of(2) {
                    return Err(bincode::error::DecodeError::OtherString(
                        "pcm16 audio of an odd byte count".into(),
                    ));
                }
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&b| f32::from(i16::from_le_bytes(b)) / PCM16_SCALE)
                    .collect()
            }
            _ => Vec::<f32>::decode(decoder)?,
        };
        Ok(Self {
            index,
            timestamp,
            codec,
            samples,
        })
    }
}

bincode::impl_borrow_decode!(AudioChunk);

/// A decision's actions, and its word on the window it read. The window
/// is fixed in the client's numbering: `anchor` is its last frame, `f`
/// frames from `anchor − f + 1`, `f` the frames a decision holds, and
/// `slack` says, per stream, how long before the window's intended tick
/// its last sample had arrived. The step's first state is due at
/// `anchor_at` plus the model's delay (`Ready::delay_ms`), both the
/// client's own.
#[derive(Debug, Clone, Encode, Decode, serde::Serialize)]
pub struct ActionsMsg {
    /// The step's control states, by ascending `offset_ms`.
    pub states: Vec<ControlState>,
    /// The anchor's index: the last of the window's positions, naming the
    /// window this step read; the client names it on each action it reports
    /// applied.
    pub anchor: u64,
    /// The anchor's stamp, on the client's clock: when the frame the
    /// decision anchored on was captured — or, that frame not having
    /// arrived, where the newest before it puts it. What the step's start
    /// is placed from, without the client keeping a ledger of its ticks.
    pub anchor_at: ClientNs,
    /// Per stream, in the table's order: how long before the window's
    /// intended tick its last sample had arrived — the anchor frame, the
    /// chunk reaching the anchor — in nanoseconds, clamped to a decision
    /// period either way. Negative, it had not: how long after the tick
    /// it arrived, when it did while the step ran; else, for the anchor
    /// frame, how long after it was due, from the newest frame before it
    /// and the stream's rate, or zero when nothing before it had arrived
    /// either. `None` for audio nothing of which reached the anchor nor
    /// arrived since — a silent game sends none — when the decision waited for it
    /// (lockstep), and for the action-feedback stream, which has no last
    /// sample.
    pub slack: Vec<Option<i32>>,
}

/// One control snapshot: what the policy wants held and moved at
/// `offset_ms` from its chunk's start, per device, in the order of the
/// session's device table (`Ready::devices`): one entry per device, empty
/// for a device the state asks nothing of. The buttons say what is held,
/// not what changed: idempotent, so a state applied late or twice asks for
/// the same thing. The axes are the frame's deltas, to apply once.
#[derive(Debug, Clone, PartialEq, Encode, Decode, serde::Serialize)]
pub struct ControlState {
    pub offset_ms: u32,
    pub devices: Vec<DeviceState>,
}

/// One device's part of a state, in HID extended usages ([`crate::hid`]).
/// `buttons` is everything held at the tick, keys and mouse buttons alike:
/// levels, so an absent one is released. `axes` is every axis the device
/// declared (`DeviceSpec::axes`), in that order, each the frame's delta
/// in the axis's units: the mouse's [`crate::hid::MOUSE_X`]/[`MOUSE_Y`](crate::hid::MOUSE_Y)
/// in counts and [`WHEEL`](crate::hid::WHEEL)/[`AC_PAN`](crate::hid::AC_PAN)
/// in notches, + up and right.
#[derive(Debug, Clone, Default, PartialEq, Encode, Decode, serde::Serialize)]
pub struct DeviceState {
    pub buttons: Vec<u32>,
    pub axes: Vec<f32>,
}

impl DeviceState {
    pub fn is_empty(&self) -> bool {
        self.buttons.is_empty() && self.axes.is_empty()
    }
}

/// One device of a session, as `Ready` lists them: the index in the table
/// is how states name it. `kind` is its HID application usage
/// ([`crate::hid::KEYBOARD`], [`MOUSE`](crate::hid::MOUSE)): what a receiver
/// picks a sink by. `axes` are its axes' usages, in the order a state's
/// deltas come: every state carries every one of them.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode, serde::Serialize)]
pub struct DeviceSpec {
    pub name: String,
    pub kind: u32,
    pub axes: Vec<u32>,
}

impl DeviceSpec {
    /// The mouse's axes, in the order a keyboard-and-mouse model emits
    /// them: X, Y, the wheel, AC Pan.
    pub const MOUSE_AXES: [u32; 4] = [hid::MOUSE_X, hid::MOUSE_Y, hid::WHEEL, hid::AC_PAN];
}

/// Why the client dropped a state, or an edge of one. Counted in the
/// client's [`crate::ActionsStats`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode)]
pub enum DropReason {
    /// The state's window had passed when its chunk arrived.
    Stale,
    /// A newer step's chunk overwrote it, or was already scheduled when
    /// its chunk arrived.
    Superseded,
    /// A key or wheel scroll the client refuses to inject (an OS hotkey, a
    /// caller's filter), or a key it cannot inject on its platform.
    Blocked,
    /// Injection failed, or an earlier edge of the state failed.
    Failed,
    /// The client tore down before the state's time came.
    Cancelled,
}

/// One sample of one stream, the framed payload of a client-opened uni
/// stream (after its [`crate::StreamId`]; then FIN — see the crate-level
/// stream conventions). The variant is the sample's kind, on the wire so the
/// server can check it against what the stream's id is declared to carry.
#[derive(Debug, Clone, Encode, Decode)]
pub enum Sample {
    /// A frame of a video stream ([`crate::Modality::Video`]).
    VideoFrame(Frame),
    /// One period of an audio stream ([`crate::Modality::Audio`]).
    Audio(AudioChunk),
}

impl Sample {
    pub fn kind(&self) -> crate::ModalityKind {
        match self {
            Sample::VideoFrame(_) => crate::ModalityKind::Video,
            Sample::Audio(_) => crate::ModalityKind::Audio,
        }
    }
}

#[cfg(test)]
mod audio_chunk_tests {
    use super::*;

    fn roundtrip(chunk: &AudioChunk) -> (usize, AudioChunk) {
        let config = bincode::config::standard();
        let bytes = bincode::encode_to_vec(chunk, config).unwrap();
        let (back, _): (AudioChunk, usize) = bincode::decode_from_slice(&bytes, config).unwrap();
        (bytes.len(), back)
    }

    #[test]
    fn pcm16_rides_the_wire_in_half_the_bytes_and_comes_back_within_a_step() {
        let samples: Vec<f32> = (0..1000)
            .map(|i| ((i as f32) / 100.0).sin() * 0.9)
            .collect();
        let chunk = |codec| AudioChunk {
            index: 3,
            timestamp: ClientNs(1_000),
            codec,
            samples: samples.clone(),
        };
        let (wide, back32) = roundtrip(&chunk(Codec::Pcm32));
        let (narrow, back16) = roundtrip(&chunk(Codec::Pcm16));
        assert_eq!(back32.samples, samples);
        assert!(narrow * 2 <= wide + 16, "{narrow} vs {wide}");
        assert_eq!(
            (back16.index, back16.timestamp, back16.codec),
            (3, ClientNs(1_000), Codec::Pcm16)
        );
        assert_eq!(back16.samples.len(), samples.len());
        let step = 1.0 / PCM16_SCALE;
        assert!(
            back16
                .samples
                .iter()
                .zip(&samples)
                .all(|(a, b)| (a - b).abs() <= step),
            "a sample moved more than a step"
        );
        // Full scale survives, and beyond it clamps.
        let loud = AudioChunk {
            samples: vec![1.0, -1.0, 7.0, -7.0],
            ..chunk(Codec::Pcm16)
        };
        assert_eq!(roundtrip(&loud).1.samples, vec![1.0, -1.0, 1.0, -1.0]);
    }
}

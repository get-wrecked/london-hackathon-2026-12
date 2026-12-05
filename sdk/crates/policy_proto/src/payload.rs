//! The samples as the server holds them once a [`crate::Packet`] is
//! decoded, and the actions plane's message, what the server's
//! datagrams carry (see the crate-level stream conventions).

use crate::Codec;
use crate::hid;
use bincode::{Decode, Encode};
use bytes::Bytes;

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
#[derive(Debug, Clone)]
pub struct Frame {
    /// The frame's position: the tick of the client's grid it was captured
    /// for, numbered from the session's first, with a gap for every tick
    /// missed. A decision's window is a run of these, so a client that
    /// counts captures instead places every frame after a missed tick a
    /// position stale. Also the server's `game_frame_index`.
    pub index: u64,
    /// Capture time, on the client's clock, in nanoseconds since the Unix
    /// epoch ([`crate::ns_since_epoch`]).
    pub timestamp: i64,
    /// How `data` holds the pixels: one of the codecs the stream offers.
    pub codec: Codec,
    pub data: Bytes,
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
    pub timestamp: i64,
    /// How `samples` went, or go, over the wire: one of the codecs the
    /// stream offers. In memory they are `f32` whatever the codec; the
    /// codec is the stream's to set on sending, and the receiver's to check
    /// against its offer.
    pub codec: Codec,
    pub samples: Vec<f32>,
}

/// Full scale of a 16-bit sample.
const PCM16_SCALE: f32 = 32767.0;

/// `samples` as the bytes `codec` sends them, a packet's payload:
/// little-endian `f32` for [`Codec::Pcm32`]; little-endian `i16` for
/// [`Codec::Pcm16`], what is beyond full scale clamped. Empty for a codec
/// of another modality.
pub fn pcm_bytes(codec: Codec, samples: &[f32]) -> Vec<u8> {
    match codec {
        Codec::Pcm32 => samples.iter().flat_map(|s| s.to_le_bytes()).collect(),
        Codec::Pcm16 => samples
            .iter()
            .flat_map(|&s| ((s.clamp(-1.0, 1.0) * PCM16_SCALE).round() as i16).to_le_bytes())
            .collect(),
        Codec::Rgb24 | Codec::H264 => Vec::new(),
    }
}

/// [`pcm_bytes`] back: a payload's samples as `f32`, whatever the codec;
/// `None` when the codec is not audio or the bytes are not whole samples.
pub fn pcm_samples(codec: Codec, bytes: &[u8]) -> Option<Vec<f32>> {
    match codec {
        Codec::Pcm32 => {
            let (samples, rest) = bytes.as_chunks::<4>();
            rest.is_empty()
                .then(|| samples.iter().map(|b| f32::from_le_bytes(*b)).collect())
        }
        Codec::Pcm16 => {
            let (samples, rest) = bytes.as_chunks::<2>();
            rest.is_empty().then(|| {
                samples
                    .iter()
                    .map(|b| f32::from(i16::from_le_bytes(*b)) / PCM16_SCALE)
                    .collect()
            })
        }
        Codec::Rgb24 | Codec::H264 => None,
    }
}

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
    pub anchor_at: i64,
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

    /// The table's names are the devices' own ([`crate::check_names`]).
    /// What the server checks of the table it builds, and the client of
    /// the one it is told.
    pub fn check_table(devices: &[DeviceSpec]) -> Result<(), crate::ProtoError> {
        crate::check_names(devices.iter().map(|d| d.name.as_str()))
    }
}

/// One sample of one stream as the server holds it, decoded from its
/// [`crate::Packet`]: the variant is the sample's modality, the header's
/// codec's.
#[derive(Debug, Clone)]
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
mod pcm_tests {
    use super::*;

    #[test]
    fn pcm32_round_trips_exactly() {
        let samples = [0.0, 0.5, -0.25, 1.5];
        let bytes = pcm_bytes(Codec::Pcm32, &samples);
        assert_eq!(bytes.len(), 16);
        assert_eq!(pcm_samples(Codec::Pcm32, &bytes).unwrap(), samples);
    }

    #[test]
    fn pcm16_rides_the_wire_in_half_the_bytes_and_comes_back_within_a_step() {
        let samples: Vec<f32> = (0..1000)
            .map(|i| ((i as f32) / 100.0).sin() * 0.9)
            .collect();
        let wide = pcm_bytes(Codec::Pcm32, &samples);
        let narrow = pcm_bytes(Codec::Pcm16, &samples);
        assert_eq!(narrow.len() * 2, wide.len());
        let back = pcm_samples(Codec::Pcm16, &narrow).unwrap();
        assert_eq!(back.len(), samples.len());
        let step = 1.0 / PCM16_SCALE;
        assert!(
            back.iter()
                .zip(&samples)
                .all(|(a, b)| (a - b).abs() <= step),
            "a sample moved more than a step"
        );
        // Full scale survives, and beyond it clamps.
        let loud = pcm_bytes(Codec::Pcm16, &[1.0, -1.0, 7.0, -7.0]);
        assert_eq!(
            pcm_samples(Codec::Pcm16, &loud).unwrap(),
            vec![1.0, -1.0, 1.0, -1.0]
        );
    }

    #[test]
    fn a_partial_sample_or_a_video_codec_is_no_audio() {
        assert_eq!(pcm_samples(Codec::Pcm16, &[0, 0, 0]), None);
        assert_eq!(pcm_samples(Codec::Pcm32, &[0; 6]), None);
        assert_eq!(pcm_samples(Codec::H264, &[0; 4]), None);
        assert_eq!(pcm_samples(Codec::Pcm16, &[]), Some(Vec::new()));
        assert!(pcm_bytes(Codec::Rgb24, &[1.0]).is_empty());
    }
}

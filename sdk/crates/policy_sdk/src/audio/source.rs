//! The audio side of the capture boundary: what the audio task drains. An
//! [`AudioSource`] hands over one packet at a time, as the device
//! delivered it; the timeline, numbering, the codec and the wire stay on
//! the SDK's side.

use std::time::Duration;

/// The stream's format (`Modality::Audio` and its `sample_rate`): the
/// backend delivers it, the OS converting where it must. Fixed for a
/// session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

/// One packet, its samples at the start of the buffer [`AudioSource::next`]
/// filled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioPacket {
    /// The source's count of packets produced, those it dropped included:
    /// a gap without a `discontinuity` is a packet lost on the way.
    pub seq: u64,
    /// When the first sample was captured, on the capture clock
    /// (`crate::clock::now_ns`), as raw as the backend has it. The
    /// timeline fits these; a backend does not. The session puts it on
    /// its clock as it takes the packet.
    pub at_ns: i64,
    /// Samples were lost before this packet (a flagged drop, an overflow,
    /// a rebuilt stream). Only the backend can tell that from silence.
    pub discontinuity: bool,
    /// How many interleaved samples were filled: whole frames.
    pub samples: usize,
}

/// Why [`AudioSource::next`] yielded no packet.
#[derive(Debug)]
pub enum NextError {
    /// Nothing came within the wait.
    Empty,
    /// The source has ended, saying why.
    Closed(anyhow::Error),
}

/// What the audio task drains, on a thread of its own. Unlike
/// [`crate::video::VideoSource::grab`], `next` waits: audio is streamed,
/// each packet delivered once, in order, at the device's own period. A
/// source knows nothing of the stream's timeline or codec.
pub trait AudioSource: Send {
    /// The format the source's samples are in: checked against the
    /// stream's when the session starts.
    fn format(&self) -> AudioFormat;

    /// The next packet, its samples at the start of `out`: interleaved
    /// `f32` in the stream's format, whole frames, as many as the packet
    /// says, at most `out.len()`; the SDK's buffer holds [`super::depth`]
    /// samples. Must return within `wait`, with [`NextError::Empty`] when
    /// nothing came.
    fn next(&mut self, wait: Duration, out: &mut [f32]) -> Result<AudioPacket, NextError>;
}

impl AudioSource for Box<dyn AudioSource> {
    fn format(&self) -> AudioFormat {
        (**self).format()
    }

    fn next(&mut self, wait: Duration, out: &mut [f32]) -> Result<AudioPacket, NextError> {
        (**self).next(wait, out)
    }
}

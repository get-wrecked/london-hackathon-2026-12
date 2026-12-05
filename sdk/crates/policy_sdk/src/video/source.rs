//! The video side of the capture boundary: what a backend hands the frame
//! source. A [`VideoSource`] is grabbed at each tick; pacing, numbering,
//! the lead, encoding and the wire stay on the SDK's side.

use std::sync::{Arc, Mutex};

use bytes::Bytes;

/// The stream's video format (`Modality::Video`): its size, the pixels
/// being RGB8. Fixed for a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
}

/// One picture at the stream's format: tightly packed RGB8,
/// `width × height × 3` bytes, what every video codec on the wire starts
/// from. Cheap to clone: `data` is refcounted, so re-sampling an unchanged
/// screen costs nothing. A backend's own diagnostics (stage timings) are
/// its stats, not the frame's.
#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub data: Bytes,
    /// When the content is true as of, on the capture clock
    /// (`crate::clock::now_ns`): the compositor's or engine's present
    /// where the backend has it, else the instant the read began — then
    /// an upper bound, by up to one refresh. The frame's age at its tick,
    /// for the hooks; never the stamp the frame goes out with, which is
    /// the tick's. The session puts it on its clock as it takes the frame.
    pub at_ns: i64,
}

impl VideoFrame {
    pub fn format(&self) -> VideoFormat {
        VideoFormat {
            width: self.width,
            height: self.height,
        }
    }
}

/// Why a grab yielded nothing. The frame source's failure budget reads the
/// kind.
#[derive(Debug)]
pub enum GrabError {
    /// A failed attempt on a live backend; enough of them in a row end the
    /// source.
    Failed(anyhow::Error),
    /// Nothing to read yet (nothing sent, a window not open): not an
    /// attempt, and the budget's clock stops.
    Unavailable(String),
    /// The backend cannot continue; the host must reopen it.
    Fatal(anyhow::Error),
}

/// What the frame source samples at each tick: the picture now, without
/// waiting — made on demand, or the newest the backend keeps; asked faster
/// than the screen changes, it repeats. A source is made for one format,
/// the stream's, and scales to it as it reads; a frame in any other format
/// counts as a failed grab. A backend knows nothing of ticks, numbers or
/// the lead.
pub trait VideoSource: Send {
    /// The format the source's pictures are in: checked against the
    /// stream's when the session starts.
    fn format(&self) -> VideoFormat;

    /// The picture now, read on the session's thread for it: a read blocks
    /// for the picture, at most the source's own bound.
    fn grab(&mut self) -> Result<VideoFrame, GrabError>;
}

impl VideoSource for Box<dyn VideoSource> {
    fn format(&self) -> VideoFormat {
        (**self).format()
    }

    fn grab(&mut self) -> Result<VideoFrame, GrabError> {
        (**self).grab()
    }
}

/// The newest picture a host hands over, from any thread, for the session
/// to sample at its ticks: the pushed source for an engine's render
/// callback and the C API. Every clone is the same slot.
#[derive(Clone)]
pub struct LatestFrame {
    format: VideoFormat,
    slot: Arc<Mutex<Option<VideoFrame>>>,
}

impl LatestFrame {
    /// A slot for pictures in `format`, the stream's.
    pub fn new(format: VideoFormat) -> Self {
        Self {
            format,
            slot: Arc::default(),
        }
    }

    /// `frame` is the newest.
    pub fn set(&self, frame: VideoFrame) {
        *self.slot.lock().unwrap() = Some(frame);
    }

    /// The newest, if any was pushed.
    pub fn latest(&self) -> Option<VideoFrame> {
        self.slot.lock().unwrap().clone()
    }
}

impl VideoSource for LatestFrame {
    fn format(&self) -> VideoFormat {
        self.format
    }

    fn grab(&mut self) -> Result<VideoFrame, GrabError> {
        self.latest()
            .ok_or_else(|| GrabError::Unavailable("nothing pushed yet".into()))
    }
}

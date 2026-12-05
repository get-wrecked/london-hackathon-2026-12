//! Video, pushed: the host hands the newest picture whenever it has one,
//! and the session's tick samples whichever is newest then. Every push
//! copies, rows packed.

use std::ffi::c_char;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use policy_sdk::video::{GrabError, LatestFrame, VideoFormat, VideoFrame, VideoSource};

use crate::{SDK_CLOSED, SDK_INVALID, SDK_OK, sdk_connection, string_in};

/// One RGB8 picture in the host's memory: `len` bytes at `data`, `stride`
/// bytes per row (rows may be padded; the copy packs them), `at` when it
/// was true as of — the present, or the moment the read began — as the
/// platform's monotonic clock reads, in its own unit:
/// `QueryPerformanceCounter` ticks on Windows (what DXGI's present
/// statistics report and `FPlatformTime::Cycles64` reads),
/// `clock_gettime(CLOCK_MONOTONIC)` nanoseconds on Linux,
/// `mach_absolute_time` ticks on macOS.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct sdk_video_frame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub data: *const u8,
    pub len: usize,
    pub at: i64,
}

/// `f` copied, its rows packed, stamped `at_ns` on the client's clock;
/// `None` when its layout is inconsistent.
///
/// # Safety
/// `f.data` must be null or point to `f.len` readable bytes.
unsafe fn copy_frame(f: &sdk_video_frame, at_ns: i64) -> Option<VideoFrame> {
    let (row, rows, stride) = (f.width as usize * 3, f.height as usize, f.stride as usize);
    let need = match rows {
        0 => 0,
        rows => stride.checked_mul(rows - 1)?.checked_add(row)?,
    };
    if f.data.is_null() || stride < row || f.len < need || row == 0 {
        return None;
    }
    let data = unsafe { std::slice::from_raw_parts(f.data, f.len) };
    let mut packed = Vec::with_capacity(row * rows);
    for r in data.chunks(stride).take(rows) {
        packed.extend_from_slice(&r[..row]);
    }
    Some(VideoFrame {
        width: f.width,
        height: f.height,
        data: packed.into(),
        at_ns,
    })
}

/// The slot a pushed source and the session's task share.
struct Slot {
    format: VideoFormat,
    latest: LatestFrame,
    /// The host freed its side: the source has ended.
    freed: AtomicBool,
    /// The session's side is gone: nothing samples what is pushed.
    closed: AtomicBool,
}

/// A pushed video source's host side: what `sdk_video_push` fills.
pub struct sdk_video_source {
    slot: Arc<Slot>,
}

/// The session's side: each grab is the newest pushed picture.
struct Pushed(Arc<Slot>);

impl Drop for Pushed {
    fn drop(&mut self) {
        self.0.closed.store(true, Ordering::Release);
    }
}

impl VideoSource for Pushed {
    fn format(&self) -> VideoFormat {
        self.0.format
    }

    fn grab(&mut self) -> Result<VideoFrame, GrabError> {
        if self.0.freed.load(Ordering::Acquire) {
            return Err(GrabError::Fatal(anyhow::anyhow!(
                "the host freed the video source"
            )));
        }
        self.0.latest.clone().grab()
    }
}

/// Feed the video stream named `stream` by pushing: `*out` is the source
/// to push to, freed with `sdk_video_source_free` once the session is
/// over, or was never started. The session samples it once it is
/// started, in the first codec the server takes the stream in that the
/// library encodes; a stream it cannot encode for is refused at the
/// start. `SDK_INVALID`, `*out` unwritten, for a null pointer, a name
/// that is not UTF-8, an unknown stream, or one that is not video.
///
/// # Safety
/// `connection` must come from `sdk_connect`; `stream` must be
/// NUL-terminated; `out` must point to writable storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_set_video_source(
    connection: *mut sdk_connection,
    stream: *const c_char,
    out: *mut *mut sdk_video_source,
) -> i32 {
    let (Some(c), Some(name)) = (unsafe { connection.as_mut() }, unsafe { string_in(stream) })
    else {
        return SDK_INVALID;
    };
    if out.is_null() {
        return SDK_INVALID;
    }
    let Some((_, spec)) = c.spec().streams.named(name) else {
        return SDK_INVALID;
    };
    let policy_proto::Modality::Video { width, height } = spec.modality else {
        return SDK_INVALID;
    };
    let format = VideoFormat { width, height };
    let slot = Arc::new(Slot {
        format,
        latest: LatestFrame::new(format),
        freed: AtomicBool::new(false),
        closed: AtomicBool::new(false),
    });
    let pushed = Pushed(Arc::clone(&slot));
    // No codec choice in the C API yet: the session picks.
    c.bind(|builder| builder.stream(name, policy_sdk::Video::new(pushed)));
    unsafe { *out = Box::into_raw(Box::new(sdk_video_source { slot })) };
    SDK_OK
}

/// The newest picture, copied: what the next tick samples. It must be in
/// the stream's format. `SDK_INVALID` for a null pointer, another format
/// or a stride under a row; `SDK_CLOSED` once the session is over.
///
/// # Safety
/// `src` must come from `sdk_set_video_source`; `frame->data` must point
/// to `frame->len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_video_push(
    src: *mut sdk_video_source,
    frame: *const sdk_video_frame,
) -> i32 {
    let (Some(src), Some(f)) = (unsafe { src.as_ref() }, unsafe { frame.as_ref() }) else {
        return SDK_INVALID;
    };
    if src.slot.closed.load(Ordering::Acquire) {
        return SDK_CLOSED;
    }
    // Checked before the copy, so a frame in the wrong format costs nothing.
    if (VideoFormat {
        width: f.width,
        height: f.height,
    }) != src.slot.format
    {
        return SDK_INVALID;
    }
    let at_ns = policy_sdk::clock::ns_of(f.at);
    let Some(frame) = (unsafe { copy_frame(f, at_ns) }) else {
        return SDK_INVALID;
    };
    src.slot.latest.set(frame);
    SDK_OK
}

/// Free the host's side. Done while the session stands, this ends the
/// source, and the session with it.
///
/// # Safety
/// `src` must come from `sdk_set_video_source` and not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_video_source_free(src: *mut sdk_video_source) {
    if src.is_null() {
        return;
    }
    let src = unsafe { Box::from_raw(src) };
    src.slot.freed.store(true, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padded_rows_are_packed() {
        // 2×2 RGB8 with 8-byte rows: two bytes of padding per row.
        let data: Vec<u8> = (0..16).collect();
        let f = sdk_video_frame {
            width: 2,
            height: 2,
            stride: 8,
            data: data.as_ptr(),
            len: data.len(),
            at: 7,
        };
        let frame = unsafe { copy_frame(&f, 7) }.unwrap();
        assert_eq!(&frame.data[..], &[0, 1, 2, 3, 4, 5, 8, 9, 10, 11, 12, 13]);
        assert_eq!(frame.at_ns, 7);
    }

    #[test]
    fn an_inconsistent_layout_is_refused() {
        let data = [0u8; 12];
        let frame = |stride, len| sdk_video_frame {
            width: 2,
            height: 2,
            stride,
            data: data.as_ptr(),
            len,
            at: 0,
        };
        assert!(unsafe { copy_frame(&frame(6, 12), 0) }.is_some());
        assert!(
            unsafe { copy_frame(&frame(5, 12), 0) }.is_none(),
            "stride under a row"
        );
        assert!(unsafe { copy_frame(&frame(6, 11), 0) }.is_none(), "short");
    }
}

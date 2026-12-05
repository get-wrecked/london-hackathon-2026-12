//! Audio, pushed: each packet the host's device delivers, as soon as it
//! has, into the SDK's ring, which the session's audio thread drains.
//! Never blocks, never allocates: safe from a real-time callback. A ring
//! with no room drops the packet and counts it, so the session hears the
//! loss.

use std::ffi::c_char;

use policy_sdk::audio::{AudioFormat, PushError, RingFeed, ring};

use crate::{SDK_CLOSED, SDK_DROPPED, SDK_INVALID, SDK_OK, sdk_connection, string_in};

/// One packet in the host's memory: `frames` frames of interleaved f32 in
/// the stream's format at `samples`; `at` the first sample's capture
/// time, as raw as the device gives it, as the platform's monotonic clock
/// reads (see `sdk_video_frame`; a WASAPI position is in 100 ns units,
/// not ticks: `ticks = position * frequency / 10000000`, in 128-bit arithmetic, as the
/// product overflows 64 bits two days after boot); `discontinuity`
/// when the device lost samples before this packet.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct sdk_audio_packet {
    pub samples: *const f32,
    pub frames: u32,
    pub at: i64,
    pub discontinuity: bool,
}

/// A pushed audio source's host side: what `sdk_audio_push` fills, from
/// one thread at a time.
pub struct sdk_audio_source {
    feed: RingFeed,
    channels: u16,
}

/// Feed the audio stream named `stream` by pushing: `*out` is the source
/// to push to, freed with `sdk_audio_source_free` once the session is
/// over, or was never started. The session drains it once it is
/// started. `SDK_INVALID`, `*out` unwritten, for a null pointer, a name
/// that is not UTF-8, an unknown stream, or one that is not audio.
///
/// # Safety
/// `connection` must come from `sdk_connect`; `stream` must be
/// NUL-terminated; `out` must point to writable storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_set_audio_source(
    connection: *mut sdk_connection,
    stream: *const c_char,
    out: *mut *mut sdk_audio_source,
) -> i32 {
    let (Some(c), Some(name)) = (unsafe { connection.as_mut() }, unsafe { string_in(stream) })
    else {
        return SDK_INVALID;
    };
    if out.is_null() {
        return SDK_INVALID;
    }
    let Some((sample_rate, channels)) =
        c.spec()
            .streams
            .named(name)
            .and_then(|(_, spec)| match spec.modality {
                policy_proto::Modality::Audio { channels } => {
                    Some((spec.sample_rate.get(), channels))
                }
                _ => None,
            })
    else {
        return SDK_INVALID;
    };
    let (source, feed) = ring(AudioFormat {
        sample_rate,
        channels,
    });
    c.bind(|builder| builder.stream(name, policy_sdk::Audio::new(source)));
    unsafe { *out = Box::into_raw(Box::new(sdk_audio_source { feed, channels })) };
    SDK_OK
}

/// The next packet, copied into the ring. Never blocks. `SDK_DROPPED`
/// when the ring has no room: the packet still counts, so the session
/// hears a gap; `SDK_CLOSED` once the session is over; `SDK_INVALID` for
/// a null pointer, or samples that are null with frames to read.
///
/// # Safety
/// `src` must come from `sdk_set_audio_source` and be pushed to from one
/// thread at a time; `packet->samples` must point to `packet->frames ×
/// channels` readable floats.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_audio_push(
    src: *mut sdk_audio_source,
    packet: *const sdk_audio_packet,
) -> i32 {
    let (Some(src), Some(p)) = (unsafe { src.as_mut() }, unsafe { packet.as_ref() }) else {
        return SDK_INVALID;
    };
    if p.samples.is_null() && p.frames > 0 {
        return SDK_INVALID;
    }
    let at_ns = policy_sdk::clock::ns_of(p.at);
    let n = p.frames as usize * usize::from(src.channels);
    let samples: &[f32] = match n {
        0 => &[],
        n => unsafe { std::slice::from_raw_parts(p.samples, n) },
    };
    match src
        .feed
        .push(at_ns, p.discontinuity, bytemuck::cast_slice(samples))
    {
        Ok(()) => SDK_OK,
        Err(PushError::Full) => SDK_DROPPED,
        Err(PushError::Closed) => SDK_CLOSED,
    }
}

/// Free the host's side. Done while the session stands, this ends the
/// source, and the session with it.
///
/// # Safety
/// `src` must come from `sdk_set_audio_source` and not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_audio_source_free(src: *mut sdk_audio_source) {
    if !src.is_null() {
        drop(unsafe { Box::from_raw(src) });
    }
}

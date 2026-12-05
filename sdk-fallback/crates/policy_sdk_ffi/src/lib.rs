//! The policy SDK's C ABI: [`policy_sdk::Session`] behind a handle, its
//! sources fed by pushing, its sink a vtable. The library owns one tokio
//! runtime, started on first use; the host's threads connect, push and
//! join, and the session's tasks run on the runtime. Everything that
//! crosses is copied before the call returns; every stamp is a reading
//! of the platform's own monotonic clock (see `sdk_video_frame`). The
//! header is `include/policy_sdk.h`.

#![allow(non_camel_case_types)]

use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::{Arc, Mutex, OnceLock};

use policy_sdk::{CloseReason, ConnectOptions, Session, Target};

mod actions;
mod audio;
mod video;

pub use actions::{sdk_action, sdk_action_kind, sdk_actions_sink};

/// Done.
pub const SDK_OK: i32 = 0;
/// Not taken, by design: too many audio packets were pending.
pub const SDK_DROPPED: i32 = 1;
/// The session is over, or the source was freed.
pub const SDK_CLOSED: i32 = -1;
/// The arguments are inconsistent: a null pointer, a frame not in the
/// stream's format, a stride under a row, an unknown stream, a stream
/// already bound, a sink already set.
pub const SDK_INVALID: i32 = -2;
/// The call failed; `sdk_connect` says why through its `error`.
pub const SDK_FAILED: i32 = -3;

/// The actions sink took the edge.
pub const SDK_APPLIED: i32 = 1;
/// The actions sink refused the edge (a blocked key); it is asked again
/// with the next state.
pub const SDK_REFUSED: i32 = 0;

/// The library's runtime, started on first use.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("policy-sdk")
            .build()
            .expect("the policy SDK's runtime")
    })
}

/// Free a string the library handed out.
///
/// # Safety
/// `s` must come from the library and not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_string_free(s: *mut c_char) {
    if !s.is_null() {
        drop(unsafe { CString::from_raw(s) });
    }
}

/// `s` as a string the host frees with `sdk_string_free`.
fn string_out(s: &str) -> *mut c_char {
    CString::new(s.replace('\0', "?"))
        .expect("no NUL")
        .into_raw()
}

/// `p`, when it is not null, as a string; `None` for null or not UTF-8.
///
/// # Safety
/// `p` must be null or point to a NUL-terminated string.
unsafe fn string_in<'a>(p: *const c_char) -> Option<&'a str> {
    if p.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(p) }.to_str().ok()
}

/// One connection to open: the grant, as the controller issued it. The
/// session opens unconditioned.
#[repr(C)]
pub struct sdk_target {
    /// `ip:port` of the policy server.
    pub addr: *const c_char,
    /// The signed connection token.
    pub token: *const c_char,
    /// The server's certificate to pin, PEM.
    pub cert_pem: *const c_char,
}

/// What a stream carries.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum sdk_modality {
    Video,
    Audio,
}

/// One stream of the server's table: what `sdk_set_video_source` and
/// `sdk_set_audio_source` bind by `name`. `width`/`height` for video,
/// `channels` for audio; `sample_rate` in hertz and `period_ns` its
/// inverse.
#[repr(C)]
pub struct sdk_stream {
    /// Owned by the session: valid until `sdk_session_free`.
    pub name: *const c_char,
    pub modality: sdk_modality,
    pub width: u32,
    pub height: u32,
    pub channels: u16,
    pub sample_rate: u32,
    pub period_ns: i64,
}

/// A session: one connection, from `sdk_connect` to `sdk_session_free`.
pub struct sdk_session {
    session: Arc<Session>,
    /// The table's names, NUL-terminated, for `sdk_session_stream`.
    names: Vec<CString>,
    /// The last `sdk_session_capture_error` answer, kept for its pointer.
    capture_error: Mutex<Option<CString>>,
    /// The `sdk_session_on_closed` tasks: `sdk_session_free` waits for
    /// them, so no callback runs after it.
    on_closed: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

/// Dial `target` and complete the handshake: the session, or null with
/// `*error` set (free it with `sdk_string_free`) when `error` is not null.
/// Blocks the calling thread for the connect, retries included.
///
/// # Safety
/// `target` must point to a valid `sdk_target` whose strings are
/// NUL-terminated; `error` must be null or point to writable storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_connect(
    target: *const sdk_target,
    error: *mut *mut c_char,
) -> *mut sdk_session {
    let fail = |message: &str| {
        if !error.is_null() {
            unsafe { *error = string_out(message) };
        }
        std::ptr::null_mut()
    };
    let Some(target) = (unsafe { target.as_ref() }) else {
        return fail("sdk_connect: null target");
    };
    let (Some(addr), Some(token), Some(cert_pem)) = (
        unsafe { string_in(target.addr) },
        unsafe { string_in(target.token) },
        unsafe { string_in(target.cert_pem) },
    ) else {
        return fail("sdk_connect: addr, token and cert_pem must be set");
    };
    let target = Target {
        addr: addr.to_owned(),
        token: token.to_owned(),
        cert_pem: cert_pem.to_owned(),
    };
    match runtime().block_on(Session::connect(&target, &ConnectOptions::default())) {
        Ok(session) => {
            let names = session
                .streams()
                .iter()
                .map(|s| CString::new(s.name.replace('\0', "?")).expect("no NUL"))
                .collect();
            Box::into_raw(Box::new(sdk_session {
                session: Arc::new(session),
                names,
                capture_error: Mutex::new(None),
                on_closed: Mutex::new(Vec::new()),
            }))
        }
        Err(e) => fail(&e.to_string()),
    }
}

/// How many streams the server's table has; fixed for the session.
///
/// # Safety
/// `session` must come from `sdk_connect`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_session_stream_count(session: *const sdk_session) -> usize {
    match unsafe { session.as_ref() } {
        Some(s) => s.session.streams().len(),
        None => 0,
    }
}

/// Stream `index` of the server's table, written to `out`: its name,
/// modality, width and height or channels, sample rate and period.
/// `SDK_INVALID` for a null pointer or an index at or past the count.
///
/// # Safety
/// `session` must come from `sdk_connect`; `out` must point to a writable
/// `sdk_stream`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_session_stream(
    session: *const sdk_session,
    index: usize,
    out: *mut sdk_stream,
) -> i32 {
    let Some(s) = (unsafe { session.as_ref() }) else {
        return SDK_INVALID;
    };
    if out.is_null() {
        return SDK_INVALID;
    }
    let (Some(spec), Some(name)) = (s.session.streams().get(index), s.names.get(index)) else {
        return SDK_INVALID;
    };
    let (modality, width, height, channels) = match spec.modality {
        policy_proto::Modality::Video { width, height } => (sdk_modality::Video, width, height, 0),
        policy_proto::Modality::Audio { channels } => (sdk_modality::Audio, 0, 0, channels),
    };
    // Written, not assigned: the host's `out` may be uninitialized.
    unsafe {
        out.write(sdk_stream {
            name: name.as_ptr(),
            modality,
            width,
            height,
            channels,
            sample_rate: spec.sample_rate.get(),
            period_ns: spec.period().as_nanos() as i64,
        });
    }
    SDK_OK
}

/// Close the session with `reason`, after sending the final account of it;
/// blocks for that send. The tasks end with it.
///
/// # Safety
/// `session` must come from `sdk_connect`; `reason` must be null or
/// NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_session_close(
    session: *mut sdk_session,
    reason: *const c_char,
) -> i32 {
    let Some(s) = (unsafe { session.as_ref() }) else {
        return SDK_INVALID;
    };
    let reason = unsafe { string_in(reason) }.unwrap_or("closed");
    runtime().block_on(s.session.close_with_stats(reason.as_bytes()));
    SDK_OK
}

/// Block until the session is over — the connection closed, by either
/// side, and every task ended — and say how: `*reason` is set when
/// `reason` is not null (free it with `sdk_string_free`).
///
/// # Safety
/// `session` must come from `sdk_connect`; `reason` must be null or point
/// to writable storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_session_join(
    session: *mut sdk_session,
    reason: *mut *mut c_char,
) -> i32 {
    let Some(s) = (unsafe { session.as_ref() }) else {
        return SDK_INVALID;
    };
    let close = runtime().block_on(s.session.closed());
    if !reason.is_null() {
        unsafe { *reason = string_out(&describe(&close)) };
    }
    SDK_OK
}

/// Call `cb(ctx, reason)` once the session is over, from one of the
/// library's threads; `reason` is valid for the call only.
/// `sdk_session_free` waits for the callback, so it has run by the time the
/// free returns; the callback must not call `sdk_session_free` itself.
///
/// # Safety
/// `session` must come from `sdk_connect`; `ctx` must stay valid until the
/// callback has run.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_session_on_closed(
    session: *mut sdk_session,
    cb: Option<unsafe extern "C" fn(ctx: *mut c_void, reason: *const c_char)>,
    ctx: *mut c_void,
) -> i32 {
    let (Some(s), Some(cb)) = (unsafe { session.as_ref() }, cb) else {
        return SDK_INVALID;
    };
    struct SendPtr(*mut c_void);
    unsafe impl Send for SendPtr {}
    let session = Arc::clone(&s.session);
    let ctx = SendPtr(ctx);
    let task = runtime().spawn(async move {
        let close = session.closed().await;
        let reason = CString::new(describe(&close).replace('\0', "?")).expect("no NUL");
        let ctx = ctx;
        unsafe { cb(ctx.0, reason.as_ptr()) };
    });
    s.on_closed.lock().unwrap().push(task);
    SDK_OK
}

/// Why the session ended itself, once it has — a video or audio source
/// that ended, a task that failed — or null. Valid until the next call or
/// `sdk_session_free`.
///
/// # Safety
/// `session` must come from `sdk_connect`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_session_capture_error(session: *const sdk_session) -> *const c_char {
    let Some(s) = (unsafe { session.as_ref() }) else {
        return std::ptr::null();
    };
    let mut kept = s.capture_error.lock().unwrap();
    *kept = s
        .session
        .capture_error()
        .map(|e| CString::new(e.replace('\0', "?")).expect("no NUL"));
    kept.as_ref().map_or(std::ptr::null(), |c| c.as_ptr())
}

/// Free the session, closing it first if it still stands.
///
/// # Safety
/// `session` must come from `sdk_connect` and not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_session_free(session: *mut sdk_session) {
    if session.is_null() {
        return;
    }
    let s = unsafe { Box::from_raw(session) };
    // The close wakes the `sdk_session_on_closed` tasks; each runs its
    // callback before this returns, so a host may free the callback's
    // context after.
    s.session.close(policy_proto::close::DROPPED);
    let tasks = std::mem::take(&mut *s.on_closed.lock().unwrap());
    for task in tasks {
        let _ = runtime().block_on(task);
    }
    drop(s);
}

fn describe(close: &CloseReason) -> String {
    match close {
        CloseReason::Local => "closed locally".into(),
        CloseReason::Peer { reason, .. } => reason.clone(),
        CloseReason::Lost(detail) => format!("connection lost: {detail}"),
    }
}

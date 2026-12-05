//! The policy SDK's C ABI: a connection the host binds its sources and
//! sinks to, then [`policy_sdk::Session`] behind a handle, its sources
//! fed by pushing, each sink a vtable. The library owns one tokio
//! runtime, started on first use; the host's threads connect, push and
//! join, and the session's tasks run on the runtime. Everything that
//! crosses is copied before the call returns; every stamp is a reading
//! of the platform's own monotonic clock (see `sdk_video_frame`). The
//! header is `include/policy_sdk.h`.

#![allow(non_camel_case_types)]

use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::{Arc, Mutex, OnceLock};

use policy_sdk::{
    CloseReason, Connection, LinkError, Session, SessionBuilder, SessionError, SessionSpec, Target,
};

mod actions;
mod audio;
#[cfg(test)]
mod session_tests;
mod video;

pub use actions::{sdk_axis, sdk_device_sink};

/// Done.
pub const SDK_OK: i32 = 0;
/// Not taken, by design: too many audio packets were pending.
pub const SDK_DROPPED: i32 = 1;
/// The session is over.
pub const SDK_CLOSED: i32 = -1;
/// The arguments are inconsistent: a null pointer, a frame not in the
/// stream's format, a stride under a row, an unknown stream.
pub const SDK_INVALID: i32 = -2;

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

/// Null, with `message` in `*error` when there is somewhere to put it.
///
/// # Safety
/// `error` must be null or point to writable storage.
unsafe fn fail<T>(error: *mut *mut c_char, message: &str) -> *mut T {
    if !error.is_null() {
        unsafe { *error = string_out(message) };
    }
    std::ptr::null_mut()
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
    /// The library's: valid until the connection is freed or its
    /// start fails, or until the session started on it is freed.
    pub name: *const c_char,
    pub modality: sdk_modality,
    pub width: u32,
    pub height: u32,
    pub channels: u16,
    pub sample_rate: u32,
    pub period_ns: i64,
}

/// One of the model's output devices: what `sdk_set_device_sink` binds
/// a sink to by `name`. `kind` is its HID application usage (a keyboard
/// is `0x00010006`, a mouse `0x00010002`); `axes` its `n_axes` axes'
/// usages, the page in the high 16 bits.
#[repr(C)]
pub struct sdk_device {
    /// The library's, as `sdk_stream`'s name.
    pub name: *const c_char,
    pub kind: u32,
    /// The library's, as the name.
    pub axes: *const u32,
    pub n_axes: usize,
}

/// What the server declared, with its names as C strings.
struct Tables {
    spec: SessionSpec,
    /// The streams' names, NUL-terminated, for `sdk_connection_stream`.
    names: Vec<CString>,
    /// The devices' names, NUL-terminated, for `sdk_connection_device`.
    device_names: Vec<CString>,
}

/// A connection to a policy server, from `sdk_connect` until it is
/// started (`sdk_session_start`) or freed (`sdk_connection_free`):
/// what the server declared, and what the host has bound so far. Nothing
/// runs on it. Used from one thread at a time.
pub struct sdk_connection {
    // Dropped in this order: a sink's `destroy` may still read a name.
    builder: SessionBuilder,
    connection: Connection,
    tables: Arc<Tables>,
}

impl sdk_connection {
    /// Add to what is bound.
    pub(crate) fn bind(&mut self, with: impl FnOnce(SessionBuilder) -> SessionBuilder) {
        let builder = std::mem::replace(&mut self.builder, Session::builder());
        self.builder = with(builder);
    }

    pub(crate) fn spec(&self) -> &SessionSpec {
        &self.tables.spec
    }
}

/// A running session, from `sdk_session_start` to `sdk_session_free`.
/// Its functions may be called from any thread.
pub struct sdk_session {
    /// The session while it runs, for a close: its task takes it to join
    /// it once it is over.
    session: Arc<Mutex<Option<Arc<Session>>>>,
    /// How the session ended, once it has.
    ended: tokio::sync::watch::Receiver<Option<String>>,
    /// The session's own task and the `sdk_session_on_closed` ones:
    /// `sdk_session_free` waits for them, so no callback runs after it.
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// The names the host was given point in here.
    _tables: Arc<Tables>,
}

/// How the session behind `ended` ended, waited for.
async fn reason(mut ended: tokio::sync::watch::Receiver<Option<String>>) -> String {
    match ended.wait_for(Option::is_some).await {
        Ok(reason) => reason.clone().expect("waited for"),
        Err(_) => "the session's task is gone".into(),
    }
}

impl sdk_session {
    fn close(&self, reason: &[u8]) {
        if let Some(session) = self.session.lock().unwrap().as_ref() {
            session.close(reason);
        }
    }
}

/// Dial `target` and complete the handshake: the connection, or null
/// with `*error` set (free it with `sdk_string_free`) when `error` is not
/// null. Blocks the calling thread for the one dial and the handshake.
/// Nothing runs yet: bind the sources and the sinks, then
/// `sdk_session_start`.
///
/// # Safety
/// `target` must point to a valid `sdk_target` whose strings are
/// NUL-terminated; `error` must be null or point to writable storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_connect(
    target: *const sdk_target,
    error: *mut *mut c_char,
) -> *mut sdk_connection {
    let Some(target) = (unsafe { target.as_ref() }) else {
        return unsafe { fail(error, "sdk_connect: null target") };
    };
    let (Some(addr), Some(token), Some(cert_pem)) = (
        unsafe { string_in(target.addr) },
        unsafe { string_in(target.token) },
        unsafe { string_in(target.cert_pem) },
    ) else {
        return unsafe {
            fail(
                error,
                "sdk_connect: addr, token and cert_pem must be set, and UTF-8",
            )
        };
    };
    let target = Target {
        addr: addr.to_owned(),
        token: token.to_owned(),
        cert_pem: cert_pem.to_owned(),
    };
    match runtime().block_on(policy_sdk::connect(&target)) {
        Ok(connection) => {
            let spec = connection.spec.clone();
            let names = spec
                .streams
                .streams()
                .iter()
                .map(|s| CString::new(s.name.as_str()).expect("checked at connect"))
                .collect();
            let device_names = spec
                .devices
                .iter()
                .map(|d| CString::new(d.name.as_str()).expect("checked at connect"))
                .collect();
            Box::into_raw(Box::new(sdk_connection {
                tables: Arc::new(Tables {
                    spec,
                    names,
                    device_names,
                }),
                connection,
                builder: Session::builder(),
            }))
        }
        Err(e) => unsafe { fail(error, &e.to_string()) },
    }
}

/// How many streams the server's table has. The first is the one the
/// model's decisions pace on: it must be given a source.
///
/// # Safety
/// `connection` must come from `sdk_connect`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_connection_stream_count(connection: *const sdk_connection) -> usize {
    match unsafe { connection.as_ref() } {
        Some(c) => c.spec().streams.streams().len(),
        None => 0,
    }
}

/// Stream `index` of the server's table, written to `out`: its name,
/// modality, width and height or channels, sample rate and period.
/// `SDK_INVALID` for a null pointer or an index at or past the count.
///
/// # Safety
/// `connection` must come from `sdk_connect`; `out` must point to a
/// writable `sdk_stream`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_connection_stream(
    connection: *const sdk_connection,
    index: usize,
    out: *mut sdk_stream,
) -> i32 {
    let Some(c) = (unsafe { connection.as_ref() }) else {
        return SDK_INVALID;
    };
    if out.is_null() {
        return SDK_INVALID;
    }
    let (Some(spec), Some(name)) = (
        c.spec().streams.streams().get(index),
        c.tables.names.get(index),
    ) else {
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

/// How many output devices the model has.
///
/// # Safety
/// `connection` must come from `sdk_connect`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_connection_device_count(connection: *const sdk_connection) -> usize {
    match unsafe { connection.as_ref() } {
        Some(c) => c.spec().devices.len(),
        None => 0,
    }
}

/// Device `index` of the model's, written to `out`: its name, kind and
/// axes. `SDK_INVALID` for a null pointer or an index at or past the
/// count.
///
/// # Safety
/// `connection` must come from `sdk_connect`; `out` must point to a
/// writable `sdk_device`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_connection_device(
    connection: *const sdk_connection,
    index: usize,
    out: *mut sdk_device,
) -> i32 {
    let Some(c) = (unsafe { connection.as_ref() }) else {
        return SDK_INVALID;
    };
    if out.is_null() {
        return SDK_INVALID;
    }
    let (Some(spec), Some(name)) = (
        c.spec().devices.get(index),
        c.tables.device_names.get(index),
    ) else {
        return SDK_INVALID;
    };
    // Written, not assigned: the host's `out` may be uninitialized.
    unsafe {
        out.write(sdk_device {
            name: name.as_ptr(),
            kind: spec.kind,
            axes: spec.axes.as_ptr(),
            n_axes: spec.axes.len(),
        });
    }
    SDK_OK
}

/// Free a connection that is not started: it is closed, and the sinks
/// bound to it are destroyed.
///
/// # Safety
/// `connection` must come from `sdk_connect` and not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_connection_free(connection: *mut sdk_connection) {
    if !connection.is_null() {
        drop(unsafe { Box::from_raw(connection) });
    }
}

/// Start the session on `connection`: what was bound is checked against
/// what the server declared, and the loops run from here on. Every
/// device must have a sink, and the first stream a source. The
/// connection is consumed, whatever comes back: it must not be used or
/// freed afterwards. The session, or null with `*error` set (free it
/// with `sdk_string_free`) when `error` is not null: the bindings did
/// not fit, or the session's threads could not be had; the connection
/// is closed and the sinks are destroyed.
///
/// # Safety
/// `connection` must come from `sdk_connect` and not be used afterwards;
/// `error` must be null or point to writable storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_session_start(
    connection: *mut sdk_connection,
    error: *mut *mut c_char,
) -> *mut sdk_session {
    if connection.is_null() {
        return unsafe { fail(error, "sdk_session_start: null connection") };
    }
    let sdk_connection {
        tables,
        connection,
        builder,
    } = *unsafe { Box::from_raw(connection) };
    // The start spawns the loops: on the library's runtime, which the
    // host's thread is not in.
    let _runtime = runtime().enter();
    let session = match builder.start(connection) {
        Ok(session) => Arc::new(session),
        Err(e) => return unsafe { fail(error, &e.to_string()) },
    };
    let shared = Arc::new(Mutex::new(Some(Arc::clone(&session))));
    let (how, ended) = tokio::sync::watch::channel(None);
    let task = runtime().spawn({
        let shared = Arc::clone(&shared);
        async move {
            session.ended().await;
            drop(session);
            // A close borrows it under the lock alone, so what is taken
            // here is the last of it.
            let session = shared.lock().unwrap().take();
            let session = session.and_then(Arc::into_inner).expect("the last of it");
            let _ = how.send(Some(describe(&session.join().await)));
        }
    });
    Box::into_raw(Box::new(sdk_session {
        session: shared,
        ended,
        tasks: Mutex::new(vec![task]),
        _tables: tables,
    }))
}

/// Close the session with `reason`: its loops are told to stop and the
/// connection is closed before this returns. A `reason` that is null or
/// not UTF-8 is sent as `closed`. On a session already over it does
/// nothing. `SDK_INVALID` for a null session.
///
/// # Safety
/// `session` must come from `sdk_session_start`; `reason` must be null
/// or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_session_close(
    session: *mut sdk_session,
    reason: *const c_char,
) -> i32 {
    let Some(s) = (unsafe { session.as_ref() }) else {
        return SDK_INVALID;
    };
    let reason = unsafe { string_in(reason) }.unwrap_or("closed");
    s.close(reason.as_bytes());
    SDK_OK
}

/// Block until the session is over — the connection closed, by either
/// side, and every loop ended — and say how: `*reason` is set when
/// `reason` is not null (free it with `sdk_string_free`). It is the
/// server's reason when the server closed, `closed locally` when the host
/// did, and else what ended the session: a source or a sink that failed,
/// a lost connection, a server gone silent or one that broke the
/// protocol, a loop that panicked. `SDK_INVALID` for a null session. Not
/// from a callback: it blocks.
///
/// # Safety
/// `session` must come from `sdk_session_start`; `reason` must be null
/// or point to writable storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_session_join(
    session: *mut sdk_session,
    reason: *mut *mut c_char,
) -> i32 {
    let Some(s) = (unsafe { session.as_ref() }) else {
        return SDK_INVALID;
    };
    let ended = runtime().block_on(crate::reason(s.ended.clone()));
    if !reason.is_null() {
        unsafe { *reason = string_out(&ended) };
    }
    SDK_OK
}

/// Call `cb(ctx, reason)` once the session is over, from one of the
/// library's threads; `reason`, as `sdk_session_join` gives it, is valid
/// for the call only. `sdk_session_free` waits for the callback, so it
/// has run by the time the free returns; the callback must not call
/// `sdk_session_free`, `sdk_session_join` or `sdk_connect` itself, which
/// block, nor this function. `SDK_INVALID` for a null session or
/// callback.
///
/// # Safety
/// `session` must come from `sdk_session_start`; `ctx` must stay valid
/// until the callback has run.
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
    let ctx = SendPtr(ctx);
    let ended = s.ended.clone();
    let task = runtime().spawn(async move {
        let reason = crate::reason(ended).await;
        let reason = CString::new(reason.replace('\0', "?")).expect("no NUL");
        let ctx = ctx;
        unsafe { cb(ctx.0, reason.as_ptr()) };
    });
    s.tasks.lock().unwrap().push(task);
    SDK_OK
}

/// Free the session, closing it first if it still stands. Blocks until
/// its threads are done and the `sdk_session_on_closed` callbacks have
/// run: not from a callback.
///
/// # Safety
/// `session` must come from `sdk_session_start` and not be used
/// afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_session_free(session: *mut sdk_session) {
    if session.is_null() {
        return;
    }
    let s = unsafe { Box::from_raw(session) };
    // The close wakes the `sdk_session_on_closed` tasks; each runs its
    // callback before this returns, so a host may free the callback's
    // context after.
    s.close(&[]);
    let tasks = std::mem::take(&mut *s.tasks.lock().unwrap());
    for task in tasks {
        let _ = runtime().block_on(task);
    }
    drop(s);
}

fn describe(ended: &Result<(), SessionError>) -> String {
    match ended {
        Ok(()) => CloseReason::Local.to_string(),
        Err(SessionError::Link(LinkError::Closed(CloseReason::Peer { reason, .. }))) => {
            reason.clone()
        }
        Err(e) => e.to_string(),
    }
}

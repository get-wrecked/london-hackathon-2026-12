//! A session through the C calls, against a server on the loopback that
//! speaks the handshake and then does as the test says.

use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use policy_proto::{Codec, ControlMessage, DeviceSpec, Modality, StreamSpec, StreamTable, hid};

use crate::actions::{sdk_axis, sdk_device_sink, sdk_set_device_sink};
use crate::video::{
    sdk_set_video_source, sdk_video_frame, sdk_video_push, sdk_video_source, sdk_video_source_free,
};
use crate::*;

const SIDE: u32 = 4;

/// The loopback server: where it listens, its certificate, the reason to
/// close with when the test says, and how the connection ended as the
/// server saw it.
struct Server {
    addr: CString,
    cert_pem: CString,
    close: tokio::sync::mpsc::UnboundedSender<&'static str>,
    ended: mpsc::Receiver<String>,
    _runtime: tokio::runtime::Runtime,
}

impl Server {
    /// A server that declares one video stream and a keyboard.
    fn start() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let certified =
            rcgen::generate_simple_self_signed(vec![policy_proto::TLS_SERVER_NAME.into()]).unwrap();
        let cert_pem = CString::new(certified.cert.pem()).unwrap();
        let key = quinn::rustls::pki_types::PrivatePkcs8KeyDer::from(
            certified.signing_key.serialize_der(),
        );
        let config =
            quinn::ServerConfig::with_single_cert(vec![certified.cert.der().clone()], key.into())
                .unwrap();
        let endpoint = {
            let _context = runtime.enter();
            quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap()
        };
        let addr = CString::new(endpoint.local_addr().unwrap().to_string()).unwrap();
        let (close, mut closes) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        let (said, ended) = mpsc::channel();
        runtime.spawn(async move {
            let connection = endpoint.accept().await.unwrap().await.unwrap();
            let (mut send, mut recv) = connection.accept_bi().await.unwrap();
            let hello = policy_proto::read_message(&mut recv).await.unwrap();
            assert!(matches!(hello, ControlMessage::Handshake { .. }));
            let ready = ControlMessage::Ready {
                model_id: "model".into(),
                streams: StreamTable::new(vec![StreamSpec {
                    name: "video".into(),
                    modality: Modality::Video {
                        width: SIDE,
                        height: SIDE,
                    },
                    sample_rate: std::num::NonZeroU32::new(50).unwrap(),
                    codecs: vec![Codec::Rgb24],
                }]),
                action_every_ms: 50,
                decision_every_ms: 100,
                delay_ms: 100,
                devices: vec![DeviceSpec {
                    name: "keyboard".into(),
                    kind: hid::KEYBOARD,
                    axes: vec![],
                }],
            };
            policy_proto::write_message(&mut send, &ready)
                .await
                .unwrap();
            tokio::select! {
                Some(reason) = closes.recv() => connection.close(0u32.into(), reason.as_bytes()),
                _ = connection.closed() => {}
            }
            let how = match connection.closed().await {
                quinn::ConnectionError::ApplicationClosed(close) => {
                    String::from_utf8_lossy(&close.reason).into_owned()
                }
                quinn::ConnectionError::LocallyClosed => "closed by the server".into(),
                other => other.to_string(),
            };
            let _ = said.send(how);
            endpoint.wait_idle().await;
        });
        Self {
            addr,
            cert_pem,
            close,
            ended,
            _runtime: runtime,
        }
    }

    fn connect(&self) -> *mut sdk_connection {
        let token = c"token";
        let target = sdk_target {
            addr: self.addr.as_ptr(),
            token: token.as_ptr(),
            cert_pem: self.cert_pem.as_ptr(),
        };
        let mut error: *mut c_char = std::ptr::null_mut();
        let connection = unsafe { sdk_connect(&target, &mut error) };
        assert!(!connection.is_null(), "{}", unsafe { taken(error) });
        connection
    }

    /// How the connection ended, as the server saw it.
    fn saw(&self) -> String {
        self.ended
            .recv_timeout(Duration::from_secs(5))
            .expect("the connection ended within five seconds")
    }
}

/// A string the library handed out, taken and freed; empty for null.
unsafe fn taken(s: *mut c_char) -> String {
    if s.is_null() {
        return String::new();
    }
    let text = unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned();
    unsafe { sdk_string_free(s) };
    text
}

/// What a host's sink saw: how often it was destroyed.
#[derive(Default)]
struct Host {
    destroyed: AtomicUsize,
}

unsafe extern "C" fn apply(
    _: *mut c_void,
    _: *const u32,
    _: usize,
    _: *const sdk_axis,
    _: usize,
) -> i32 {
    SDK_OK
}

unsafe extern "C" fn destroy(ctx: *mut c_void) {
    unsafe { &*ctx.cast::<Host>() }
        .destroyed
        .fetch_add(1, Ordering::Relaxed);
}

fn sink(host: &Host) -> sdk_device_sink {
    sdk_device_sink {
        ctx: std::ptr::from_ref(host).cast_mut().cast(),
        apply: Some(apply),
        destroy: Some(destroy),
    }
}

/// The video stream bound to a pushed source.
fn video(connection: *mut sdk_connection) -> *mut sdk_video_source {
    let mut source: *mut sdk_video_source = std::ptr::null_mut();
    let code = unsafe { sdk_set_video_source(connection, c"video".as_ptr(), &mut source) };
    assert_eq!(code, SDK_OK);
    source
}

fn push(source: *mut sdk_video_source) -> i32 {
    let pixels = vec![0u8; (SIDE * SIDE * 3) as usize];
    let frame = sdk_video_frame {
        width: SIDE,
        height: SIDE,
        stride: SIDE * 3,
        data: pixels.as_ptr(),
        len: pixels.len(),
        at: 0,
    };
    unsafe { sdk_video_push(source, &frame) }
}

fn started(connection: *mut sdk_connection) -> *mut sdk_session {
    let mut error: *mut c_char = std::ptr::null_mut();
    let session = unsafe { sdk_session_start(connection, &mut error) };
    assert!(!session.is_null(), "{}", unsafe { taken(error) });
    session
}

fn joined(session: *mut sdk_session) -> String {
    let mut reason: *mut c_char = std::ptr::null_mut();
    assert_eq!(unsafe { sdk_session_join(session, &mut reason) }, SDK_OK);
    unsafe { taken(reason) }
}

#[test]
fn the_tables_are_read_from_the_connection() {
    let server = Server::start();
    let connection = server.connect();
    assert_eq!(unsafe { sdk_connection_stream_count(connection) }, 1);
    let mut stream = std::mem::MaybeUninit::<sdk_stream>::uninit();
    assert_eq!(
        unsafe { sdk_connection_stream(connection, 0, stream.as_mut_ptr()) },
        SDK_OK
    );
    let stream = unsafe { stream.assume_init() };
    assert_eq!(unsafe { CStr::from_ptr(stream.name) }, c"video");
    assert!(stream.modality == sdk_modality::Video);
    assert_eq!((stream.width, stream.height), (SIDE, SIDE));
    assert_eq!(
        unsafe { sdk_connection_stream(connection, 1, std::ptr::null_mut()) },
        SDK_INVALID
    );
    assert_eq!(unsafe { sdk_connection_device_count(connection) }, 1);
    let mut device = std::mem::MaybeUninit::<sdk_device>::uninit();
    assert_eq!(
        unsafe { sdk_connection_device(connection, 0, device.as_mut_ptr()) },
        SDK_OK
    );
    let device = unsafe { device.assume_init() };
    assert_eq!(unsafe { CStr::from_ptr(device.name) }, c"keyboard");
    assert_eq!((device.kind, device.n_axes), (hid::KEYBOARD, 0));
    unsafe { sdk_connection_free(connection) };
}

#[test]
fn a_session_runs_until_the_server_closes_and_says_its_reason() {
    let server = Server::start();
    let host = Host::default();
    let connection = server.connect();
    let source = video(connection);
    assert_eq!(
        unsafe { sdk_set_device_sink(connection, c"keyboard".as_ptr(), sink(&host)) },
        SDK_OK
    );
    let session = started(connection);
    assert_eq!(push(source), SDK_OK);
    server.close.send("shutting_down").unwrap();
    assert_eq!(joined(session), "shutting_down");
    // Over: the source says so, and the sink is gone.
    assert_eq!(push(source), SDK_CLOSED);
    assert_eq!(host.destroyed.load(Ordering::Relaxed), 1);
    // A second join answers the same, at once.
    assert_eq!(joined(session), "shutting_down");
    unsafe { sdk_video_source_free(source) };
    unsafe { sdk_session_free(session) };
    assert_eq!(host.destroyed.load(Ordering::Relaxed), 1);
}

#[test]
fn a_host_close_is_said_to_the_server_and_ends_the_session_well() {
    let server = Server::start();
    let host = Host::default();
    let connection = server.connect();
    let source = video(connection);
    unsafe { sdk_set_device_sink(connection, c"keyboard".as_ptr(), sink(&host)) };
    let session = started(connection);
    assert_eq!(push(source), SDK_OK);
    assert_eq!(
        unsafe { sdk_session_close(session, c"done".as_ptr()) },
        SDK_OK
    );
    // The source freed at once after the close does not make it a failure.
    unsafe { sdk_video_source_free(source) };
    assert_eq!(joined(session), "closed locally");
    assert_eq!(server.saw(), "done");
    unsafe { sdk_session_free(session) };
    assert_eq!(host.destroyed.load(Ordering::Relaxed), 1);
}

#[test]
fn a_refused_start_says_why_and_closes_as_bind_failed() {
    let server = Server::start();
    let host = Host::default();
    let connection = server.connect();
    let source = video(connection);
    // No such device, and the keyboard left without a sink.
    unsafe { sdk_set_device_sink(connection, c"gamepad".as_ptr(), sink(&host)) };
    let mut error: *mut c_char = std::ptr::null_mut();
    let session = unsafe { sdk_session_start(connection, &mut error) };
    assert!(session.is_null());
    let why = unsafe { taken(error) };
    assert!(why.contains("gamepad"), "{why}");
    assert_eq!(host.destroyed.load(Ordering::Relaxed), 1);
    assert_eq!(server.saw(), "bind_failed");
    // The source is still the host's to free.
    assert_eq!(push(source), SDK_CLOSED);
    unsafe { sdk_video_source_free(source) };
}

#[test]
fn a_connection_freed_unstarted_destroys_its_sinks_and_closes() {
    let server = Server::start();
    let host = Host::default();
    let connection = server.connect();
    let source = video(connection);
    unsafe { sdk_set_device_sink(connection, c"keyboard".as_ptr(), sink(&host)) };
    unsafe { sdk_connection_free(connection) };
    assert_eq!(host.destroyed.load(Ordering::Relaxed), 1);
    server.saw();
    assert_eq!(push(source), SDK_CLOSED);
    unsafe { sdk_video_source_free(source) };
}

#[test]
fn the_closed_callback_runs_before_the_free_returns() {
    unsafe extern "C" fn closed(ctx: *mut c_void, reason: *const c_char) {
        let said = unsafe { &*ctx.cast::<std::sync::Mutex<Option<String>>>() };
        let reason = unsafe { CStr::from_ptr(reason) }
            .to_string_lossy()
            .into_owned();
        *said.lock().unwrap() = Some(reason);
    }
    let server = Server::start();
    let host = Host::default();
    let said = std::sync::Mutex::new(None::<String>);
    let connection = server.connect();
    let source = video(connection);
    unsafe { sdk_set_device_sink(connection, c"keyboard".as_ptr(), sink(&host)) };
    let session = started(connection);
    let ctx = std::ptr::from_ref(&said).cast_mut().cast();
    assert_eq!(
        unsafe { sdk_session_on_closed(session, Some(closed), ctx) },
        SDK_OK
    );
    // Freed while it runs: closed with no reason, the callback told so.
    unsafe { sdk_session_free(session) };
    assert_eq!(said.lock().unwrap().as_deref(), Some("closed locally"));
    assert_eq!(host.destroyed.load(Ordering::Relaxed), 1);
    unsafe { sdk_video_source_free(source) };
}

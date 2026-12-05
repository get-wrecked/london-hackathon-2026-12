//! A stand-in policy server on this machine: no key, no network, no model.
//!
//!   gi-mock-server <certificate file> [port]
//!
//! It speaks the real protocol, so a host cannot tell the difference: it
//! declares the streams the real model reads (512×288 video at 20 Hz, and
//! stereo audio) and a keyboard and a mouse, counts what comes in, and
//! answers every decision with input. What it does not have is a model: it
//! never looks at the frames, and plays a fixed script instead. W, D, S, A
//! held a second each, the mouse drifting in a slow circle, a left click and
//! a wheel notch every few seconds.
//!
//! It writes its certificate to the file once it listens (on 127.0.0.1,
//! port 4433 unless told), and serves one connection after another until it
//! is stopped. `session.py mock -- <command>` starts it, hands the command
//! the grant, and stops it after.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use policy_proto::{
    ActionsMsg, Codec, ControlMessage, ControlState, DeviceSpec, DeviceState, Modality, Packet,
    StreamSpec, StreamTable, hid,
};

const DECISION_MS: u32 = 100;
const ACTION_MS: u32 = 50;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let Some(cert_path) = args.next() else {
        eprintln!("usage: gi-mock-server <certificate file> [port]");
        std::process::exit(2);
    };
    let port: u16 = args.next().map_or(4433, |p| p.parse().expect("a port number"));

    let certified =
        rcgen::generate_simple_self_signed(vec![policy_proto::TLS_SERVER_NAME.into()]).unwrap();
    let key =
        quinn::rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
    let config =
        quinn::ServerConfig::with_single_cert(vec![certified.cert.der().clone()], key.into())
            .unwrap();
    let endpoint = match quinn::Endpoint::server(config, ([127, 0, 0, 1], port).into()) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            eprintln!("[mock] cannot listen on 127.0.0.1:{port}: {error}");
            std::process::exit(1);
        }
    };
    // Written last: whoever waits for the file knows the server listens.
    std::fs::write(&cert_path, certified.cert.pem()).unwrap();
    eprintln!("[mock] listening on 127.0.0.1:{port}");

    while let Some(incoming) = endpoint.accept().await {
        match incoming.await {
            Ok(connection) => {
                eprintln!("[mock] client connected");
                let how = serve(connection).await;
                eprintln!("[mock] session over: {how}");
            }
            Err(error) => eprintln!("[mock] a connection failed: {error}"),
        }
    }
}

fn ready() -> ControlMessage {
    ControlMessage::Ready {
        model_id: "mock".into(),
        streams: StreamTable::new(vec![
            StreamSpec {
                name: "video".into(),
                modality: Modality::Video { width: 512, height: 288 },
                sample_rate: std::num::NonZeroU32::new(20).unwrap(),
                codecs: vec![Codec::H264, Codec::Rgb24],
            },
            StreamSpec {
                name: "audio".into(),
                modality: Modality::Audio { channels: 2 },
                sample_rate: std::num::NonZeroU32::new(32_000).unwrap(),
                codecs: vec![Codec::Pcm16, Codec::Pcm32],
            },
        ]),
        action_every_ms: ACTION_MS,
        decision_every_ms: DECISION_MS,
        delay_ms: DECISION_MS,
        devices: vec![
            DeviceSpec { name: "keyboard".into(), kind: hid::KEYBOARD, axes: vec![] },
            DeviceSpec { name: "mouse".into(), kind: hid::MOUSE, axes: DeviceSpec::MOUSE_AXES.to_vec() },
        ],
    }
}

/// The scripted state `t` into the session: what the keyboard and the mouse
/// do then.
fn script(t: f64) -> Vec<DeviceState> {
    let keys = [0x1A, 0x07, 0x16, 0x04]; // W, D, S, A
    let key = hid::usage(hid::KEYBOARD_PAGE, keys[(t as usize) % 4]);
    let every = |period: f64| (t % period) < f64::from(ACTION_MS) / 1000.0;
    let mut mouse = DeviceState {
        buttons: vec![],
        axes: vec![(t * 1.5).cos() as f32 * 4.0, (t * 1.5).sin() as f32 * 4.0, 0.0, 0.0],
    };
    if every(5.0) && t >= 1.0 {
        mouse.buttons.push(hid::BUTTON_1);
    }
    if every(7.0) && t >= 1.0 {
        mouse.axes[2] = 1.0;
    }
    vec![DeviceState { buttons: vec![key], axes: vec![] }, mouse]
}

async fn serve(connection: quinn::Connection) -> String {
    let Ok((mut send, mut recv)) = connection.accept_bi().await else {
        return "no control stream".into();
    };
    match policy_proto::read_message(&mut recv).await {
        Ok(ControlMessage::Handshake { .. }) => {}
        _ => {
            connection.close(0u32.into(), policy_proto::close::PROTOCOL_ERROR);
            return "no handshake".into();
        }
    }
    if policy_proto::write_message(&mut send, &ready()).await.is_err() {
        return "the client left during the handshake".into();
    }
    let _ = send.finish();

    // The newest frame's tick and stamp: what a step anchors on.
    let newest = Arc::new(Mutex::new(None::<(u64, i64)>));
    let counts = Arc::new(Mutex::new((0u64, 0u64))); // frames, audio packets
    {
        let (newest, counts, connection) = (newest.clone(), counts.clone(), connection.clone());
        tokio::spawn(async move {
            while let Ok(mut stream) = connection.accept_uni().await {
                let (newest, counts) = (newest.clone(), counts.clone());
                tokio::spawn(async move {
                    let Ok(packet) = Packet::read(&mut stream, 1 << 24).await else { return };
                    if packet.stream.0 == 0 {
                        counts.lock().unwrap().0 += 1;
                        let mut n = newest.lock().unwrap();
                        if n.is_none_or(|(seq, _)| packet.seq > seq) {
                            *n = Some((packet.seq, packet.at));
                        }
                    } else {
                        counts.lock().unwrap().1 += 1;
                    }
                });
            }
        });
    }

    let start = Instant::now();
    let mut decisions = tokio::time::interval(Duration::from_millis(u64::from(DECISION_MS)));
    let mut steps = 0u64;
    let mut reported = Instant::now();
    loop {
        tokio::select! {
            closed = connection.closed() => return match closed {
                quinn::ConnectionError::ApplicationClosed(close) =>
                    format!("the client closed: {}", String::from_utf8_lossy(&close.reason)),
                other => other.to_string(),
            },
            _ = decisions.tick() => {}
        }
        let Some((anchor, anchor_at)) = *newest.lock().unwrap() else { continue };
        let t = start.elapsed().as_secs_f64();
        let states = (0..DECISION_MS / ACTION_MS)
            .map(|i| ControlState {
                offset_ms: i * ACTION_MS,
                devices: script(t + f64::from(i * ACTION_MS) / 1000.0),
            })
            .collect();
        let msg = ActionsMsg { states, anchor, anchor_at, slack: vec![Some(0), None] };
        if let Ok(bytes) = policy_proto::encode(&msg) {
            if connection.send_datagram(bytes.into()).is_ok() {
                steps += 1;
            }
        }
        if reported.elapsed() >= Duration::from_secs(2) {
            let (frames, audio) = std::mem::take(&mut *counts.lock().unwrap());
            eprintln!("[mock] last 2 s: {frames} frames and {audio} audio packets in, {steps} steps out");
            steps = 0;
            reported = Instant::now();
        }
    }
}

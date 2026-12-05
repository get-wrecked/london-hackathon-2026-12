//! A host with its own picture and its own input: a tiny "game" (a square
//! on a dark field) that the policy sees and plays. Nothing of the machine
//! is captured or injected: the frames come from a buffer this program
//! draws, and the policy's keys and mouse go to this program's own state.
//! The shape of an engine, sim or game integration, in Rust.
//!
//!   cargo build --release -p gi-example-custom
//!   python3 session.py mock -- target/release/gi-example-custom          # offline
//!   python3 session.py run --seconds 30 --instruction "Move right" -- target/release/gi-example-custom

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use policy_proto::{Modality, hid};
use policy_sdk::input::{ApplyError, DeviceSink};
use policy_sdk::video::{LatestFrame, VideoFormat, VideoFrame};
use policy_sdk::{Session, Target, Video};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const RENDER_HZ: u32 = 30;
const SQUARE: u32 = 24;
/// Pixels the square moves per rendered frame while a key is held.
const SPEED: f64 = 4.0;

const KEY_W: u32 = hid::usage(hid::KEYBOARD_PAGE, 0x1A);
const KEY_A: u32 = hid::usage(hid::KEYBOARD_PAGE, 0x04);
const KEY_S: u32 = hid::usage(hid::KEYBOARD_PAGE, 0x16);
const KEY_D: u32 = hid::usage(hid::KEYBOARD_PAGE, 0x07);

#[derive(Default)]
struct Game {
    x: f64,
    y: f64,
    held: HashSet<u32>,
}

impl Game {
    fn step(&mut self) {
        let held = |key| f64::from(u8::from(self.held.contains(&key)));
        self.x += SPEED * (held(KEY_D) - held(KEY_A));
        self.y += SPEED * (held(KEY_S) - held(KEY_W));
    }

    /// The picture now, as the SDK takes it: tightly packed RGB8 at the
    /// stream's size, stamped on the SDK's clock.
    fn render(&self, width: u32, height: u32) -> VideoFrame {
        let mut pixels = vec![16u8; (width * height * 3) as usize];
        let left = self.x.rem_euclid(f64::from(width)) as u32;
        let top = self.y.rem_euclid(f64::from(height)) as u32;
        for y in top..(top + SQUARE).min(height) {
            let start = ((y * width + left) * 3) as usize;
            let end = start + (SQUARE.min(width - left) * 3) as usize;
            pixels[start..end].fill(255);
        }
        VideoFrame {
            width,
            height,
            data: pixels.into(),
            at_ns: policy_sdk::clock::now_ns(),
        }
    }
}

/// The keyboard, brought to each state the model asks for: the keys it
/// holds, every one of them. The game reads `held` as it steps.
struct Keyboard(Arc<Mutex<Game>>);

impl DeviceSink for Keyboard {
    fn apply(&mut self, buttons: &[u32], _axes: &[(u32, i32)]) -> std::result::Result<(), ApplyError> {
        // A key the game has no use for is left out: not held, and asked
        // again with the next state that holds it.
        let movement = [KEY_W, KEY_A, KEY_S, KEY_D];
        self.0.lock().unwrap().held = buttons.iter().copied().filter(|b| movement.contains(b)).collect();
        Ok(())
    }
}

/// The session sends no releases when it ends: the sink lets go of what
/// the policy still held.
impl Drop for Keyboard {
    fn drop(&mut self) {
        self.0.lock().unwrap().held.clear();
    }
}

/// The mouse: its axes' counts are running totals, so the move is what
/// each count went by since the last state.
struct Mouse {
    game: Arc<Mutex<Game>>,
    last: Vec<(u32, i32)>,
}

impl DeviceSink for Mouse {
    fn apply(&mut self, buttons: &[u32], axes: &[(u32, i32)]) -> std::result::Result<(), ApplyError> {
        let moved = |usage| {
            let now = axes.iter().find(|(u, _)| *u == usage).map_or(0, |(_, c)| *c);
            let before = self.last.iter().find(|(u, _)| *u == usage).map_or(0, |(_, c)| *c);
            f64::from(now.wrapping_sub(before))
        };
        let (dx, dy) = (moved(hid::MOUSE_X), moved(hid::MOUSE_Y));
        let mut game = self.game.lock().unwrap();
        game.x += dx;
        game.y += dy;
        if !buttons.is_empty() {
            let held: Vec<String> = buttons.iter().map(|u| format!("{u:#010x}")).collect();
            println!("mouse buttons held: {held:?}");
        }
        self.last = axes.to_vec();
        Ok(())
    }
}

fn target_from_env() -> Result<Target> {
    let env = |name: &str| {
        std::env::var(name).map_err(|_| format!("{name} must be set; run this through session.py"))
    };
    Ok(Target {
        addr: env("POLICY_ADDR")?,
        token: env("POLICY_TOKEN")?,
        cert_pem: std::fs::read_to_string(env("POLICY_SERVER_TLS_CERT")?)?,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    // Dial first, to read what the model reads and drives. The grant admits
    // one connection: another run needs another session.
    let connection = policy_sdk::connect(&target_from_env()?).await?;
    let spec = &connection.spec;
    for stream in spec.streams.streams() {
        println!("stream: {} {:?}", stream.name, stream.modality);
    }
    for device in &spec.devices {
        println!("device: {} kind {:#010x}", device.name, device.kind);
    }

    // The first stream paces the model: it must be fed. Another left
    // unbound (the audio, here) is padded by the server.
    let Some((name, Modality::Video { width, height })) =
        spec.streams.streams().first().map(|s| (s.name.clone(), s.modality))
    else {
        return Err("the model paces on no video stream".into());
    };
    let screen = LatestFrame::new(VideoFormat { width, height });
    let game = Arc::new(Mutex::new(Game::default()));

    // Every device needs a sink: the keyboard and the mouse move the
    // square; any other the model has gets one that ignores it.
    let mut builder = Session::builder().stream(name, Video::new(screen.clone()));
    for device in &spec.devices {
        builder = match device.kind {
            hid::KEYBOARD => builder.device(device.name.clone(), Keyboard(game.clone())),
            hid::MOUSE => builder.device(device.name.clone(), Mouse { game: game.clone(), last: vec![] }),
            _ => builder.device(device.name.clone(), Ignore),
        };
    }
    let session = builder.start(connection)?;

    // The game loop renders at its own rate; the session samples the newest
    // picture at each tick of the stream's.
    let mut frames = tokio::time::interval(Duration::from_secs(1) / RENDER_HZ);
    let mut rendered = 0u32;
    loop {
        tokio::select! {
            () = session.ended() => break,
            _ = tokio::signal::ctrl_c() => session.close(b"closed by the game"),
            _ = frames.tick() => {
                let mut game = game.lock().unwrap();
                game.step();
                screen.set(game.render(width, height));
                rendered += 1;
                if rendered % RENDER_HZ == 0 {
                    let held: Vec<String> = game.held.iter().map(|u| format!("{u:#010x}")).collect();
                    println!("square at ({:.0}, {:.0}), holding {held:?}", game.x, game.y);
                }
            }
        }
    }
    match session.join().await {
        Ok(()) => println!("session over: closed here"),
        Err(why) => println!("session over: {why}"),
    }
    Ok(())
}

struct Ignore;

impl DeviceSink for Ignore {
    fn apply(&mut self, _: &[u32], _: &[(u32, i32)]) -> std::result::Result<(), ApplyError> {
        Ok(())
    }
}

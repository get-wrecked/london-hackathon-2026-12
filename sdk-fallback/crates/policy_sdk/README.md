# policy_sdk

The client side of a policy session. A session is one QUIC connection to a
policy server: the client streams what the model observes (video, audio),
the server streams back the model's steps (keys, mouse buttons, mouse
motion, the wheel, on a fixed grid), and the client realizes them. The SDK
is everything between the host's picture, sound and input device and the
wire: pacing, numbering, encoding, the action schedule, stats and the
session's lifetime.

There are three ways in, from least to most work:

1. **Play on this machine.** ai-research's `policy_desktop`
   (`crates/policy_desktop` there) wires the platform's screen capture,
   game-audio capture and OS input injection behind the SDK's traits. Its
   `policy-client` (`crates/policy_client`) is that, as a binary.
2. **Bring your own observations and input.** A sim, an engine or a game
   with its own frame buffer implements three small traits:
   [`VideoSource`], [`AudioSource`], [`ActionsSink`].
3. **From C.** `policy_sdk_ffi` (`crates/policy_sdk_ffi`) is the same
   session behind a C handle, with sources fed by pushing and a sink as a
   vtable, for a host that is not Rust.

## A session, end to end

```rust,no_run
use policy_sdk::{ConnectOptions, Session, Target};
use policy_sdk::audio::AudioFormat;
use policy_sdk::video::VideoFormat;
use policy_desktop::{DeviceAudio, ScreenSource, SharedApplier};
use policy_input::ActionsApplier;
use policy_proto::Modality;
use std::sync::{Arc, Mutex};

# async fn run(grant: Target, capture: screen_capture::SharedCapture) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
// 1. Dial. The grant (addr, token, cert_pem) admits one connection.
let session = Session::connect(&grant, &ConnectOptions::default()).await?;

// 2. The server's table says which streams the model reads, in what
//    format and at what rate. Bind a source to each by name.
for spec in session.streams() {
    match spec.modality {
        Modality::Video { width, height } => {
            session.set_video_source(&spec.name, ScreenSource::new(capture.clone(), VideoFormat { width, height }))?;
        }
        Modality::Audio { channels } => {
            let format = AudioFormat { sample_rate: spec.sample_rate.get(), channels };
            session.set_audio_source(&spec.name, DeviceAudio::open_default(format)?)?;
        }
    }
}

// 3. Where the steps go. From here on the policy controls the machine.
let applier = Arc::new(Mutex::new(ActionsApplier::new()));
session.set_actions_sink(SharedApplier::new(applier))?;

// 4. The session runs on threads of its own until the connection ends,
//    by either side. `closed()` is the one join.
let reason = session.closed().await;
println!("session over: {reason}");
# Ok(())
# }
```

Each bind starts a thread of the session's at once: a video source is
grabbed on it at every tick of the stream's grid from then on, an audio
source is drained on it as it delivers, the sink is injected into on it
as steps arrive. A stream left unbound is padded by the server (black
frames, silence); the first video stream is the one the server paces on,
so it must be fed. Binding is once per stream and once for the sink
([`BindError`] otherwise). What shapes the loops beyond the sources — the
hooks they report to, the H.264 quantiser — is given with the connect, in
[`ConnectOptions`].

### The grant

[`Target`] is what one connection needs: the server's `ip:port`, a signed
token that admits exactly one connection, and the server's self-signed
certificate to pin (there is no CA mode). The instruction the session
opens with is not here: it is set over the server's control API, staged
for the session ahead of the connection or changed while it runs.

Where it comes from depends on who runs the server:

- The public API: `POST /v1/sessions` with an API key returns a
  `policy_connection` with `addr`, `token` and `cert_pem`.
  `crates/policy_client/scripts/policy_client.sh` does that call and runs
  `policy-client` on the result (see [Trying it](#trying-it-policy-client)).
- Arcade: the controller delivers a `PolicyConnection` per cut to the game
  machine, which builds a `Target` from it.

A token is single-use and short-lived, so a host that wants another
session asks for another grant; there is no redial.

### What the session does

- **Video.** One thread per bound stream: it sleeps to each tick of the
  stream's grid, grabs the source there, numbers the frame by its tick,
  and hands it to the runtime to encode (RGB24 or H.264, whichever the
  server offers first among [`AllowedCodecs`]) and send, with a send
  budget ([`SEND_FRAME_TIMEOUT`]) past which a frame is abandoned for the
  next. The ticks lead the server's decisions by what the lead loop
  measures from the steps' slack, so frames arrive just ahead of being
  consumed; the thread reads the lead before each wait.
- **Audio.** One thread per bound stream: it drains the source as packets
  come, fits their raw stamps to a timeline (so the device's clock rate and
  gaps are measured, not trusted), skips a packet already too old to reach
  a decision, and hands the rest to the runtime to send.
- **Actions.** A scheduler on a thread of its own, the steps read off the
  connection on the runtime and handed to it: each step's states are
  placed on the action grid past their anchor frame, a later step
  overwrites the trajectory from its start, and when a state is due the
  scheduler derives the edges from what it holds (presses, releases, wheel
  notches) and spreads the mouse delta over sub-moves within the state.
  What it holds, it tracks from what the sink accepted.
- **Stats and supervision.** The client's account of itself goes to the
  server every [`STATS_EVERY`]. A loop that fails or panics ends the
  session with that account (`capture_error()` says what failed). A
  connection with a sink set that sees no step for
  [`ACTIONS_LIVENESS_TIMEOUT`] is closed as wedged.
- **Lifetime.** `closed()` resolves when the connection has closed and
  every thread has been joined, so nothing still reads a source or injects
  afterwards. A thread sees the end within a period of its loop, plus a
  read in flight: a grab blocks for at most the source's own bound.
  `close(reason)` ends it from this side, `close_with_stats(reason)` with
  a last account first. Dropping the session closes it.

## Depending on the crate

`policy_sdk` is a workspace crate; depend on it by path. It depends on
`policy_proto` alone and builds anywhere Rust does:

```toml
[dependencies]
policy_sdk = { path = "../gi-policy-server/crates/policy_sdk" }
policy_proto = { path = "../gi-policy-server/crates/policy_proto" }   # Modality, StreamSpec, ActionsMsg
tokio = { version = "1", features = ["rt-multi-thread", "macros", "sync"] }
```

The session's network side runs on the caller's tokio runtime (`rt` and
`time`; the SDK brings no runtime of its own) and its loops on threads
it starts.

## Playing on this machine

The platform's backends behind the three traits — the screen, the game's
audio, the OS's input — are ai-research's `policy_desktop`
(`crates/policy_desktop` there, see its README): `ScreenSource`,
`DeviceAudio` and `SharedApplier` over `policy_input`'s `ActionsApplier`,
the one applier a process has. The paths in this section are ai-research's;
its checkout builds the client against these crates.

### Trying it: `policy-client`

```bash
crates/policy_client/scripts/policy_client.sh <API_KEY>
```

Get an API key from <https://docs.staging-generalintuition.com>. The script
creates a session (`MODEL`, default `ibex`; `REGION`, default `us-east1`),
builds and runs `policy-client` against it, and ends the session on exit
(`q` or Ctrl-C). Further arguments go to `policy-client`, e.g. `--no-tui`.
It needs `jq`. The client presses keys and moves the mouse: the policy
controls the machine it runs on. On Windows, `--kill-key <name>` (e.g.
`--kill-key F12`) quits like Ctrl-C from whichever window has focus, so you
need not get back to the terminal. The client's flags and environment are at
the top of `crates/policy_client/src/main.rs`; `--benchmark` runs the loop
on noise and silence, injecting nowhere, to measure everything after
capture.

With `GI_API_KEY` set, leave `<API_KEY>` out of this and the commands below:
an argument shows in the process list for as long as the script runs.

Before the session starts, the script lists the open windows and asks which
one to send as video; Enter (or `0`) sends the whole screen. To skip the
prompt, pass `--window` (below) or set the target yourself, e.g.
`SCREEN_CAPTURE_WINDOW=id:<id>` with an id from `policy-client --list-windows`
(other selectors are in `crates/screen_capture/README.md`). On a Mac the window
streams through ScreenCaptureKit like the whole screen does, even when other
windows cover it.

#### Steering with an instruction

`POLICY_INSTRUCTION` is the instruction the session is given as soon as the
client connects — the launcher sets it over the API through `policy_steer.sh`,
since the client itself carries none; unset, the session is unconditioned. To
change it while the client runs, from another shell:

```bash
crates/policy_client/scripts/policy_steer.sh <API_KEY> "open the door"
crates/policy_client/scripts/policy_steer.sh <API_KEY> --clear
crates/policy_client/scripts/policy_steer.sh <API_KEY> --reset
crates/policy_client/scripts/policy_steer.sh <API_KEY> --status
```

The policy follows the new text from its next step, and `--clear` unconditions
it. `--reset` starts the session over with its instruction kept: the policy
forgets the frames it has seen and the actions it has taken. `--status` prints
the session's state (`ACTIVE` until it ends). The command exits non-zero unless
the policy server applied it; a session that is still starting, or whose client
has not connected yet, is waited for, up to `POLICY_STEER_WAIT` seconds
(default 60).

It steers the session `policy_client.sh` last started (while it runs, its id
is in `$TMPDIR/policy-client.session`, or `POLICY_SESSION_FILE`); set
`SESSION_ID` to steer another. The client takes no part in this: the script
calls `PATCH /v1/sessions/{id}/params` with `{"instructions": …}` and
`POST /v1/sessions/{id}/reset`, so anything that can make those requests can
steer.

To drive the client from a script or an agent, start it in the background (no
terminal: no window prompt, no dashboard), steer it as above, and stop it with
`pkill -INT -x policy-client`, which closes the connection and lets
`policy_client.sh` end the session. Interrupt the client, not the script: the
client outlives a killed script, and killed any other way it exits without
releasing the keys it holds. The `policy-client-steering` skill
(`.agents/skills/`) is that loop written for an agent.

#### Playing one window

```bash
crates/policy_client/scripts/policy_client.sh <API_KEY> --window "name:Counter-Strike 2"
```

`--window` takes a `SCREEN_CAPTURE_WINDOW` selector (`name:` exact title,
`class:`, `pid:` or `id:` HWND) and replaces that variable and
`SCREEN_CAPTURE_OUTPUT`. Only that window is captured. On Windows, input is
also contained to it, using the window targeting below. The client finds the
window once at start, even minimized, and waits for it to come to the front
before it connects. Leaving it (Alt+Tab), closing it or covering it ends the
session; run the script again to start a new one. `--no-contain-input` keeps
the window capture but injects input wherever the focus is. Other platforms
need `--no-contain-input`.

#### On a Mac

Grant your terminal app **Screen Recording** and **Accessibility** when
macOS asks (System Settings → Privacy & Security).

**Audio needs BlackHole.** Without it the client sends no audio (it says so
in the log, and the server pads the stream), as `--no-audio` does by choice:

```bash
crates/policy_client/scripts/policy_client.sh <API_KEY> --no-audio
```

macOS's own system-audio tap is not used: it delivers audio ~45 ms after it
plays (BlackHole: ~2 ms), and that lateness pushes the client's capture lead
up until every action chunk is late.

To send real game audio, install [BlackHole](https://existential.audio/blackhole/),
a loopback audio driver, and `switchaudio-osx`, which the script uses to switch
the output. Use either package manager:

```bash
# Homebrew
brew install --cask blackhole-2ch
brew install switchaudio-osx

# or MacPorts
sudo port install BlackHole switchaudio-osx
```

Core Audio loads the new driver only after it restarts. Reboot, or run:

```bash
sudo killall coreaudiod
```

Then create **GI Audio Device**, a Multi-Output Device that plays to your
current output and to BlackHole, so you hear the audio while the client
captures it:

```bash
crates/policy_client/scripts/setup_mac_audio.sh
```

The script also does the installs above if they are missing, with Homebrew or
else MacPorts, so you can run it on its own instead. It is safe to rerun.

After this, run with `--blackhole` instead of `--no-audio`:

```bash
crates/policy_client/scripts/policy_client.sh <API_KEY> --blackhole
```

While the client runs, the system output is GI Audio Device (or BlackHole 2ch
if GI Audio Device doesn't exist, which plays nothing through your speakers)
and the client captures BlackHole's input; your previous output is restored on
exit. The script refuses to start if BlackHole or `SwitchAudioSource` is
missing.

Notes:

- The volume keys don't work while a Multi-Output Device is the output; set
  the volume in the game.
- GI Audio Device plays to the output that was current when it was made. To
  move it to another output, delete it in Audio MIDI Setup, select the new
  output and rerun the setup script.
- If the script is killed outright (`kill -9`), the output stays on GI Audio
  Device; select your speakers again in System Settings → Sound.

## Your own sources and sinks

The boundary is three traits. A backend behind them knows nothing of
ticks, numbering, the lead, codecs or the wire; it hands over pictures,
packets, and takes edges.

### Stamps

Every stamp a source gives is on the **client's clock**,
`policy_sdk::clock::now_ns()`: the platform's monotonic clock in
nanoseconds, as its own APIs stamp in — the performance counter on
Windows, `CLOCK_MONOTONIC` on Linux, `mach_absolute_time` on macOS — which
is also `capture_config::now_ns` for `policy_desktop`'s backends, and
`policy_sdk::clock::ns_of` for a reading in the platform's own unit. Read
it when the content was true: the frame's present, the packet's first
sample. The session pairs the clock with wall time once, at connect, for
the wire, and schedules every step on it, so a host that stamps from
another clock makes every action land off by the difference.

### `VideoSource`

```rust
pub trait VideoSource: Send {
    fn grab(&mut self) -> Result<VideoFrame, GrabError>;
}
```

`grab` is the picture **now**: the newest the backend has, or one made on
demand. It runs on the stream's thread, so it may block for the picture,
at most the source's own bound; a capture backend's first frame, say. The
SDK calls it once per tick of the stream's grid, at the lead the loop
sets, and asked faster than the picture changes it repeats. A source is
made for one format, the stream's (`VideoFormat { width, height }`,
tightly packed RGB8), and scales to it itself; a frame in another format
is a failed grab. `VideoFrame.data` is `Bytes`, so returning the same
buffer twice copies nothing.

`GrabError` is read by the loop's failure budget: `Failed` is an attempt
that failed (enough in a row end the source), `Unavailable` is nothing to
read yet (not an attempt; the budget's clock stops), `Fatal` ends the
source now. A source that ends ends the session, with the error in
`capture_error()`.

A host that renders into its own buffer hands over each picture from its
render thread, and the SDK samples the newest: [`video::LatestFrame`] is
that slot, a `VideoSource` as it stands.

```rust,no_run
use policy_sdk::video::{LatestFrame, VideoFrame};

# fn example(session: &policy_sdk::Session, name: &str, frame: VideoFrame) -> Result<(), policy_sdk::BindError> {
let latest = LatestFrame::default();
session.set_video_source(name, latest.clone())?;
// The host's render loop, after each present, on any thread:
latest.set(frame);
# Ok(())
# }
```

Until the first `set`, a grab is `Unavailable`; after it, each tick takes
the picture set last.

### `AudioSource`

```rust
pub trait AudioSource: Send {
    fn next(&mut self, wait: Duration, out: &mut [f32]) -> Result<AudioPacket, NextError>;
    fn dropped(&self) -> u64 { 0 }
}
```

Unlike `grab`, `next` is a stream: one packet per call, in order, each
once, at the device's own period (10 ms is a good one: small against a
decision, large enough that framing is not the traffic). It runs on the
stream's thread and waits at most `wait` for a packet, returning
`NextError::Empty` when none came in that time, so the loop can look at
the session's end between packets. A packet's samples go at the start of
`out`, interleaved `f32` in the stream's format (`AudioFormat {
sample_rate, channels }`, whole frames); `out` holds [`audio::depth`]
samples of the format, 640 ms, and no packet is larger. The
`AudioPacket` returned says:

- `samples`: how many of `out` the packet filled.
- `seq`: the backend's count of packets produced, lost ones included. A
  gap without a `discontinuity` tells the SDK a packet was lost on the way.
- `at_ns`: when the first sample was captured, as raw as the backend has
  it (the device's stamp, or its count from an anchor). The SDK's timeline
  fits these; the backend does not smooth them.
- `discontinuity`: samples were lost before this packet (a flagged drop,
  an overflow, a rebuilt stream). Only the backend can tell that from
  silence.

`NextError::Closed` ends the source, and the session. `dropped` is the
packets the source refused for lack of room, for the session's stats.

A host whose audio callback runs on the device's thread does not
implement the trait; it pushes into the SDK's ring, [`audio::ring`], whose
reading half is the source:

```rust,no_run
use policy_sdk::audio::{AudioFormat, PushError, ring};

# fn example(session: &policy_sdk::Session, name: &str, format: AudioFormat) -> Result<(), policy_sdk::BindError> {
let (source, mut feed) = ring(format);
session.set_audio_source(name, source)?;
// On the device's thread, per callback, the samples as the bytes of
// interleaved f32 in the stream's format:
# let (at_ns, lost_before, samples): (i64, bool, &[f32]) = (0, false, &[]);
match feed.push(at_ns, lost_before, bytemuck::cast_slice(samples)) {
    Ok(()) => {}
    Err(PushError::Full) => { /* dropped and counted: the session hears a gap */ }
    Err(PushError::Closed) => { /* the session is over */ }
}
# Ok(())
# }
```

`push` takes the packet whole or refuses it whole, never blocks, never
allocates and takes no lock, so it is safe from a real-time callback; it
counts `seq` itself, refused packets included, so a full ring reads as
loss on the timeline rather than as a stall. One pusher at a time.

### `ActionsSink`

```rust
pub trait ActionsSink: Send {
    fn apply(&mut self, action: &Action) -> Result<bool, Box<dyn std::error::Error>>;
}
```

The scheduler calls `apply` with one action at a time, from its own thread,
when the state it belongs to is due: an `Action::Button` press or release,
an `Action::Move` sub-move of the mouse (a relative delta in counts), an
`Action::Axis` delta of another axis (the wheel's notches). Controls are
the wire's: a `Control` is a device, by its index in the table the server
sent at connect (`Session::devices`), and a HID extended usage, the page in
the high 16 bits (`policy_proto::hid`: the keyboard page, the button page,
the mouse's axes). There is no key table in the SDK: a sink that injects
into an OS maps usages to its own keys, and refuses what it cannot name.
The scheduler keeps what is held from what the sink accepted, so a sink
only injects:

- `Ok(true)`: injected. A press puts the key or button in the held set; a
  release takes it out.
- `Ok(false)`: refused, not injected (a key the host blocks, a scroll it
  does not do). A refused press is not held, so the next state asks again
  while the policy keeps it down. Counted and reported as blocked.
- `Err`: the injection failed. The rest of the state is dropped, the held
  set is forgotten, and the next state presses its whole target.

The scheduler injects no releases of its own at the end, so a sink
releases whatever is still down when it is dropped, which happens as the
session ends. That holds for a sink built on a shared reference too: its
`Drop` is where the release goes (`policy_desktop::SharedApplier` is one).

```rust,no_run
use policy_proto::hid;
use policy_sdk::input::{Action, ActionsSink};

struct EngineInput { /* the engine's input queue */ }

impl ActionsSink for EngineInput {
    fn apply(&mut self, action: &Action) -> Result<bool, Box<dyn std::error::Error>> {
        match *action {
            Action::Button { control, pressed } => {
                // control.usage: 0x0007_0004 is KeyA, hid::BUTTON_1 the left mouse button.
                let _ = (control.device, control.usage, pressed);
            }
            Action::Move { dx, dy, .. } => { /* counts */ }
            Action::Axis { control, delta } if control.usage == hid::WHEEL => { /* notches, + up */ }
            Action::Axis { .. } => return Ok(false),
        }
        Ok(true)
    }
}
```

### Measuring

`CaptureHooks` (one call per capture attempt with a `CaptureReport`: wake,
acquire and age in ms, missed ticks; and each lead move) and `ActionHooks`
(chunk received and scheduled with their latencies, each edge commanded,
each state realized, the lead loop's observations) are `ConnectOptions`
fields, for a host that records. `stream_stats()` has the per-stream send
counts the session reports; `leads()` the lead loop; `action_reporter()`
the applied and dropped counts.

## From C: `policy_sdk_ffi`

The same session for a host that is not Rust: a game engine, a native sim,
a C program. One library, `libpolicy_sdk_ffi` (shared and static), and one
header, `crates/policy_sdk_ffi/include/policy_sdk.h`, generated from the
crate and checked in.

### Building the library

```sh
cargo build --release -p policy_sdk_ffi
```

builds, on the platform it runs on, both a shared and a static library,
with no runtime of its own to ship beside them:

| | shared | static |
|---|---|---|
| Linux | `target/release/libpolicy_sdk_ffi.so` | `target/release/libpolicy_sdk_ffi.a` |
| macOS | `target/release/libpolicy_sdk_ffi.dylib` | `target/release/libpolicy_sdk_ffi.a` |
| Windows (MSVC) | `target\release\policy_sdk_ffi.dll` + `policy_sdk_ffi.dll.lib` (import library) + `.pdb` | `target\release\policy_sdk_ffi.lib` |

The crate depends on `policy_sdk`, not `policy_desktop`, so nothing of the
platform is linked: no capture backend (no `libpulse`, no capture
permissions), no input injection, no system TLS store (every dial pins
the certificate the grant carries). It builds wherever Rust does, with
the stable toolchain and, on Windows, the MSVC build tools. Build on the
platform you target; the header is the same everywhere.

**Shared** is the simple way in: link the `.so`/`.dylib`/`.dll.lib` and
ship the library next to the executable. **Static** also needs the system
libraries the Rust standard library and the networking stack use; ask the
compiler for the exact list on your platform rather than guessing it:

```sh
cargo rustc --release -p policy_sdk_ffi --crate-type staticlib -- --print native-static-libs
# macOS: -lc++ -liconv -lSystem -lc -lm
# Linux and Windows: the standard library's and the socket layer's
# (typically -lpthread -ldl -lm; ws2_32.lib bcrypt.lib ntdll.lib winmm.lib ...)
```

**From C++**, include the header as it is: it is C with `extern "C"`
guards. With CMake, against the shared library:

```cmake
add_library(policy_sdk SHARED IMPORTED)
set_target_properties(policy_sdk PROPERTIES
    IMPORTED_LOCATION "${GI_POLICY_SERVER}/target/release/libpolicy_sdk_ffi.so"   # .dylib; on Windows the .dll, with IMPORTED_IMPLIB the .dll.lib
    INTERFACE_INCLUDE_DIRECTORIES "${GI_POLICY_SERVER}/crates/policy_sdk_ffi/include")
target_link_libraries(my_game PRIVATE policy_sdk)
```

Two things the C++ side must hold to: the callbacks (`apply`, `destroy`,
`on_closed`) are called from the library's threads, and an exception must
not escape them (the library cannot unwind through C and aborts), so catch
and return a negative code instead.

### Embedding

The library owns one tokio runtime, started on first use; the session's
network side runs on it and its loops on threads of the session's, so
the host needs no event loop of its own. Every call is safe from any of
the host's threads. Four of them block until the runtime is done —
`sdk_connect`, `sdk_session_close`, `sdk_session_join`, and
`sdk_session_free`, which waits for the `on_closed` callbacks — so they
must not be made from inside a callback: `apply` and `destroy` run on the
session's actions thread, where such a call waits for the thread it is
on, and `on_closed` on the runtime's threads, where it panics, and a
panic at the C boundary aborts. From a callback, hand such a call to a
thread of the host's. A session is a handle, from `sdk_connect` to
`sdk_session_free`:

```c
sdk_target target = { .addr = addr, .token = token, .cert_pem = cert_pem };
char *error = NULL;
sdk_session *session = sdk_connect(&target, &error);          /* NULL and `error` on failure */

size_t n = sdk_session_stream_count(session);                 /* the table's size, fixed for the session */
sdk_stream stream;
sdk_session_stream(session, 0, &stream);                      /* one entry: name, modality, width/height or channels, sample_rate */

/* ... bind sources and the sink (below) ... */

sdk_session_on_closed(session, on_closed, ctx);               /* a callback when it ends, or: */
char *reason = NULL;
sdk_session_join(session, &reason);                           /* block until it ends */
const char *failed = sdk_session_capture_error(session);      /* why a source ended it, or NULL */
sdk_string_free(reason); sdk_string_free(error);
sdk_session_free(session);
```

`sdk_session_close(session, reason)` ends it from the host's side. Two
strings the library hands out are the host's to free with
`sdk_string_free`: `sdk_connect`'s `error` and `sdk_session_join`'s
`reason`. The rest are borrowed: the stream names in `sdk_stream` belong
to the session and last until `sdk_session_free`,
`sdk_session_capture_error`'s string until the next call to it or the
free, whichever comes first, and `on_closed`'s `reason` lasts for the
callback only (copy it there if it is wanted later).

### Sources in C: pushing

A C host does not implement the traits; it pushes, and the library holds
the Rust side of each source:

```c
/* The table lists the streams in the server's order, each with its modality;
   bind by name, picking each kind out. */
sdk_video_source *video = NULL;
for (size_t i = 0; i < n && video == NULL; i++) {
    if (sdk_session_stream(session, i, &stream) == SDK_OK && stream.modality == SDK_MODALITY_VIDEO) {
        sdk_set_video_source(session, stream.name, &video);   /* SDK_INVALID: no such stream, not video, or fed already */
    }
}

/* the host's render loop, after each present: */
sdk_video_frame frame = {
    .width = w, .height = h, .stride = row_bytes,             /* rows may be padded; the copy packs them */
    .data = pixels, .len = bytes, .at = present_qpc,          /* the present's stamp, as the platform's clock reads */
};
sdk_video_push(video, &frame);                                /* SDK_OK; SDK_INVALID for another format; SDK_CLOSED once over */
```

Video is a slot: each push copies the picture (RGB8, in the stream's
format) and replaces the previous one, and the session's tick samples
whichever is newest. Pushing faster than the stream's rate costs copies and
nothing else; pushing slower repeats the last picture.

```c
sdk_audio_source *audio = NULL;
for (size_t i = 0; i < n && audio == NULL; i++) {
    if (sdk_session_stream(session, i, &stream) == SDK_OK && stream.modality == SDK_MODALITY_AUDIO) {
        sdk_set_audio_source(session, stream.name, &audio);
    }
}
/* No audio stream in the table: nothing to push; the server pads it. */

/* the device's callback, started once the bind succeeded: */
sdk_audio_packet packet = {
    .samples = interleaved_f32, .frames = frames_in_packet,   /* in the stream's format: sample_rate, channels */
    .at = first_sample_qpc, .discontinuity = lost_before_this,
};
sdk_audio_push(audio, &packet);                               /* SDK_OK; SDK_DROPPED when the queue is full; SDK_CLOSED once over */
```

Audio is a ring of 640 ms of samples: each push copies the packet in
whole or refuses it whole, never blocks, never allocates and takes no
lock, so it is safe from a real-time callback, and the session's thread
drains it. The library counts the packet's `seq` on every push, dropped
or not, so a full ring reads as loss on the timeline rather than as a
stall. Push from one thread at a time.

Every stamp is a reading of the platform's own monotonic clock, as the host
already has it: `QueryPerformanceCounter` ticks on Windows (what DXGI's
present statistics report and `FPlatformTime::Cycles64` reads; a WASAPI
position is in 100 ns units, `ticks = position * frequency / 10000000` in
128-bit arithmetic, as the product overflows 64 bits two days after boot),
`clock_gettime(CLOCK_MONOTONIC)` nanoseconds on Linux, `mach_absolute_time`
ticks on macOS. The host pairs nothing with wall time: the session does,
once.

Freeing a source (`sdk_video_source_free`, `sdk_audio_source_free`) while
the session stands ends the source, and the session with it; free them
after the session has ended otherwise.

### The sink in C: a vtable

```c
static int32_t apply(void *ctx, const sdk_action *a) {
    /* a->device indexes the session's device table; a->usage is the
     * control's HID extended usage, the page in the high 16 bits */
    switch (a->kind) {
    case SDK_ACTION_KIND_BUTTON: /* a key or button: a->usage, a->pressed */
    case SDK_ACTION_KIND_MOVE:   /* the mouse moved: a->dx, a->dy counts */
    case SDK_ACTION_KIND_AXIS:   /* another axis: a->usage, a->delta (the wheel's notches, + up) */
        break;
    }
    return SDK_APPLIED;                /* or SDK_REFUSED, or a negative code for a failure */
}

sdk_actions_sink sink = { .ctx = ctx, .apply = apply, .destroy = destroy };
sdk_set_actions_sink(session, sink);
```

`apply` runs on the session's thread, one edge at a time, with the same
contract as the Rust trait: `SDK_APPLIED` is injected (a press is held),
`SDK_REFUSED` is not injected and asked again with the next state, a
negative code is a failure that ends the state. `destroy(ctx)` runs when
the session ends; release whatever is still down there. `sdk_action.usage`
is the control's HID extended usage and `sdk_action.device` its device's
index, as on the wire.

`crates/policy_sdk_ffi/examples/synthetic.c` is a whole client along these
lines: it connects with a grant from the command line, pushes random frames
at 60 Hz, prints each edge and waits for the end. Build it after the
library:

```sh
cd crates/policy_sdk_ffi
cc -std=c11 -I include examples/synthetic.c -L ../../target/release -lpolicy_sdk_ffi -o synthetic
LD_LIBRARY_PATH=../../target/release ./synthetic <addr> <token> <cert.pem>   # DYLD_LIBRARY_PATH on macOS
```

`-L` is for the link only; at run time the loader looks for the shared
library on its own paths, so a development run names the directory as
above, and a shipped executable carries an rpath
(`-Wl,-rpath,'$ORIGIN'` on Linux, `-Wl,-rpath,@executable_path` on
macOS) or links the static library instead.

Not in the C API yet: the instruction (sessions open unconditioned), codec
choice, the hooks, and a pulled video source (the library asks the host at
each tick). Each is a follow-up; the Rust API has them.

## Where things are

| Module | What |
|---|---|
| `session` | `Session`, `Target`, `ConnectOptions`, `AllowedCodecs`, `BindError`, `CloseReason`; the binds, the threads and the supervisor |
| `video` | `VideoSource`, `VideoFrame`, `VideoFormat`, `GrabError`, `LatestFrame`, `CaptureHooks`, `CaptureReport`; the per-stream video loop |
| `audio` | `AudioSource`, `AudioPacket`, `AudioFormat`, `NextError`, `ring` with `RingSource`, `RingFeed`, `PushError`, `depth`; the per-stream audio loop and its timeline |
| `input` | `ActionsSink`, `ActionHooks`; the scheduler |
| `lead` | The lead loop: how far ahead of the server's decisions the ticks run |
| `clock` | The client's clock and the wire's offset |
| `packet` | `Payload`, `Packet`, `StreamSink`: what a loop hands the wire |
| `report` | `ActionReporter`: applied and dropped counts |

The wire itself is `policy_proto`, and so is the control vocabulary:
HID extended usages (`policy_proto::hid`).

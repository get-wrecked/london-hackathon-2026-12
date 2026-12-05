# policy_sdk

The client side of a policy session. A session is one QUIC connection to a
policy server: the client streams what the model observes (video, audio),
the server streams back the model's steps (keys, mouse buttons, mouse
motion, the wheel, on a fixed grid), and the client realizes them. The SDK
is everything between the host's picture, sound and input device and the
wire: pacing, numbering, encoding, the action schedule, the records
hosts measure by and the session's lifetime.

There are two ways in:

1. **From Rust.** A sim, an engine or a game with its own frame buffer
   implements three small traits, [`VideoSource`], [`AudioSource`] and
   [`DeviceSink`], or uses the ready-made ones for a host that pushes
   ([`video::LatestFrame`], [`audio::ring`]).
2. **From C.** `policy_sdk_ffi` is the same session behind a C handle,
   with sources fed by pushing and each sink a vtable, for a host that is
   not Rust.

## A session, end to end

```rust,no_run
use policy_sdk::audio::{AudioFormat, ring};
use policy_sdk::input::{ApplyError, DeviceSink};
use policy_sdk::video::{LatestFrame, VideoFormat};
use policy_sdk::{Audio, Session, Target, Video};

/// One of the model's devices, as the host realizes it. This one takes
/// every state and does nothing with it.
struct Idle;

impl DeviceSink for Idle {
    fn apply(&mut self, _buttons: &[u32], _axes: &[(u32, i32)]) -> Result<(), ApplyError> {
        Ok(())
    }
}

# async fn run(grant: Target) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
// 1. The model's description says which streams it reads, in what
//    format, and which devices it drives. Make a source for each stream
//    the host feeds, in the stream's format, and a sink for each device.
let picture = LatestFrame::new(VideoFormat { width: 512, height: 288 });
let (sound, feed) = ring(AudioFormat { sample_rate: 32_000, channels: 2 });

// 2. Bind them by name and dial. The grant (addr, token, cert_pem)
//    admits one connection. The handshake checks every binding against
//    what the server declares; from then on the model drives the sinks.
let session = Session::builder()
    .stream("video", Video::new(picture.clone()))
    .stream("audio", Audio::new(sound))
    .device("keyboard", Idle)
    .device("mouse", Idle)
    .connect(&grant)
    .await?;

// 3. The session runs on threads of its own until the connection ends,
//    while the host hands it each picture (`picture.set(frame)`) and each
//    audio packet (`feed.push(..)`) from its own threads. `join` is `Ok`
//    when the host closed the session, else why it ended.
session.join().await?;
# drop(feed);
# Ok(())
# }
```

Nothing runs before the handshake. The builder only holds what it is
given; `connect` first checks what needs no server (a name bound twice,
an option out of range), so a mistake there spends no grant, then dials,
and checks the rest against what the server declares: a name it does not
have, a source in another format, a codec the stream does not take, the
stream it paces on left without a source, a device left without a sink
([`ConnectError::Bind`]). Then each loop starts on a thread of the
session's: a video source is grabbed at every tick of its stream's grid,
an audio source is drained as it delivers, each device is brought to the
model's states through its sink. A stream left unbound is padded by the
server (black frames, silence), all but the one it paces on, the first.

A stream's input is a `Video` or an `Audio` around its source. It is
sent in the first codec the server takes it in that the client encodes,
in the server's order of preference: H.264 or raw frames for video, PCM
for audio; `.encoder(..)` on the input takes one of the host's choosing.
A video input's loop reports to its hooks (`Video::hooks`); the
scheduler's are a builder method (`action_hooks`).

A host that has no description of the model before it dials connects
first and reads the server's tables: `policy_sdk::connect(&grant)` gives
the connection with its `spec`, and `builder.start(connection)` starts
the session on it. This second entry may go.

### The grant

[`Target`] is what one connection needs: the server's `ip:port`, a token
that admits exactly one connection, and the server's certificate to pin.
The token is opaque to the client: it is presented as it was given.

The API gives the model's description and the grant, with an API key:

- `GET /v1/models/{id}` describes a model: the streams it reads, each
  with its name and its format, which is what a host makes its sources
  from.
- `POST /v1/sessions` returns a `policy_connection` with `addr`, `token`
  and `cert_pem`: the grant.

A token is single-use and short-lived, so a host that wants another
session asks for another grant; there is no redial.

### What the session does

- **Video.** One thread per bound stream: it sleeps to each tick of the
  stream's grid, grabs the source there, numbers the frame by its tick,
  encodes it with the bind's [`VideoEncoder`] and hands it to the sink,
  which delivers it on the runtime: a frame whose encode spent the budget
  ([`SEND_FRAME_TIMEOUT`]) is dropped unsent, and a delivery is abandoned
  past as long again, for the next frame. The ticks lead the server's decisions by what the lead loop
  measures from the steps' slack, so frames arrive just ahead of being
  consumed; the thread reads the lead before each wait.
- **Audio.** One thread per bound stream: it drains the source as packets
  come, fits their raw stamps to a timeline (so the device's clock rate and
  gaps are measured, not trusted), skips a packet already too old to reach
  a decision, and hands the rest to the sink, which delivers them on the
  runtime.
- **Actions.** A scheduler on a thread of its own, the steps read off the
  connection on the runtime and handed to it: each step's states are
  placed on the action grid past their anchor frame, a later step
  overwrites the trajectory from its start, and when a state is due the
  scheduler gives each device's sink what the device holds and where its
  axes are, the mouse's motion spread over sub-moves within the state.
  The sink makes the edges.
- **Supervision.** One supervisor watches the loops and the connection,
  and `join()` says how the session ended ([`SessionError`]). `Io` is
  one of the host's sources or sinks that failed, closed to the server
  as `io_error`. `Link` is the other side ([`LinkError`]): the server's
  close or a lost connection (`Closed`), no step for
  [`ACTIONS_LIVENESS_TIMEOUT`] (`Timeout`, closed as `timeout`), or
  something the server sent that is no step (`Protocol`,
  `protocol_error`). `Panicked` is a loop of the session's that
  panicked, closed as `internal_error`. It is `Ok` only when the host
  closed the session.
- **Lifetime.** `join()` takes the session and resolves when the
  connection has closed and every thread has been joined, so nothing
  still reads a source or injects afterwards. A host that waits on
  something else too waits on `ended()`, which says only that the session
  is over, closes it with `close(reason)` when its own signal comes, and
  joins after. A thread sees the end within a period of its loop, plus a
  read in flight: a grab blocks for at most the source's own bound.
  `close(reason)` ends it from this side. Dropping the session closes it.

## Depending on the crate

Until it is published, depend on it from this repository. It depends on
`policy_proto` alone and builds anywhere Rust does:

```toml
[dependencies]
policy_sdk = { git = "https://github.com/get-wrecked/gi-policy-server" }
policy_proto = { git = "https://github.com/get-wrecked/gi-policy-server" }   # hid usages, Codec
tokio = { version = "1", features = ["rt-multi-thread", "macros", "sync"] }
```

The session's network side runs on the caller's tokio runtime (`rt` and
`time`; the SDK brings no runtime of its own) and its loops on threads
it starts.

## Your own sources and sinks

The boundary is three traits. A backend behind them knows nothing of
ticks, numbering, the lead, codecs or the wire; it hands over pictures
and packets, and takes each device's state.

### Stamps

Every stamp a source gives is on the **client's clock**,
`policy_sdk::clock::now_ns()`: the platform's monotonic clock in
nanoseconds, as its own APIs stamp in — the performance counter on
Windows, `CLOCK_MONOTONIC` on Linux, `mach_absolute_time` on macOS — with
`policy_sdk::clock::ns_of` for a reading in the platform's own unit. Read
it when the content was true: the frame's present, the packet's first
sample. The session pairs the clock with wall time once, at connect, and
lives on the paired clock, `Session::now`: it puts a source's stamp on it
as it takes it, and every instant it reports — a report's tick, a
state's — is on it. A host that stamps from another clock makes every
action land off by the difference.

### `VideoSource`

```rust,ignore
pub trait VideoSource: Send {
    fn format(&self) -> VideoFormat;
    fn grab(&mut self) -> Result<VideoFrame, GrabError>;
}
```

`format` is the format the source was made for. It is checked against the
stream's when the session starts, so a source built for another size is
refused there rather than failing every grab.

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
source now. A source that ends ends the session, as
`SessionError::Io`.

A host that renders into its own buffer hands over each picture from its
render thread, and the SDK samples the newest: [`video::LatestFrame`] is
that slot, a `VideoSource` as it stands.

```rust,no_run
use policy_sdk::video::{LatestFrame, VideoFrame};

# fn example(format: policy_sdk::video::VideoFormat, frame: VideoFrame) {
let latest = LatestFrame::new(format);
let builder = policy_sdk::Session::builder().stream("video", policy_sdk::Video::new(latest.clone()));
// The host's render loop, after each present, on any thread:
latest.set(frame);
# }
```

Until the first `set`, a grab is `Unavailable`; after it, each tick takes
the picture set last.

### `VideoEncoder`

```rust,ignore
pub trait VideoEncoder: Send {
    fn codec(&self) -> Codec;
    fn encode(&mut self, frame: &VideoFrame) -> Result<Bytes, EncodeError>;
}
```

What a bound video stream's payloads are made with, on the loop's thread,
one frame after another; the stream must offer its codec
([`BindError::Unsupported`] otherwise). The crate's own are [`video::Rgb24`], frames as they are, and
[`video::H264Encoder`], every frame an IDR at a pinned quantiser. An
encoder from another crate
— a GPL one, a hardware one — plugs in the same way.

### `AudioSource`

```rust,ignore
pub trait AudioSource: Send {
    fn format(&self) -> AudioFormat;
    fn next(&mut self, wait: Duration, out: &mut [f32]) -> Result<AudioPacket, NextError>;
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

`NextError::Closed` ends the source, and the session.

A host whose audio callback runs on the device's thread does not
implement the trait; it pushes into the SDK's ring, [`audio::ring`], whose
reading half is the source:

```rust,no_run
use policy_sdk::audio::{AudioFormat, PushError, ring};

# fn example(format: AudioFormat) -> Result<(), PushError> {
let (source, mut feed) = ring(format);
let builder = policy_sdk::Session::builder().stream("audio", policy_sdk::Audio::new(source));
// On the device's thread, per callback, the samples as the bytes of
// interleaved f32 in the stream's format:
# let (at_ns, lost_before, samples): (i64, bool, &[f32]) = (0, false, &[]);
match feed.push(at_ns, lost_before, bytemuck::cast_slice(samples)) {
    Ok(()) => {}
    Err(PushError::Full) => { /* dropped: the session hears a gap */ }
    Err(PushError::Closed) => { /* the session is over */ }
}
# Ok(())
# }
```

`push` takes the packet whole or refuses it whole, never blocks, never
allocates and takes no lock, so it is safe from a real-time callback; it
counts `seq` itself, refused packets included, so a full ring reads as
loss on the timeline rather than as a stall. One pusher at a time.

### `AudioEncoder`

```rust,ignore
pub trait AudioEncoder: Send {
    fn codec(&self) -> Codec;
    fn encode(&mut self, samples: &[f32]) -> Result<Bytes, EncodeError>;
}
```

What a bound audio stream's payloads are made with, on the loop's thread,
one packet after another, from its samples as the source gave them; the
stream must offer its codec ([`BindError::Unsupported`] otherwise). The
crate's own are [`audio::Pcm32`], the samples as they are, and
[`audio::Pcm16`], 16-bit, which clamps what is beyond full scale and says
how much. A compressed codec plugs in the same way.

### `DeviceSink`

```rust,ignore
pub trait DeviceSink: Send {
    fn apply(
        &mut self,
        buttons: &[u32],
        axes: &[(u32, i32)],
    ) -> Result<(), ApplyError>;
}
```

A sink is one device's: the keyboard's, the mouse's. The host binds one to
each of the model's devices, by its name: `builder.device(name, sink)`.
Every device is given one: a session with a device left out is refused. A
host with no use for a device binds it a sink that does nothing.

The scheduler calls `apply` from its own thread with the device's state,
when a state is due and at each of the sub-moves its mouse motion is
spread over:

- `buttons` are the usages the device holds, every one of them. They are
  levels: the sink keeps what it held, releases what is gone and presses
  what is new.
- `axes` are the device's declared axes, each with its count: the states'
  deltas summed since the sinks were bound, from zero, wrapping. The sink
  injects what the count moved by since it was last given: counts for the
  mouse's X and Y, notches for the wheel. It takes the count as reached
  whether or not the injection went through, so nothing lost is made up
  later.

Usages are the wire's: HID extended usages, the page in the high 16 bits
(`policy_proto::hid`: the keyboard page, the button page, the mouse's
axes). There is no key table in the SDK: a sink that injects into an OS
maps usages to its own keys.

- A button the sink does not inject (a key the host blocks, a usage it
  does not know) is not held. It comes again with every state that holds
  it, so the sink presses it once it can.
- `Err` is a device that cannot go on, and it ends the session. A
  failure that passes (a window that lost the focus) is the sink's to
  log and let go: the next state asks again.

The scheduler asks for no releases of its own at the end, so a sink
releases whatever is still down when it is dropped, which happens as the
session ends.

```rust,no_run
use policy_proto::hid;
use policy_sdk::input::{ApplyError, DeviceSink};

#[derive(Default)]
struct EngineMouse {
    held: Vec<u32>,
    at: Vec<(u32, i32)>,
}

impl DeviceSink for EngineMouse {
    fn apply(
        &mut self,
        buttons: &[u32],
        axes: &[(u32, i32)],
    ) -> Result<(), ApplyError> {
        for &usage in &self.held {
            if !buttons.contains(&usage) { /* release: hid::BUTTON_1 is the left button */ }
        }
        for &usage in buttons {
            if !self.held.contains(&usage) { /* press */ }
        }
        self.held = buttons.to_vec();
        for &(usage, count) in axes {
            let was = self.at.iter().find(|a| a.0 == usage).map_or(0, |a| a.1);
            let moved = count.wrapping_sub(was);
            match usage {
                hid::MOUSE_X | hid::MOUSE_Y => { /* moved counts */ }
                hid::WHEEL => { /* moved notches, + up */ }
                _ => {}
            }
            let _ = moved;
        }
        self.at = axes.to_vec();
        Ok(())
    }
}
```

### Measuring

A video input's `VideoHooks` (`Video::hooks`) get one `video::CaptureRecord`
per tick attempted: the tick, when the grab started and, when there was
a frame, its source stamp, when its encode ended and what was sent, all
on the session's clock. An audio input's `AudioHooks` (`Audio::hooks`)
get one `audio::CaptureRecord` per packet: its count and size, the source's stamp,
where the timeline placed it, the device's measured rate and, unless it
was stale, when its encode ended and what was sent. A device output's
`DeviceHooks` (`DeviceOutput::hooks`) get one `ApplyRecord` per state its
sink applies: when it was due, the step's anchor stamp with its first
state, how long `apply` took and what it was given. `ActionHooks` (chunk
received and scheduled with their latencies, the trajectory, each state
realized, the lead loop's observations) are set on the builder. The SDK
keeps no counts of its own: a host counts what it wants from the records.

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

Nothing of the platform is linked: no capture backend, no input
injection, no system TLS store (every dial pins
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
the host needs no event loop of its own. A session's calls and the
pushes are safe from any of the host's threads; a connection is used
from one at a time. Three calls block until the runtime is done —
`sdk_connect`, `sdk_session_join`, and `sdk_session_free`, which waits
for the session's threads and the `on_closed` callbacks — so none is
made from `on_closed`, which runs on the runtime's threads: there it
panics, and a panic at the C boundary aborts. `apply` runs on the
session's actions thread, and `destroy` there or, for a sink that never
ran, on the host's thread in the call that drops it: from either,
`sdk_session_join` and `sdk_session_free` would wait for the thread
they are on. From a callback, hand such a call to a thread of the
host's. `sdk_connect` gives a connection, which the host
binds to; `sdk_session_start` takes it and gives the session, a handle
until `sdk_session_free`:

```c
sdk_target target = { .addr = addr, .token = token, .cert_pem = cert_pem };
char *error = NULL;
sdk_connection *conn = sdk_connect(&target, &error);          /* NULL and `error` on failure */

size_t n = sdk_connection_stream_count(conn);                 /* the table's size; the first stream paces the decisions */
sdk_stream stream;
sdk_connection_stream(conn, 0, &stream);                      /* one entry: name, modality, width/height or channels, sample_rate */

/* ... bind sources and the sinks (below) ... */

sdk_session *session = sdk_session_start(conn, &error);       /* checks what is bound, takes conn; NULL and `error` on failure */
sdk_session_on_closed(session, on_closed, ctx);               /* a callback when it ends, or: */
char *reason = NULL;
sdk_session_join(session, &reason);                           /* block until it ends, and why */
sdk_string_free(reason); sdk_string_free(error);
sdk_session_free(session);
```

`sdk_session_close(session, reason)` ends it from the host's side: the
loops are told to stop and the connection is closed before it returns.
The strings the library hands out are the host's to free with
`sdk_string_free`: the `error` of `sdk_connect` and `sdk_session_start`,
and `sdk_session_join`'s `reason`. The rest are borrowed: the names in
`sdk_stream` and `sdk_device` last until the connection is freed or
its start fails, or until the session started on it is freed, and
`on_closed`'s `reason` lasts for the
callback only (copy it there if it is wanted later). Nothing runs before
`sdk_session_start`: `sdk_connect` dials, the `sdk_set_*` calls bind on
the connection, and the start checks the bindings against what the
server declared. It consumes the connection whatever it returns; one
that is never started is freed with `sdk_connection_free`. A connection
is used from one thread at a time; a session's functions from any.
The reason a session ended with is the server's when the server closed,
`closed locally` when the host did, and otherwise what ended it: a
source or a sink that failed, a lost connection, a server gone silent
or one that broke the protocol, a loop that panicked. A source the host
was given is freed by the host whatever became of the connection.

### Sources in C: pushing

A C host does not implement the traits; it pushes, and the library holds
the Rust side of each source:

```c
/* The table lists the streams in the server's order, each with its modality;
   bind by name, picking each kind out. */
sdk_video_source *video = NULL;
for (size_t i = 0; i < n && video == NULL; i++) {
    if (sdk_connection_stream(conn, i, &stream) == SDK_OK && stream.modality == SDK_MODALITY_VIDEO) {
        sdk_set_video_source(conn, stream.name, &video);   /* SDK_INVALID: no such stream, not video, or no encoder */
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
    if (sdk_connection_stream(conn, i, &stream) == SDK_OK && stream.modality == SDK_MODALITY_AUDIO) {
        sdk_set_audio_source(conn, stream.name, &audio);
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

### The sinks in C: a vtable per device

```c
static int32_t apply(void *ctx, const uint32_t *buttons, size_t n_buttons,
                     const sdk_axis *axes, size_t n_axes) {
    /* buttons: the usages the device holds, all of them (HID extended
     * usages, the page in the high 16 bits). axes[i].usage with
     * axes[i].count: how far the axis has moved since the sinks were set. */
    return SDK_OK;                     /* or a negative code for a failure */
}

size_t n = sdk_connection_device_count(conn);
for (size_t i = 0; i < n; i++) {           /* a sink for every device the model has */
    sdk_device device;
    sdk_connection_device(conn, i, &device);   /* name, kind, axes */
    sdk_device_sink sink = { .ctx = ctx_for(&device), .apply = apply, .destroy = destroy };
    sdk_set_device_sink(conn, device.name, sink);
}
```

`apply` runs on the session's thread, one device state at a time, with the
same contract as the Rust trait: the host makes the edges from what it
held and moves each axis by what its count moved, and a negative code is a
device that cannot go on, which ends the session. `destroy(ctx)` runs
when the session ends; release whatever is still down there. Every device
must have a sink by `sdk_session_start`, which refuses a device left out
or a name that is no device's; sinks that are refused are destroyed.

`crates/policy_sdk_ffi/examples/synthetic.c` is a whole client along these
lines: it connects with a grant from the command line, pushes random frames
at 60 Hz, prints each device state and waits for the end. Build it after the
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

Not in the C API yet: codec choice, the hooks, and a pulled video source
(the library asks the host at each tick). Each is a follow-up; the Rust
API has them.

## Where things are

| Module | What |
|---|---|
| `session` | `Session`, `SessionBuilder`, `StreamInput`, `Video`, `Audio`, `DeviceOutput`, `SessionError`, `IoError`, `LinkError`, `Target`, `ConnectError`, `BindError`, `CloseReason`, `Dispatcher`; the binds, the threads and the supervisor |
| `video` | `VideoSource`, `VideoFrame`, `VideoFormat`, `GrabError`, `LatestFrame`, `VideoEncoder`, `Rgb24`, `H264Encoder`, `EncodeError`, `VideoHooks`, `CaptureRecord`, `FrameRecord`; the per-stream video loop |
| `audio` | `AudioSource`, `AudioPacket`, `AudioFormat`, `NextError`, `ring` with `RingSource`, `RingFeed`, `PushError`, `depth`, `AudioEncoder`, `Pcm32`, `Pcm16`, `EncodeError`, `AudioHooks`, `CaptureRecord`, `EncodedRecord`; the per-stream audio loop and its timeline |
| `input` | `DeviceSink`, `ActionHooks`, `DeviceHooks`, `ApplyRecord`; the scheduler |
| `lead` | The lead loop: how far ahead of the server's decisions the ticks run |
| `clock` | The client's clock and the session's |
| `packet` | `Payload`, `StreamSink`, `Sent`: what a loop hands the wire, and what the sink wrote |
| `transport` | `connect`, `Connection`, `SessionSpec`, `Sender`, `Receiver`, `Step`, `RecvError`: the connection under a session, and `transport::reliable` beside it |

The wire itself is `policy_proto`, and so is the control vocabulary:
HID extended usages (`policy_proto::hid`).

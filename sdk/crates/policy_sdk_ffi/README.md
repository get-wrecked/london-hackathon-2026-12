# policy_sdk_ffi

The policy SDK's C ABI: a connection, then `policy_sdk::Session`, each
behind a handle, for a host that is not Rust (a game engine, a native
sim, a C program). One shared or static library, `libpolicy_sdk_ffi`, and
one header, `include/policy_sdk.h`, generated from `src/` and checked in.

```c
sdk_connection* conn = sdk_connect(&target, &error);        /* the grant: addr, token, cert_pem */
size_t n = sdk_connection_stream_count(conn);               /* the table, one entry at a time: */
sdk_stream stream; sdk_connection_stream(conn, 0, &stream); /* name, modality, format, rate */
sdk_video_source* video; sdk_set_video_source(conn, "video", &video);
sdk_audio_source* audio; sdk_set_audio_source(conn, "audio", &audio);
size_t n_devices = sdk_connection_device_count(conn);       /* the model's devices: */
for (size_t i = 0; i < n_devices; i++) {                    /* a sink for every one, by its name */
    sdk_device device; sdk_connection_device(conn, i, &device); /* name, kind, axes */
    sdk_set_device_sink(conn, device.name, sink_for(&device));
}
sdk_session* session = sdk_session_start(conn, &error);     /* checks what is bound, takes conn, starts the loops */
/* ... push frames (sdk_video_push) and packets (sdk_audio_push) from the host's own threads ... */
sdk_session_join(session, &reason);                          /* or sdk_session_on_closed */
sdk_video_source_free(video); sdk_audio_source_free(audio); sdk_session_free(session);
```

- The library owns one tokio runtime, started on first use; the session's
  tasks run on it. `sdk_video_push` is safe from any thread; `sdk_audio_push`
  from one thread at a time, the device's callback included: it never
  blocks, never allocates and takes no lock. The sink's `apply` is called
  from the session's thread, one device state at a time.
- Every stamp is a reading of the platform's own monotonic clock, as the
  host already has it: `QueryPerformanceCounter` ticks on Windows (what
  DXGI's present statistics report and `FPlatformTime::Cycles64` reads; a
  WASAPI position is in 100 ns units, `ticks = position * frequency /
  10000000` in 128-bit arithmetic, as the product overflows 64 bits two days
  after boot), `clock_gettime(CLOCK_MONOTONIC)` nanoseconds on Linux,
  `mach_absolute_time` ticks on macOS. The host pairs nothing with wall
  time: the session does, once. Every push copies, once.
- Nothing runs until `sdk_session_start`: `sdk_connect` dials, the
  `sdk_set_*` calls bind on the connection, and the start checks the
  bindings against what the server declared (every device a sink, the
  first stream a source, no name twice) and starts the loops. The two
  source calls answer `SDK_INVALID` at once for a stream that is not in
  the table or is of the other kind, having no source to make for it;
  everything else is the start's to refuse. The start consumes the
  connection: it gives the session, or null with the cause in `error`,
  the connection closed. A connection that is never started is freed
  with `sdk_connection_free`. A connection is used from one thread at a
  time; a session's functions from any.
- `sdk_session_close` tells the loops to stop and closes the connection
  before it returns.
- Freeing a source while the session stands ends it, and the session with
  it (`sdk_session_join`'s reason says so).

`examples/synthetic.c` is a whole client: it connects with a grant given on
the command line, pushes random frames at 60 Hz on the server's first video
stream, prints each device state the model's steps bring, and waits for
the session to end. Build it after `cargo build -p policy_sdk_ffi`:

```sh
cc -std=c11 -I include examples/synthetic.c -L ../../target/debug -lpolicy_sdk_ffi -o synthetic
./synthetic <addr> <token> <cert.pem>
```

A test compiles it against the header, so the two stay in step.

Regenerate the header after changing the API:
`POLICY_SDK_UPDATE_HEADER=1 cargo test -p policy_sdk_ffi header_up_to_date`.
Controls are HID extended usages (the page in the high 16 bits): the
wire's own vocabulary, so there is no key table to keep in step. A sink
is one device's (`sdk_connection_device`), and is given the device's state:
the usages it holds, and each of its axes with a count, the deltas summed
since the sinks were set. The host makes the edges from what it held, and
moves each axis by what its count moved.

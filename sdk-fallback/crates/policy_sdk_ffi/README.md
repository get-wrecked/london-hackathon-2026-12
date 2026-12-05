# policy_sdk_ffi

The policy SDK's C ABI: `policy_sdk::Session` behind a handle, for a host
that is not Rust (a game engine, a native sim, a C program). One shared or
static library, `libpolicy_sdk_ffi`, and one header, `include/policy_sdk.h`,
generated from `src/` and checked in.

```c
sdk_session* session = sdk_connect(&target, &error);        /* the grant: addr, token, cert_pem */
size_t n = sdk_session_stream_count(session);               /* the table, one entry at a time: */
sdk_stream stream; sdk_session_stream(session, 0, &stream); /* name, modality, format, rate */
sdk_video_source* video; sdk_set_video_source(session, "video", &video);
sdk_audio_source* audio; sdk_set_audio_source(session, "audio", &audio);
sdk_set_actions_sink(session, (sdk_actions_sink){ ctx, apply, destroy });
/* ... push frames (sdk_video_push) and packets (sdk_audio_push) from the host's own threads ... */
sdk_session_join(session, &reason);                          /* or sdk_session_on_closed */
sdk_video_source_free(video); sdk_audio_source_free(audio); sdk_session_free(session);
```

- The library owns one tokio runtime, started on first use; the session's
  tasks run on it. `sdk_video_push` is safe from any thread; `sdk_audio_push`
  from one thread at a time, the device's callback included: it never
  blocks, never allocates and takes no lock. The sink's `apply` is called
  from the session's thread, one edge at a time.
- Every stamp is a reading of the platform's own monotonic clock, as the
  host already has it: `QueryPerformanceCounter` ticks on Windows (what
  DXGI's present statistics report and `FPlatformTime::Cycles64` reads; a
  WASAPI position is in 100 ns units, `ticks = position * frequency /
  10000000` in 128-bit arithmetic, as the product overflows 64 bits two days
  after boot), `clock_gettime(CLOCK_MONOTONIC)` nanoseconds on Linux,
  `mach_absolute_time` ticks on macOS. The host pairs nothing with wall
  time: the session does, once. Every push copies, once.
- Freeing a source while the session stands ends it, and the session with
  it (`sdk_session_capture_error` says so).

`examples/synthetic.c` is a whole client: it connects with a grant given on
the command line, pushes random frames at 60 Hz on the server's first video
stream, prints the edges the model injects, and waits for the session to
end. Build it after `cargo build -p policy_sdk_ffi`:

```sh
cc -std=c11 -I include examples/synthetic.c -L ../../target/debug -lpolicy_sdk_ffi -o synthetic
./synthetic <addr> <token> <cert.pem>
```

A test compiles it against the header, so the two stay in step.

Regenerate the header after changing the API:
`POLICY_SDK_UPDATE_HEADER=1 cargo test -p policy_sdk_ffi header_up_to_date`.
Controls are HID extended usages (`sdk_action.usage`, the page in the high
16 bits) on the session's devices (`sdk_action.device`, an index): the
wire's own vocabulary, so there is no key table to keep in step.

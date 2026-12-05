# The GI policy SDK, for today's servers

The same kit as [`../sdk`](../sdk), built on the SDK that today's policy servers speak: the `biquette-04` model, with gi-remote **dev #99**. Use this folder if the organisers send you to `biquette-04`, or if `../sdk` stops with `handshake failed: ... another protocol shape`. [Which build](../README.md#which-build) in the main README says which goes with which.

It has the Python binding and its examples, `session.py` and the C library; not the Rust example or the mock, which are in `../sdk` only. The SDK here is gi-policy-server `bb0aed9`, 23 November. `demo.py` was run against biquette-04 on 4 December; `tidy_bot.py` shares its game with `../sdk`'s, which was run against the mock.

## Build and run

What you need is the same as for [`../sdk`](../sdk/README.md#build). From this folder:

```bash
cargo build --release -p policy_sdk_ffi
```

```bash
python3 session.py run --seconds 60 --instruction "Move right" -- python3 examples/python/demo.py
```

```bash
python3 session.py run --actions examples/python/tidy_actions.json --seconds 120 -- python3 examples/python/tidy_bot.py --show
```

`session.py` reads your key, and `GI_MODEL_ID` and `GI_REGION`, from the `.env` at the top of the repository. Its commands (`run`, `steer`, `reset`, `status`) are as in [`../sdk`](../sdk/README.md#with-gi).

## How it differs from `../sdk`

- **No start step.** A session runs as soon as it connects: bind the video source and the actions sink straight after `Session.from_env()`.
- **Input arrives as edges** from the SDK itself (a key down, a key up, a mouse move), in one sink for all devices. `apply` gets the same `Action` as in `../sdk`, except `device` is a number, not a name.
- **C:** [`crates/policy_sdk_ffi/include/policy_sdk.h`](crates/policy_sdk_ffi/include/policy_sdk.h) is this version's header; `sdk_connect` returns a running session, and `sdk_set_actions_sink` takes one sink.

Code written for one won't run on the other without those changes, so pick the folder that matches your model before you build much.

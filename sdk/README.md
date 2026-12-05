# The GI policy SDK

Put GI inside a game, a simulator or a tool of your own. Your program hands GI the pictures it draws, and gets back the model's keys and mouse as its own input: nothing on your screen is captured and nothing is typed into your computer. That is the difference from `gi-remote`, which watches a window and presses real keys.

> This SDK goes with the `london` model, and with gi-remote **dev #103** if you use both: see [Which build](../README.md#which-build) in the main README.

## What's here

| | What it is |
| --- | --- |
| [`session.py`](session.py) | Gets a session from GI and runs your program in it, with the grant in its environment. Also steers it, and runs the mock. Standard library only. |
| [`examples/python/`](examples/python) | [`gi_policy.py`](examples/python/gi_policy.py), the SDK from Python; [`demo.py`](examples/python/demo.py), the smallest whole integration; [`tidy_bot.py`](examples/python/tidy_bot.py), a game that directs GI itself. |
| [`examples/rust-custom/`](examples/rust-custom/src/main.rs) | The same small integration in Rust, the SDK's own language. |
| [`crates/policy_sdk_ffi/examples/synthetic.c`](crates/policy_sdk_ffi/examples/synthetic.c) | The same from C. The header is [`crates/policy_sdk_ffi/include/policy_sdk.h`](crates/policy_sdk_ffi/include/policy_sdk.h). |
| [`examples/mock-server/`](examples/mock-server/src/main.rs) | A stand-in policy server on your computer: build and test with no key and no network. |
| [`crates/`](crates) | The SDK: `policy_sdk` (Rust), `policy_sdk_ffi` (its C library) and `policy_proto` (the wire). From gi-policy-server `9ea5f33`, 4 December. |

## Build

You need:

| | How |
| --- | --- |
| The newest stable Rust | <https://rustup.rs>, or `rustup update`. The crates use features as recent as Rust 1.95 |
| A C compiler | macOS: `xcode-select --install`. Windows: Visual Studio Build Tools, "Desktop development with C++". Linux: `build-essential` |
| Python 3.9 or newer | For `session.py` and the Python examples. On Windows the command may be `py` |
| nasm (recommended) | macOS: `brew install nasm`. Windows: `winget install NASM.NASM`. Linux: `sudo apt install nasm`. Without it the build still works and says `nasm not found`, but video encoding is slower |

Then, from this folder:

```bash
cargo build --release
```

The first build takes a few minutes. It makes the C library (`target/release/libpolicy_sdk_ffi.dylib`, `.so`, or `policy_sdk_ffi.dll` on Windows), the Rust example and the mock.

## Try it offline first

The mock speaks the real protocol, so your program can't tell the difference. It plays a fixed script instead of a model: W, D, S and A for a second each, the mouse drifting, a click and a wheel notch every few seconds. No key, no network:

```bash
python3 session.py mock --seconds 20 -- python3 examples/python/demo.py
```

You should see the streams and devices, then a white square that the script moves around, printed once a second. Lines marked `[mock]` are the mock's own. Get your plumbing right here (frames going out, input arriving, a clean end), then move to a real session.

Steering does nothing with the mock: it has no session to steer.

## With GI

You need your key in the `.env` at the top of the repository (the main README's step 5), with `GI_MODEL_ID=london` and `GI_REGION=europe-west2` in the same file, as `.env.example` has them. `session.py` reads all three, the way gi-remote does, and prints which file the key came from.

```bash
python3 session.py run --seconds 60 --instruction "Move right" -- python3 examples/python/demo.py
```

`run` creates a session, starts your command with the grant in its environment, and ends the session when the command exits, after `--seconds`, or on Ctrl-C. Your command gets:

| Variable | What it is |
| --- | --- |
| `POLICY_ADDR`, `POLICY_TOKEN`, `POLICY_SERVER_TLS_CERT` | The grant: the server's address, a token that admits one connection, and the path of the certificate to pin |
| `GI_SESSION_ID`, `GI_API_BASE`, `GI_API_KEY` | So your program can steer its own session |

Other options: `--model`, `--region`, `--actions FILE` (your game's keys, a JSON list of `{"action": ..., "keys": [...]}`, as in [`tidy_actions.json`](examples/python/tidy_actions.json)), and `--instruction`, sent once your program has connected.

While it runs, from another terminal:

```bash
python3 session.py steer "Walk to the red ball"
```

`steer --clear` takes the instruction away, `reset` makes the model forget what it has seen, and `status` prints the session.

**A grant admits one connection.** Each run needs a new session, which `session.py run` makes for you.

## The examples

**Python.** Copy [`gi_policy.py`](examples/python/gi_policy.py) next to your game, and set `GI_SDK_LIB` to the library built above, here in the kit (`.../sdk/target/release/libpolicy_sdk_ffi.dylib`, or `.so`, or `policy_sdk_ffi.dll`). It needs only the standard library, and reads the key names from the kit the library is in, so keep the kit where it is. The shape of an integration:

```python
import gi_policy

with gi_policy.Session.from_env() as session:          # connected: nothing runs yet
    video = next(s for s in session.streams if s.modality == "video")
    source = session.video_source(video)
    session.set_actions_sink(game.apply, release=game.release)
    session.start()                                     # GI plays from here
    while source.push(game.render(video.width, video.height)) != gi_policy.CLOSED:
        game.step()
    print(session.join())
```

- **Frames** are tightly packed RGB8 at the stream's size (512×288 for GI's models today). Push whenever you draw; the session takes the newest at each tick.
- **Input** comes to `apply` one edge at a time: `Action(kind="button", name="KeyW", pressed=True)`, `kind="move"` with `dx` and `dy`, or `kind="axis"` (the wheel). Key names are `KeyboardEvent.code` names, mouse buttons `MouseLeft`, `MouseRight`. Return `False` to refuse a key your game doesn't use: it isn't held, and comes again while GI holds it. `apply` runs on the session's thread, so guard your state with a lock.
- **Steering** from inside the game: `gi_policy.Steer().send("Pick up the red ball")` returns at once and sends the newest text in the background. [PROMPTS.md](../PROMPTS.md) has how to word and time it, and what makes a game easy for GI.

[`tidy_bot.py`](examples/python/tidy_bot.py) is the director pattern from [`../tidy-bot`](../tidy-bot) built into a game: it knows the moment a ball is picked up, so it sends the next step's instruction then, with nothing to poll. It also draws only the step's ball or bin in colour and the rest grey, which took balls in the right bin from 64% to 95% on `london` (`--no-highlight` turns it off, to compare).

```bash
python3 session.py run --actions examples/python/tidy_actions.json --seconds 120 -- python3 examples/python/tidy_bot.py --show
```

`--show` opens a window with what GI sees (needs tkinter); `--no-director` leaves the instruction alone, to compare.

**Rust.** The SDK's own language, with no C in between:

```bash
python3 session.py mock --seconds 20 -- target/release/gi-example-custom
```

Each of the model's devices gets a sink, which is given the device's whole state: every key held, and each axis as a running count. The [crate's README](crates/policy_sdk/README.md) is the full guide.

In a project of your own, depend on the crates here by path (the crate's README gives `git` lines for a repository you can't reach):

```toml
[dependencies]
policy_sdk = { path = "../london-hackathon-2026-12/sdk/crates/policy_sdk" }
policy_proto = { path = "../london-hackathon-2026-12/sdk/crates/policy_proto" }
tokio = { version = "1", features = ["rt-multi-thread", "macros", "sync", "time"] }
```

**C.** Build the example against the library, then run it in a terminal (it prints as it goes, and Ctrl-C ends it):

```bash
cc -std=c11 -I crates/policy_sdk_ffi/include crates/policy_sdk_ffi/examples/synthetic.c -L target/release -lpolicy_sdk_ffi -Wl,-rpath,"$PWD/target/release" -o synthetic
```

```bash
python3 session.py mock -- sh -c './synthetic "$POLICY_ADDR" "$POLICY_TOKEN" "$POLICY_SERVER_TLS_CERT"'
```

That is for macOS and Linux; on Windows, link `target/release/policy_sdk_ffi.dll.lib` and put the DLL beside the program.

## How a session goes

1. **A session** is a policy server reserved for you. `POST /v1/sessions` returns its grant: an address, a one-time token and a certificate. `session.py run` does this and ends the session after (`DELETE /v1/sessions/{id}`).
2. **Connect** with the grant. The server says what the model reads (its streams: video, audio) and what it drives (its devices: a keyboard, a mouse).
3. **Bind** a source to the first video stream, which paces the model, and a sink to every device. An audio stream you leave unbound is filled with silence.
4. **Start.** From here the session sends your frames and brings each device to the model's states, about ten a second.
5. **Steer** at any time with `PATCH /v1/sessions/{id}/params` and `{"instructions": "..."}`. Before your program has connected the API answers 409; `session.py` and `Steer` try again.
6. **End** by closing the session, or the server ends it; `join()` says how.

## Troubleshooting

| What you see | What it means | What to do |
| --- | --- | --- |
| `handshake failed: ... another protocol shape` | The model you asked for speaks a different protocol from this SDK. | Put `GI_MODEL_ID=london` in `.env`, or pass `--model london`. |
| `libpolicy_sdk_ffi... not found` | The C library isn't built, or is somewhere else. | `cargo build --release` here, or set `GI_SDK_LIB` to the library's path. |
| `No GI API key` | No key in the environment or the nearest `.env`. | Put `GI_API_KEY=` in the `.env` at the top of the repository, and run from inside the repository. |
| The session starts but GI does nothing | Every step is arriving too late: the round trip to the server is over about 100 ms. | Ask for a region near you: `--region europe-west2`, or `GI_REGION=europe-west2` in `.env`. |
| `The mock did not start` | Port 4433 is taken. | `python3 session.py mock --port 4434 -- ...` |
| `nasm not found` while building | A warning, not an error. | Install nasm for faster encoding, or ignore it. |

"""The GI policy SDK from Python: ctypes over its C library (crates/policy_sdk_ffi).

Build the library once, from the sdk folder:

    cargo build --release -p policy_sdk_ffi

The library is found in this folder's build output; GI_SDK_LIB names it when
this file is copied somewhere else. Only the standard library is needed.

    with Session.from_env() as session:          # connected: nothing runs yet
        video = next(s for s in session.streams if s.modality == "video")
        source = session.video_source(video)
        session.set_actions_sink(on_action)      # every device the model has
        session.start()                          # the policy runs from here
        while source.push(rgb_bytes) != CLOSED:
            ...
        print(session.join())

This is for the SDK in this folder (gi-policy-server 9ea5f33, December 4),
which the new policy servers speak. The model gives each device's whole state
(the keys held, the axes' counts); this file turns it into the press, release
and move edges a game usually wants.

`Steer` changes the session's instruction from inside the program, without
holding up the game: the in-game director in tidy_bot.py uses it.
"""

import ctypes
import json
import os
import queue
import re
import sys
import threading
import time
import traceback
import urllib.error
import urllib.request
from ctypes import (CFUNCTYPE, POINTER, Structure, byref, c_bool, c_char_p, c_int, c_int32,
                    c_int64, c_size_t, c_uint16, c_uint32, c_uint64, c_void_p)
from pathlib import Path
from typing import Callable, NamedTuple, Optional

_SDK = Path(__file__).resolve().parents[2]
_LIBRARY = {"darwin": "libpolicy_sdk_ffi.dylib", "win32": "policy_sdk_ffi.dll"}.get(
    sys.platform, "libpolicy_sdk_ffi.so")


def _library() -> Path:
    path = Path(os.environ.get("GI_SDK_LIB") or _SDK / "target" / "release" / _LIBRARY)
    if not path.is_file():
        raise ImportError(f"{path} not found. Build it from the sdk folder with: "
                          "cargo build --release -p policy_sdk_ffi (or set GI_SDK_LIB)")
    return path


_lib = ctypes.CDLL(str(_library()))

# What a push returns. A push the library calls invalid raises ValueError.
OK, DROPPED, CLOSED = 0, 1, -1
_INVALID, _FAILED = -2, -3

# Axes a device may have, by HID usage: generic desktop X, Y and wheel.
_X, _Y, _WHEEL = 0x00010030, 0x00010031, 0x00010038

# HID usage names, as the protocol names them: 0x0007001A is "KeyW".
# From crates/policy_proto/src/hid/names.rs, the protocol's own table.
# Found beside this file in the kit, or, for a copy elsewhere, in the kit the
# library GI_SDK_LIB names was built in (<kit>/target/release/<library>).
def _names_rs() -> Optional[Path]:
    kits = [_SDK]
    if os.environ.get("GI_SDK_LIB"):
        kits.append(Path(os.environ["GI_SDK_LIB"]).resolve().parents[2])
    for kit in kits:
        path = kit / "crates" / "policy_proto" / "src" / "hid" / "names.rs"
        if path.is_file():
            return path
    print("gi_policy: no crates/policy_proto/src/hid/names.rs found, so keys come as "
          "numbers (0x0007001a) and not names (KeyW). Keep GI_SDK_LIB pointing into the kit.",
          file=sys.stderr)
    return None


_NAMES_RS = _names_rs()
USAGE_NAMES = {int(code, 16): name for code, name in
               re.findall(r'\((0x[0-9a-fA-F]+), "(\w+)"\)', _NAMES_RS.read_text())} \
    if _NAMES_RS else {}
USAGES = {name: usage for usage, name in USAGE_NAMES.items()}


class Device(NamedTuple):
    """One of the model's output devices: a keyboard (kind 0x00010006), a mouse
    (0x00010002). `axes` are its axes' HID usages."""
    name: str
    kind: int
    axes: tuple


class Stream(NamedTuple):
    """One stream the model reads: width and height for video, channels for audio."""
    name: str
    modality: str
    width: int
    height: int
    channels: int
    sample_rate: int


class Action(NamedTuple):
    """One edge of the policy's input.

    kind "button": the key or mouse button `name` (usage `usage`) went down or
        up, by `pressed`. Keys are named as KeyboardEvent.code names them:
        "KeyW", "Space", "ArrowUp"; mouse buttons "MouseLeft", "MouseRight"...
    kind "move": the mouse moved by `dx`, `dy` counts.
    kind "axis": another axis (`name` "Wheel": + up) moved by `delta`.

    `device` is the name of the model's device it came from.
    """
    kind: str
    device: str
    usage: int
    name: str
    pressed: bool
    dx: int
    dy: int
    delta: int


class _Target(Structure):
    _fields_ = [("addr", c_char_p), ("token", c_char_p), ("cert_pem", c_char_p)]


class _Stream(Structure):
    _fields_ = [("name", c_char_p), ("modality", c_int), ("width", c_uint32), ("height", c_uint32),
                ("channels", c_uint16), ("sample_rate", c_uint32), ("period_ns", c_int64)]


class _Device(Structure):
    _fields_ = [("name", c_char_p), ("kind", c_uint32), ("axes", POINTER(c_uint32)),
                ("n_axes", c_size_t)]


class _Axis(Structure):
    _fields_ = [("usage", c_uint32), ("count", c_int32)]


_APPLY = CFUNCTYPE(c_int32, c_void_p, POINTER(c_uint32), c_size_t, POINTER(_Axis), c_size_t)
_DESTROY = CFUNCTYPE(None, c_void_p)


class _DeviceSink(Structure):
    _fields_ = [("ctx", c_void_p), ("apply", _APPLY), ("destroy", _DESTROY)]


class _VideoFrame(Structure):
    _fields_ = [("width", c_uint32), ("height", c_uint32), ("stride", c_uint32),
                ("data", c_char_p), ("len", c_size_t), ("at", c_int64)]


class _AudioPacket(Structure):
    _fields_ = [("samples", c_char_p), ("frames", c_uint32), ("at", c_int64),
                ("discontinuity", c_bool)]


def _declare(name, restype, *argtypes):
    function = getattr(_lib, name)
    function.restype = restype
    function.argtypes = argtypes


_declare("sdk_string_free", None, c_void_p)
_declare("sdk_connect", c_void_p, POINTER(_Target), POINTER(c_void_p))
_declare("sdk_connection_stream_count", c_size_t, c_void_p)
_declare("sdk_connection_stream", c_int32, c_void_p, c_size_t, POINTER(_Stream))
_declare("sdk_connection_device_count", c_size_t, c_void_p)
_declare("sdk_connection_device", c_int32, c_void_p, c_size_t, POINTER(_Device))
_declare("sdk_connection_free", None, c_void_p)
_declare("sdk_session_start", c_void_p, c_void_p, POINTER(c_void_p))
_declare("sdk_session_close", c_int32, c_void_p, c_char_p)
_declare("sdk_session_join", c_int32, c_void_p, POINTER(c_void_p))
_declare("sdk_session_free", None, c_void_p)
_declare("sdk_set_device_sink", c_int32, c_void_p, c_char_p, _DeviceSink)
_declare("sdk_set_video_source", c_int32, c_void_p, c_char_p, POINTER(c_void_p))
_declare("sdk_video_push", c_int32, c_void_p, POINTER(_VideoFrame))
_declare("sdk_video_source_free", None, c_void_p)
_declare("sdk_set_audio_source", c_int32, c_void_p, c_char_p, POINTER(c_void_p))
_declare("sdk_audio_push", c_int32, c_void_p, POINTER(_AudioPacket))
_declare("sdk_audio_source_free", None, c_void_p)


# Every stamp handed to the SDK is the platform's own monotonic clock, in its
# own unit: mach_absolute_time ticks on macOS, CLOCK_MONOTONIC nanoseconds on
# Linux, QueryPerformanceCounter ticks on Windows.
if sys.platform == "darwin":
    _mach = ctypes.CDLL("/usr/lib/libSystem.B.dylib").mach_absolute_time
    _mach.restype = c_uint64

    def clock_now() -> int:
        return int(_mach())
elif sys.platform == "win32":
    _qpc = ctypes.windll.kernel32.QueryPerformanceCounter

    def clock_now() -> int:
        ticks = c_int64()
        _qpc(byref(ticks))
        return ticks.value
else:
    def clock_now() -> int:
        return time.clock_gettime_ns(time.CLOCK_MONOTONIC)


def _take_string(pointer: c_void_p) -> str:
    text = ctypes.string_at(pointer).decode(errors="replace")
    _lib.sdk_string_free(pointer)
    return text


def _checked(code: int, what: str) -> int:
    if code in (_INVALID, _FAILED):
        raise ValueError(f"{what} was refused ({code})")
    return code


class VideoSource:
    """The video stream's slot: each push replaces the picture the session samples."""

    def __init__(self, handle: c_void_p, stream: Stream):
        self._handle, self._stream = handle, stream

    def push(self, pixels, at: Optional[int] = None) -> int:
        """Hand over a picture: tightly packed RGB8 at the stream's size. Pushing
        before `start` is fine: the session samples the newest once it runs.

        `at` is when it was true, on `clock_now()`'s clock; now when omitted.
        Returns OK, or CLOSED once the session is over.
        """
        pixels = bytes(pixels)
        width, height = self._stream.width, self._stream.height
        frame = _VideoFrame(width, height, width * 3, pixels, len(pixels),
                            clock_now() if at is None else at)
        return _checked(_lib.sdk_video_push(self._handle, byref(frame)), "the frame")


class AudioSource:
    """The audio stream's queue: packets go out in the order pushed."""

    def __init__(self, handle: c_void_p, stream: Stream):
        self._handle, self._stream = handle, stream

    def push(self, samples, at: int, discontinuity: bool = False) -> int:
        """Hand over one packet: whole frames of interleaved float32 in the stream's
        rate and channels. `at` is when its first sample was captured, on
        `clock_now()`'s clock. Push from one thread. Returns OK, DROPPED when the
        queue is full, or CLOSED once the session is over.
        """
        samples = bytes(samples)
        channels = self._stream.channels
        if len(samples) % (4 * channels):
            raise ValueError(f"{len(samples)} bytes is not whole frames of {channels} float32s")
        packet = _AudioPacket(samples, len(samples) // (4 * channels), at, discontinuity)
        return _checked(_lib.sdk_audio_push(self._handle, byref(packet)), "the packet")


class Session:
    """One connection to a policy server, from the grant to `free`.

    Connected, it has the server's streams and devices; nothing runs until
    `start`, so bind the sources and the sink first. A grant admits one
    connection: another run needs another session.
    """

    def __init__(self, addr: str, token: str, cert_pem: str):
        """Dial with a grant; blocks for the connect and raises when it fails."""
        target = _Target(addr.encode(), token.encode(), cert_pem.encode())
        error = c_void_p()
        self._connection = _lib.sdk_connect(byref(target), byref(error))
        if not self._connection:
            raise ConnectionError(_take_string(error) if error else "the connect failed")
        self._session = None
        self._video, self._audio, self._callbacks = [], [], []
        self.streams = self._streams()
        self.devices = self._devices()

    @classmethod
    def from_env(cls) -> "Session":
        """The grant `session.py run` puts in the environment."""
        cert_pem = Path(os.environ["POLICY_SERVER_TLS_CERT"]).read_text()
        return cls(os.environ["POLICY_ADDR"], os.environ["POLICY_TOKEN"], cert_pem)

    def _streams(self) -> list:
        """The streams the model reads, in the server's order. The first is the
        one the model paces on: it must be fed."""
        streams = []
        for index in range(_lib.sdk_connection_stream_count(self._connection)):
            raw = _Stream()
            _checked(_lib.sdk_connection_stream(self._connection, index, byref(raw)), "the stream")
            streams.append(Stream(raw.name.decode(), ("video", "audio")[raw.modality],
                                  raw.width, raw.height, raw.channels, raw.sample_rate))
        return streams

    def _devices(self) -> list:
        """The model's output devices: each must be given a sink before `start`."""
        devices = []
        for index in range(_lib.sdk_connection_device_count(self._connection)):
            raw = _Device()
            _checked(_lib.sdk_connection_device(self._connection, index, byref(raw)), "the device")
            devices.append(Device(raw.name.decode(), raw.kind,
                                  tuple(raw.axes[i] for i in range(raw.n_axes))))
        return devices

    def _unstarted(self, what: str) -> None:
        if not self._connection:
            raise RuntimeError(f"{what} comes before start")

    def video_source(self, stream: Stream) -> VideoSource:
        """Feed a video stream by pushing. Once per stream, before `start`."""
        self._unstarted("binding a stream")
        handle = c_void_p()
        _checked(_lib.sdk_set_video_source(self._connection, stream.name.encode(), byref(handle)),
                 f"binding {stream.name}")
        self._video.append(handle)
        return VideoSource(handle, stream)

    def audio_source(self, stream: Stream) -> AudioSource:
        """Feed an audio stream by pushing. Once per stream, before `start`.
        Unbound, the server pads it with silence."""
        self._unstarted("binding a stream")
        handle = c_void_p()
        _checked(_lib.sdk_set_audio_source(self._connection, stream.name.encode(), byref(handle)),
                 f"binding {stream.name}")
        self._audio.append(handle)
        return AudioSource(handle, stream)

    def set_actions_sink(self, apply: Callable[[Action], Optional[bool]],
                         release: Optional[Callable[[], None]] = None) -> None:
        """Send the policy's input from every device to `apply`, one edge at a
        time. Once, before `start`.

        `apply` runs on the session's thread. Returning False refuses a press (a
        key the host ignores): it is not held, and comes again with the next
        state that holds it. Raising ends the session. `release` runs when the
        session ends: let go of what is held.
        """
        self._unstarted("the actions sink")
        for device in self.devices:
            self._bind(device, apply, release)

    def _bind(self, device: Device, apply, release) -> None:
        held = set()            # the presses `apply` took, as the device's usages
        counts = {}             # each axis's count at the last state

        def on_apply(_ctx, buttons, n_buttons, axes, n_axes):
            try:
                now = {buttons[i] for i in range(n_buttons)}
                for usage in sorted(held - now):
                    held.discard(usage)
                    apply(_edge("button", device.name, usage, False))
                for usage in sorted(now - held):
                    if apply(_edge("button", device.name, usage, True)) is not False:
                        held.add(usage)
                moved = {}
                for i in range(n_axes):
                    usage, count = axes[i].usage, axes[i].count
                    # The count wraps as an int32: the step is the short way round.
                    moved[usage] = (count - counts.get(usage, 0) + 2**31) % 2**32 - 2**31
                    counts[usage] = count
                dx, dy = moved.pop(_X, 0), moved.pop(_Y, 0)
                if dx or dy:
                    apply(Action("move", device.name, 0, "Move", False, dx, dy, 0))
                for usage, delta in moved.items():
                    if delta:
                        name = USAGE_NAMES.get(usage, "Wheel" if usage == _WHEEL else f"{usage:#010x}")
                        apply(Action("axis", device.name, usage, name, False, 0, 0, delta))
            except Exception:
                traceback.print_exc()
                return _FAILED
            return OK

        def on_destroy(_ctx):
            held.clear()
            if release is not None:
                release()

        callbacks = (_APPLY(on_apply), _DESTROY(on_destroy))
        # Kept until the session is freed: the library calls them until then.
        self._callbacks.append(callbacks)
        _checked(_lib.sdk_set_device_sink(self._connection, device.name.encode(),
                                          _DeviceSink(None, *callbacks)),
                 f"the sink for {device.name}")

    def start(self) -> None:
        """Run the session: the bindings are checked against what the server
        declared (every device needs a sink, the first stream a source), and
        the policy plays from here. Raises when they do not fit."""
        self._unstarted("start")
        error = c_void_p()
        session = _lib.sdk_session_start(self._connection, byref(error))
        self._connection = None             # consumed, whatever came back
        if not session:
            raise RuntimeError(_take_string(error) if error else "the start failed")
        self._session = session

    def close(self, reason: str = "closed") -> None:
        """End the session from this side."""
        if self._session:
            _lib.sdk_session_close(self._session, reason.encode())

    def join(self) -> str:
        """Block until the session is over, and say how it ended: the server's
        reason, "closed locally", or what failed."""
        if not self._session:
            return "not started"
        reason = c_void_p()
        _lib.sdk_session_join(self._session, byref(reason))
        return _take_string(reason) if reason else ""

    def free(self) -> None:
        """Close the session if it still stands, wait for its threads, release it.
        Never from inside `apply` or `release`: it waits for the thread they run on."""
        if self._session:
            _lib.sdk_session_free(self._session)
            self._session = None
        if self._connection:
            _lib.sdk_connection_free(self._connection)
            self._connection = None
        for handle in self._video:
            _lib.sdk_video_source_free(handle)
        for handle in self._audio:
            _lib.sdk_audio_source_free(handle)
        self._video, self._audio, self._callbacks = [], [], []

    def __enter__(self) -> "Session":
        return self

    def __exit__(self, *_exc) -> None:
        self.free()


def _edge(kind: str, device: str, usage: int, pressed: bool) -> Action:
    return Action(kind, device, usage, USAGE_NAMES.get(usage, f"{usage:#010x}"), pressed, 0, 0, 0)


class Steer:
    """Change the session's instruction from inside the program, off the game's
    thread: `send` returns at once, and only the newest unsent text is sent.

    It uses the session `session.py run` made (GI_SESSION_ID, GI_API_BASE,
    GI_API_KEY in the environment). An instruction sent before the session's
    client has connected is refused (HTTP 409) and tried again.
    """

    def __init__(self):
        self._sid = os.environ.get("GI_SESSION_ID")
        self._api = os.environ.get("GI_API_BASE", "https://api.generalintuition.com").rstrip("/")
        self._key = os.environ.get("GI_API_KEY")
        self._pending: "queue.Queue[Optional[str]]" = queue.Queue()
        self.enabled = bool(self._sid and self._key)
        if self.enabled:
            threading.Thread(target=self._run, daemon=True).start()

    def send(self, text: Optional[str]) -> None:
        """Set the instruction (None clears it), soon."""
        if self.enabled:
            self._pending.put(text)

    def _run(self):
        while True:
            text = self._pending.get()
            while not self._pending.empty():        # newest wins
                text = self._pending.get()
            for _ in range(20):
                try:
                    self._patch(text)
                    break
                except urllib.error.HTTPError as error:
                    if error.code != 409:
                        print(f"[steer] HTTP {error.code}: {error.read()[:200]!r}", file=sys.stderr)
                        break
                except Exception as error:
                    print(f"[steer] {error}", file=sys.stderr)
                    break
                time.sleep(0.25)

    def _patch(self, text):
        request = urllib.request.Request(
            f"{self._api}/v1/sessions/{self._sid}/params", method="PATCH",
            data=json.dumps({"instructions": text}).encode())
        request.add_header("Authorization", f"Bearer {self._key}")
        request.add_header("Content-Type", "application/json")
        request.add_header("User-Agent", "gi-hackathon-sdk/1.0")
        urllib.request.urlopen(request, timeout=10).read()

"""A square the policy moves: the smallest whole integration, in Python.

The frames come from a buffer this program draws, and the policy's input goes
to this program's own state: nothing of the machine is captured or injected.

    cargo build --release -p policy_sdk_ffi
    python3 session.py run --seconds 30 --instruction "Move right" -- python3 examples/python/demo.py
"""

import threading
import time

import gi_policy

RENDER_HZ = 30
SQUARE = 24
SPEED = 4.0        # pixels a rendered frame while a key is held
MOVES = {"KeyW": (0, -1), "KeyS": (0, 1), "KeyA": (-1, 0), "KeyD": (1, 0),
         "ArrowUp": (0, -1), "ArrowDown": (0, 1), "ArrowLeft": (-1, 0), "ArrowRight": (1, 0)}


class Game:
    def __init__(self):
        self.x, self.y = 200.0, 120.0
        self.held = set()
        self.lock = threading.Lock()        # the policy's input arrives on the session's thread

    def apply(self, action: gi_policy.Action):
        with self.lock:
            if action.kind == "button" and action.name in MOVES:
                (self.held.add if action.pressed else self.held.discard)(action.name)
            elif action.kind == "move":
                self.x += action.dx
                self.y += action.dy
            elif action.kind == "button":
                print(action.name, "down" if action.pressed else "up")
            # Anything else (the wheel) is ignored. A press `apply` returns
            # False for is refused: not held, and offered again next state.

    def release(self):
        with self.lock:
            self.held.clear()

    def step(self):
        with self.lock:
            for key in self.held:
                self.x += SPEED * MOVES[key][0]
                self.y += SPEED * MOVES[key][1]

    def render(self, width: int, height: int) -> bytes:
        """The picture now: tightly packed RGB8 at the stream's size."""
        pixels = bytearray(b"\x10") * (width * height * 3)
        left, top = int(self.x) % width, int(self.y) % height
        row = b"\xff" * (min(SQUARE, width - left) * 3)
        for y in range(top, min(top + SQUARE, height)):
            start = (y * width + left) * 3
            pixels[start:start + len(row)] = row
        return bytes(pixels)


def main():
    game = Game()
    # The grant admits one connection: another run needs another session.
    with gi_policy.Session.from_env() as session:
        for stream in session.streams:
            print("stream:", stream)
        for device in session.devices:
            print("device:", device)
        # The first video stream paces the model, so it must be fed; the audio,
        # left unbound, is padded with silence by the server.
        video = next(s for s in session.streams if s.modality == "video")
        source = session.video_source(video)
        session.set_actions_sink(game.apply, release=game.release)
        session.start()         # bound: the policy plays from here
        rendered = 0
        try:
            while source.push(game.render(video.width, video.height)) != gi_policy.CLOSED:
                game.step()
                rendered += 1
                if rendered % RENDER_HZ == 0:
                    print(f"square at ({game.x:.0f}, {game.y:.0f}), holding {sorted(game.held)}")
                time.sleep(1 / RENDER_HZ)
        except KeyboardInterrupt:
            session.close()
        print("session over:", session.join())


if __name__ == "__main__":
    main()

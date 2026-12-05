"""Tidy Bot with the SDK: a game that feeds the policy its own frames, takes the
policy's keys as its own input, and directs it itself.

A robot sorts four coloured balls into the bin of their colour. W A S D move
it in screen directions. Walking into a ball picks it up; walking onto a bin's
mat with a ball puts it in.

The game is its own director: it knows the moment a ball is picked up or put
in, so it sends the next step's instruction then, with nothing to poll. The
rules it follows, from earlier tests of GI:

- one step an instruction, by colour, verb first: "Pick up the red ball",
  then "Carry the ball to the red bin";
- sent the moment the step changes;
- said again every four seconds, in a second wording;
- one target until that step is done;
- only the thing named is in colour: the other balls and bins are grey until
  it is their turn. This did the most: on london, in 90 s runs, 95% of balls
  went to the right bin (54 of 57), against 64% (16 of 25) with everything
  in colour.

    cargo build --release -p policy_sdk_ffi
    python3 session.py run --actions examples/python/tidy_actions.json --seconds 120 \\
        -- python3 examples/python/tidy_bot.py --show

--show opens a window with what the policy sees (tkinter; leave it off where
there is none). --no-director leaves the instruction alone, and
--no-highlight keeps everything in colour, to compare.
"""

import argparse
import math
import random
import sys
import threading
import time

import gi_policy

COLOURS = {"red": (229, 72, 77), "blue": (61, 139, 253), "yellow": (245, 196, 0), "green": (47, 191, 113)}
FLOOR, GRID = (233, 228, 218), (220, 214, 202)
BOT_R, BALL_R, BIN, MAT = 13, 8, 18, 15
SPEED = 120.0                         # pixels a second, at 512 wide
HZ = 30
GREY = (178, 174, 166)              # what is not the step's target
SAY_AGAIN = 4.0
MOVES = {"KeyW": (0, -1), "KeyS": (0, 1), "KeyA": (-1, 0), "KeyD": (1, 0),
         "ArrowUp": (0, -1), "ArrowDown": (0, 1), "ArrowLeft": (-1, 0), "ArrowRight": (1, 0)}


class Canvas:
    """A tightly packed RGB8 picture, with the few shapes the game needs."""

    def __init__(self, width, height, colour):
        self.w, self.h = width, height
        self.px = bytearray(bytes(colour) * (width * height))

    def rect(self, x0, y0, x1, y1, colour):
        x0, x1 = max(0, int(x0)), min(self.w, int(x1))
        if x1 <= x0:
            return
        row = bytes(colour) * (x1 - x0)
        for y in range(max(0, int(y0)), min(self.h, int(y1))):
            start = (y * self.w + x0) * 3
            self.px[start:start + len(row)] = row

    def disc(self, cx, cy, r, colour):
        for dy in range(-r, r + 1):
            y = int(cy) + dy
            if 0 <= y < self.h:
                half = int(math.sqrt(r * r - dy * dy))
                self.rect(cx - half, y, cx + half + 1, y + 1, colour)


class Tidy:
    def __init__(self, width, height):
        self.w, self.h = width, height
        self.lock = threading.Lock()            # the policy's input comes on the session's thread
        self.held = set()
        self.bot = [width / 2, height / 2]
        self.holding = None
        self.target = None                      # the colour of the step's ball or bin: the rest are grey
        self.sorted = self.wrong = self.picked = self.keys = 0
        names = list(COLOURS)
        random.shuffle(names)
        m = BIN + 10
        corners = [(m, m), (width - m, m), (m, height - m), (width - m, height - m)]
        self.bins = []
        for colour, (x, y) in zip(names, corners):
            mx = x + (1 if x < width / 2 else -1) * (BIN + MAT)
            my = y + (1 if y < height / 2 else -1) * (BIN + MAT)
            self.bins.append({"colour": colour, "x": x, "y": y, "mx": mx, "my": my})
        self.balls = []
        for colour in COLOURS:
            self.balls.append({"colour": colour, **self.spot()})
        self.background = self.draw_room()

    def spot(self):
        for _ in range(300):
            x = random.uniform(self.w * 0.22, self.w * 0.78)
            y = random.uniform(self.h * 0.2, self.h * 0.8)
            if math.dist((x, y), self.bot) > 60 and all(math.dist((x, y), (b["x"], b["y"])) > 40 for b in self.balls):
                return {"x": x, "y": y}
        return {"x": self.w * 0.7, "y": self.h / 2}

    # --- the policy's input --------------------------------------------------

    def apply(self, action):
        with self.lock:
            if action.kind == "button" and action.name in MOVES:
                if action.pressed:
                    self.held.add(action.name)
                    self.keys += 1
                else:
                    self.held.discard(action.name)
                return True
            return action.kind != "button"  # a key the game has no use for: refused

    def release(self):
        with self.lock:
            self.held.clear()

    # --- the game ------------------------------------------------------------

    def step(self, dt):
        with self.lock:
            mx = sum(MOVES[k][0] for k in self.held)
            my = sum(MOVES[k][1] for k in self.held)
        if mx or my:
            n = math.hypot(mx, my)
            scale = SPEED * self.w / 512 * dt / n
            self.bot[0] = min(self.w - BOT_R, max(BOT_R, self.bot[0] + mx * scale))
            self.bot[1] = min(self.h - BOT_R, max(BOT_R, self.bot[1] + my * scale))
        if not self.holding:
            for ball in self.balls:
                if math.dist(self.bot, (ball["x"], ball["y"])) < BOT_R + BALL_R:
                    self.holding = ball["colour"]
                    self.balls.remove(ball)
                    self.picked += 1
                    break
        else:
            for b in self.bins:
                if math.dist(self.bot, (b["mx"], b["my"])) < MAT + BOT_R * 0.5 or \
                        math.dist(self.bot, (b["x"], b["y"])) < BIN + BOT_R * 0.5:
                    if b["colour"] == self.holding:
                        self.sorted += 1
                    else:
                        self.wrong += 1
                    self.balls.append({"colour": self.holding, **self.spot()})
                    self.holding = None
                    break

    def draw_room(self):
        c = Canvas(self.w, self.h, FLOOR)
        for x in range(0, self.w, 32):
            c.rect(x, 0, x + 1, self.h, GRID)
        for y in range(0, self.h, 32):
            c.rect(0, y, self.w, y + 1, GRID)
        return bytes(c.px)

    def colour(self, colour, is_bin):
        """A ball's or bin's colour as drawn: grey unless it is the step's
        target (the bin while a ball is held, else the ball asked for).
        Everything is in colour when nothing is targeted."""
        if self.target is None:
            return COLOURS[colour]
        lit = is_bin == bool(self.holding) and colour == self.target
        return COLOURS[colour] if lit else GREY

    def render(self):
        c = Canvas(self.w, self.h, FLOOR)
        c.px[:] = self.background
        for b in self.bins:
            colour = self.colour(b["colour"], True)
            c.disc(b["mx"], b["my"], MAT, tuple(v + (255 - v) * 6 // 10 for v in colour))
            c.rect(b["x"] - BIN, b["y"] - BIN, b["x"] + BIN, b["y"] + BIN, colour)
            dark = tuple(v * 6 // 10 for v in colour)
            c.rect(b["x"] - BIN * 0.65, b["y"] - BIN * 0.65, b["x"] + BIN * 0.65, b["y"] + BIN * 0.65, dark)
        for ball in self.balls:
            c.disc(ball["x"] + 2, ball["y"] + 3, BALL_R, (205, 199, 188))
            c.disc(ball["x"], ball["y"], BALL_R, self.colour(ball["colour"], False))
        x, y = self.bot
        c.disc(x + 2, y + 3, BOT_R, (205, 199, 188))
        c.disc(x, y, BOT_R, (91, 100, 112))
        c.disc(x, y, int(BOT_R * 0.65), (201, 209, 219))
        if self.holding:
            c.disc(x, y - BOT_R - 6, BALL_R, COLOURS[self.holding])
        return bytes(c.px)

    def counts(self):
        return f"sorted {self.sorted}, wrong bin {self.wrong}, picked {self.picked}, keys {self.keys}"


class Director:
    """The game's own director: the instruction for the step it is at."""

    def __init__(self, game, steer, highlight=True):
        self.game, self.steer, self.highlight = game, steer, highlight
        self.target = None          # the ball asked for, until one is picked up
        self.words, self.said, self.last = None, 0, 0.0

    def next_step(self):
        g = self.game
        if g.holding:
            self.target = None
            return (f"Carry the ball to the {g.holding} bin", f"Drop the ball in the {g.holding} bin")
        if not any(b["colour"] == self.target for b in g.balls):
            nearest = min(g.balls, key=lambda b: math.dist(g.bot, (b["x"], b["y"])), default=None)
            self.target = nearest["colour"] if nearest else None
        if not self.target:
            return ("Walk around the room", "Walk around the room")
        return (f"Pick up the {self.target} ball", f"Move toward the {self.target} ball")

    def tick(self, now):
        words = self.next_step()
        if self.highlight:                          # light only what the step names
            g = self.game
            g.target = g.holding or self.target
        if words != self.words:                     # a new step: say it now
            self.words, self.said, self.last = words, 0, now
            self.steer.send(words[0])
            print(f"[director] {words[0]}", flush=True)
        elif now - self.last >= SAY_AGAIN:          # the same step: again, the other way
            self.said ^= 1
            self.last = now
            self.steer.send(words[self.said])


class Window:
    """What the policy sees, at twice its size, if tkinter is there."""

    def __init__(self, width, height):
        import tkinter
        self.tk = tkinter.Tk()
        self.tk.title("Tidy Bot: what the policy sees")
        self.label = tkinter.Label(self.tk)
        self.label.pack()
        self.header = f"P6 {width} {height} 255 ".encode()
        self.image = None

    def show(self, pixels):
        import tkinter
        self.image = tkinter.PhotoImage(data=self.header + pixels, format="PPM").zoom(2)
        self.label.configure(image=self.image)
        self.tk.update()


def main():
    parser = argparse.ArgumentParser(description="Tidy Bot, played by the policy through the SDK.")
    parser.add_argument("--show", action="store_true", help="open a window with what the policy sees")
    parser.add_argument("--no-director", action="store_true", help="leave the instruction alone")
    parser.add_argument("--no-highlight", action="store_true", help="keep every ball and bin in colour")
    args = parser.parse_args()

    with gi_policy.Session.from_env() as session:
        video = next(s for s in session.streams if s.modality == "video")
        game = Tidy(video.width, video.height)
        source = session.video_source(video)
        session.set_actions_sink(game.apply, release=game.release)
        session.start()
        steer = gi_policy.Steer()
        if not args.no_director and not steer.enabled:
            print("No session to steer (the mock has none; `session.py run` makes one): "
                  "playing without a director.", file=sys.stderr)
        director = None if args.no_director or not steer.enabled else Director(game, steer, not args.no_highlight)
        window = None
        if args.show:
            try:
                window = Window(video.width, video.height)
            except Exception as error:
                print(f"No window ({error}): playing without one.", file=sys.stderr)
        start = last = time.monotonic()
        reported = start
        try:
            while True:
                now = time.monotonic()
                game.step(now - last)
                last = now
                if director:
                    director.tick(now)
                frame = game.render()
                if source.push(frame) == gi_policy.CLOSED:
                    break
                if window:
                    window.show(frame)
                if now - reported >= 10:
                    reported = now
                    print(f"[{now - start:4.0f} s] {game.counts()}", flush=True)
                time.sleep(max(0.0, 1 / HZ - (time.monotonic() - now)))
        except KeyboardInterrupt:
            session.close("closed by the game")
        print("session over:", session.join() or "closed", flush=True)
        print("end:", game.counts(), flush=True)


if __name__ == "__main__":
    main()

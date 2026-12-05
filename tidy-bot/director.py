"""A director for Tidy Bot: it prompts GI one step at a time, the moment the
game's state says the step has changed.

    python3 director.py <gi-remote> <seconds> [state url]

One prompt for a whole task ("Pick up the balls and put each in the bin of
its colour") sorts at about chance. A director gets most balls into the right
bin, because it follows what earlier tests of GI found works:

- One step a prompt, named by colour, with the verb first: "Pick up the red
  ball", then "Carry the ball to the red bin".
- Sent at once when the step changes: a second late loses a third of the gain.
- Said again every few seconds, in a second wording so that it counts as a
  change: a standing prompt fades.
- One target until that step is done: switching the ball asked for every time
  another one comes nearer makes it dither.
- Only the target in colour. The page chooses the target, greys every other
  ball and bin, and reports it; the director names the same one.

The game tells the director where things stand: the page posts its state to
the server that serves it (`serve.py`), and the director reads it from there.
Any game can do the same with a few lines.

It prints each new step with the time, and the game's counts at the end."""
import json, math, subprocess, sys, time, urllib.request

gi_remote, seconds = sys.argv[1], float(sys.argv[2])
url = sys.argv[3] if len(sys.argv) > 3 else "http://127.0.0.1:5174/state"
SAY_AGAIN = 4.0     # seconds between saying the same step again
LOOK = 0.15         # seconds between reads of the game's state
STALE = 3.0         # a state older than this: the game has stopped reporting


def read_state():
    with urllib.request.urlopen(url, timeout=2) as r:
        return json.load(r)


def prompt(text):
    """Send `text` to GI. False, with the reason printed, when gi-remote did not
    take it: not there, not running, not ready, stuck, or the prompt refused."""
    try:
        done = subprocess.run([gi_remote, "prompt", text], stdout=subprocess.DEVNULL,
                              stderr=subprocess.PIPE, text=True, timeout=3)
    except subprocess.TimeoutExpired:   # gi-remote stuck: let the run go on
        print("       not sent: gi-remote took over 3 s to answer", flush=True)
        return False
    except OSError as error:            # no gi-remote at that path
        print(f"       not sent: {error}", flush=True)
        return False
    if done.returncode != 0:
        print(f"       not sent ({done.returncode}): {done.stderr.strip()[:200]}", flush=True)
    return done.returncode == 0


target = None       # the colour of the ball asked for, until one is picked up


def next_step(s):
    """The step the game is at, as two wordings of the same prompt."""
    global target
    if s.get("holding"):
        target = None
        c = s["holding"]
        return (f"Carry the ball to the {c} bin", f"Drop the ball in the {c} bin")
    if "target" in s:                       # the page chooses the ball, and lights it
        target = s["target"]
    balls = s.get("balls") or []
    if not any(b["colour"] == target for b in balls):
        # Choose the nearest ball, and keep to it until something is picked up.
        bx, by = s["bot"]["x"], s["bot"]["y"]
        target = min(balls, key=lambda b: math.hypot(b["x"] - bx, b["y"] - by))["colour"] if balls else None
    if not target:
        return ("Walk around the room", "Walk around the room")
    return (f"Pick up the {target} ball", f"Move toward the {target} ball")


start = time.time()
step, said, last = None, 0, 0.0
unread = False      # the state could not be read; said once, until it can again
stale = False       # the game stopped reporting; said once, until it reports again
while time.time() - start < seconds:
    try:
        s = read_state()
    except Exception as error:
        if not unread:
            print(f"       the game's state cannot be read yet ({error}); trying again", flush=True)
            unread = True
        time.sleep(1.0)
        continue
    if unread:
        print("       the game's state can be read again", flush=True)
        unread = False
    if "bot" not in s:                      # the page has not reported yet
        time.sleep(LOOK)
        continue
    if s.get("age", 0) > STALE:             # the page stopped: no prompts from old positions
        if not stale:
            print(f"       the game has not reported for {s['age']:.0f} s (its tab closed or hidden?); waiting", flush=True)
            stale = True
        time.sleep(1.0)
        continue
    if stale:
        print("       the game reports again", flush=True)
        stale, step = False, None           # say the step again, from what is true now
    words, now = next_step(s), time.time()
    if words != step:                       # a new step: say it now
        print(f"{now - start:5.1f}s  {words[0]}", flush=True)
        # Not sent: kept as no step, so the next look tries again.
        if prompt(words[0]):
            step, said, last = words, 0, now
        else:
            step = None
            time.sleep(1.0)
    elif now - last >= SAY_AGAIN:           # the same step: say it again, the other way
        if prompt(words[said ^ 1]):         # not sent: tried again at the next look
            said ^= 1
            last = now
        else:
            time.sleep(1.0)
    time.sleep(LOOK)

try:
    end = read_state()
    print("end:", json.dumps({k: end.get(k) for k in ("sorted", "wrong", "picked", "keys", "holding")}))
except Exception as error:
    print(f"end: the game's state could not be read ({error})")

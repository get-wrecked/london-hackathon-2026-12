# Tidy Bot: a director example

A small 3D game, and a **director**: a script that prompts GI one step at a time, as the game goes. Use it as the pattern for getting GI through a task of several steps in a game of your own.

A robot tidies four coloured balls into the bin of their colour. W, A, S and D move it in screen directions. Walking into a ball picks it up, and walking onto a bin's mat with a ball puts it in: no key does either.

| File | What it is |
| --- | --- |
| [`site/index.html`](site/index.html) | The game: one page, plain WebGL, nothing loaded from outside. |
| [`serve.py`](serve.py) | Serves the page on this computer only, and keeps the state the page reports. |
| [`director.py`](director.py) | Reads that state and sends GI the prompt for the step the game is at. |

## Run it

From the top of the repository. The first two commands keep running, so give each its own terminal, and run the rest in a third. Serve the game:

```bash
python3 tidy-bot/serve.py 5174
```

In a second terminal, start gi-remote on it, off the network, with a time limit:

```bash
gi-remote --web localhost:5174 --no-phone --max-minutes 5
```

In a third, tell GI the game's keys, and start it playing:

```bash
gi-remote actions set W="Move Forward" S="Move Backward" A="Move Left" D="Move Right"
```

```bash
gi-remote run --wait
```

Then direct it for two minutes:

```bash
python3 tidy-bot/director.py gi-remote 120
```

The director prints each new step as it sends it, and the counts at the end. It stops prompting, and says so, while the game has not reported for three seconds (its tab closed or hidden). `gi-remote quit` ends gi-remote; Ctrl-C ends the server.

- **Keep only one copy of the page open.** Every copy reports its state to the same server, so a second tab, your own included, confuses the director.
- **On Windows** the command may be `py` in place of `python3`.
- **With your agent,** ask for the same thing in words: "Start the Tidy Bot example in `tidy-bot`: serve it, have GI play `localhost:5174` with the four Move actions, and run the director for two minutes. Tell me the counts at the end."

## Why a director

One prompt for the whole task ("Pick up the balls and put each one in the bin of its colour") gets balls into bins, but which bin is close to chance. The director gets most of them into the right one, by following what earlier tests of GI found works ([PROMPTS.md](../PROMPTS.md) has the rest):

- **One step a prompt, by colour, verb first.** "Pick up the red ball", then "Carry the ball to the red bin".
- **Sent the moment the step changes.** A second late loses about a third of the gain.
- **Said again every few seconds, in a second wording.** A prompt that stands fades, and saying it differently counts as a change.
- **One target until the step is done.** Asking for whichever ball is nearest at each moment makes it dither.
- **Only the target in colour.** The page picks the ball to fetch, then the bin to carry it to, and draws every other ball and bin grey until its turn. It reports the target, and the director names the same one. Of everything here, this did the most (see below). Add `?plain` to the address to keep everything in colour, to compare.

The game has to say where things stand. Here the page posts its state to the server that served it (look for `report` in the page), and the director reads it from there. Any browser game can do the same in a few lines.

An agent like Claude Code or Codex is too slow to be the director itself: it looks at a screenshot every few seconds, and the step has to change within a second. Have it write and run a director like this one instead.

## How the game is set up for GI

From the same tests:

- **The keys mean screen directions.** Turning the character to steer did badly.
- **The camera never turns and looks down at about 40 degrees.** At 45 degrees or less GI walks about by itself; from straight above it mostly stands still.
- **Every bin is on the far wall, and every ball in front of the camera.** A ball behind the camera is mostly not found.
- **Four plain colours.** Red, blue, yellow and green are the words it follows best. Names of things, numbers and letters it mostly does not.
- **The actions are named "Move Forward", "Move Backward", "Move Left" and "Move Right",** words GI knows.

## What it did

**On `london`, with the SDK version of the same game** ([`sdk/examples/python/tidy_bot.py`](../sdk/examples/python/tidy_bot.py), directed the same way): runs of 90 seconds each.

| Director | Runs | Right bin | Wrong bin | Right |
| --- | --- | --- | --- | --- |
| Everything in colour | 3 | 16 | 9 | 64% |
| Only the target in colour | 4 | 54 | 3 | 95% |

With only the target lit it also sorted more than twice as many: about 13 balls a run, against about 5. A handful of runs, so a strong lean rather than a precise number.

**Earlier, on an older GI model, before the highlight.** Three runs of 60 seconds each. One run each, so a lean, not a measurement.

| Run | Picked up | Right bin | Wrong bin |
| --- | --- | --- | --- |
| One prompt, said once | 6 | 3 | 2 |
| The director, switching to the nearest ball | 8 | 6 | 1 |
| The director as it is here, keeping its target | 10 | 8 | 1 |

A flat, top-down version of the same game did worse on one prompt (2 picked up, none in the right bin): from straight above GI mostly stood still until the director kept prompting it.

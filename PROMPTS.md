# Writing prompts for GI

What we have learned about steering GI with text, from about 12,000 scored runs in test games built to answer one question each. Every number here is from a game's own event log, not from watching.

> **These runs were on earlier GI models** (`biquette-02` to `biquette-04`), not on `london`. Treat them as the best starting point we have, not as guarantees: if something here doesn't hold on `london`, tell the organisers.

GI reads the same prompt wherever it comes from: `gi-remote prompt "..."`, your agent, the phone remote, or `session.py steer` and `Steer().send(...)` in the SDK.

## The short version

1. **One move, verb first, with the thing and its colour:** "Pick up the red ball", "Walk to the blue door", "Jump over the gap".
2. **Say what to do, never what not to do.** "Do not pick up the red ball" sends it to the red ball.
3. **Name things by colour, side, size or shade**, not by name, number or letter.
4. **A new prompt takes about 2 seconds to show.** Send it before the choice it should decide, not after.
5. **For a task of several steps, prompt each step as it comes**, with a script that watches the game (a *director*). One prompt for the whole task does little better than none.
6. **For a standing instruction, say it again every few seconds**, in two wordings that take turns.
7. **Give the keys names GI knows** ("Move Forward", "Jump", "Interact"), and use the same word in the prompt.
8. **English only.**

## Wording

**Verb first, one move.** The prompts GI follows best are short orders about the next couple of seconds: "Walk to the red cylinder", "Carry the ball to the blue bin". Say the move, not the outcome: "Move toward the red door" rather than "Deliver the package". Two long sentences per step did no better than no prompt at all (29% sorted against 25% chance), where one short move per step sorted 68%.

**Use the action's own word.** "Jump over the gap" cleared it first try in 10 of 10 runs; "Move forward along the path" in 4 of 10. If a key is called `Jump`, say "Jump", not "Raise the forks".

**Words that bind to what GI sees:**

| Works | Out of | Doesn't work |
| --- | --- | --- |
| Colour: "Walk to the red cylinder" | 116 of 122 | Numbers: "Cube 3" (chance) |
| Side: "the one on the left" | 30 of 34 | Letters, pairs, counts (chance) |
| Size: "the big one", "the tall one" | 81 of 112 (half by chance) | "The one behind you": 0 of 16 |
| Shade: "the dark blue one" | 101 of 126 | Names of things: "Harvest the tomatoes" (chance) |
| Some kinds of thing: door, car, person, animal | 45 of 68 (a third by chance) | Chair, tree: 8 of 34 |

- **Colour wins.** It finds a colour-named ball as small as 5 pixels across, at night, in fog, under a HUD and among dozens of grey props. What throws it is a *nearer* thing of the same colour.
- **A colour that isn't in the scene** goes to the nearest hue: pink to red, purple to blue.
- **Synonyms are uneven:** crimson 87%, gold 84%, lime 61%, navy 48%. Use plain red, blue, yellow and green when you can.
- **How to go changes how it goes.** "Sprint to the …" sprints and arrives in 3.9 s against 6.0 s for "Walk to …"; "Jump to …" jumps along the way. "Walk slowly" is no slower. A direction word is taken as the way to move: "Walk backward to the …" walks backward, away from everything.

**What it ignores or gets wrong:**

- **Negation.** "Do not pick up the red balls" sent it to a red ball first as often as "Pick up the red ball" did (6 of 8 each). "Avoid the red balls" was no better than no prompt. If something is forbidden, the game has to enforce it, or the prompt has to name what to do instead.
- **Counting.** "Pick up one ball and stop" and "Pick up three balls and stop" both just slowed it down; neither stopped at its number.
- **Advance instructions.** "Turn right at the crossing", sent 25 m before it, turned right no more often than "Go straight on". Send "Go right" when the crossing is in view.
- **Other languages.** The same colour-named walk: English 93%, Chinese 78%, Japanese 65%, French 50%, Spanish 40%, German 29% (chance 25%). Translate to English first.

**What doesn't matter much:** lower case, small typos ("rde", "bleu" and "yelow" still worked, though "gren" failed), and politeness. "can you take the red path please" did as well as "Take the red path". The colour word alone works less well (63% against 95%). A prompt with no letters or digits, such as an emoji, is refused.

## Timing

- **A changed prompt shows in about 2 seconds.** At a fork, a colour named less than a second before the choice was followed in 3 of 23 runs; two to three seconds before, in 13 of 17.
- **It has to be in force when the choice opens.** A corrected prompt that arrived before GI set off won 86% of the time; each second into a five-second walk cost about 20 points.
- **A prompt acts most strongly just after it changes, and a standing one fades.** Saying the same instruction again every 4 seconds, in two wordings that take turns, kept a stalling game moving: the RC car stood still 5% of the time against 29% with no prompt. It is a cure for a game where GI stalls, not a general boost: where GI already plays well by itself, it did nothing.
- **Steering holds for the whole session.** In hour-long runs the sixtieth minute was like the first.

## Tasks of several steps: a director

One prompt for "pick up the balls and sort them by colour" sorts at chance. A **director** is a small script that reads the game's state and sends the next step's prompt **the moment the step changes**. With one, about 70% of balls, plates and crates went to the station of their colour in three different games, against 25% on one prompt.

- **One short move per step,** with the thing and its colour: "Pick up the red ball", then "Carry the ball to the red bin".
- **Send it at once.** One second late cost about a third of the gain. That is why an agent looking at screenshots every few seconds can't direct by itself: have it write a director instead.
- **One target until the step is done.** Switching to whichever ball is nearest at each moment made it dither.
- **The step that matters most is often the second:** naming the bin for what GI holds did most of the work.
- **A prompt typed over the director takes over while it's in force,** and the director's steering comes back as soon as it sends again.

[`tidy-bot`](tidy-bot) is a director for a browser game with gi-remote, and [`sdk/examples/python/tidy_bot.py`](sdk/examples/python/tidy_bot.py) the same built into a game with the SDK.

## The keys: name them in words GI knows

GI is told what each key does. Its own names for actions matter more than you'd think:

- **A key is used only if its name is a word GI knows.** Named `Jump`, a forklift's lift key raised the forks in 8 of 10 runs under the prompt "Jump". Named "Raise the forks", it was never pressed. Words GI knows well: `Move Forward`, `Move Backward`, `Move Left`, `Move Right`, `Jump`, `Sprint`, `Crouch`, `Interact`, `Grab`, `Accelerate`, `Brake`, `Reverse`.
- **Prompt with the key's word.** A key named `Reverse` was pressed under "Back up" in 1 of 10 runs, and under "Reverse" in 6 of 10.
- **Give it only the keys your game uses.** With a list, GI held no ignored keys; without one, it held useless keys up to two thirds of the time. A shorter list also helped it press the one key that mattered (65% against 32%).
- **Tell it the mouse buttons.** In a mouse game, give the left button an action (`LButton=shoot`), or GI may move the pointer and never click.

## Making your game easy for GI

If you're writing the game, these changes did more than any prompt:

- **Camera:** a third-person chase camera works best. Left alone, GI walks about only when the camera looks down at 45 degrees or less; from straight above it mostly stands still unless prompted every few seconds. Top-down and side-on games are playable *with* a prompt.
- **Keys mean screen directions.** Tank controls (A and D turn the character) did badly: 1 of 49.
- **Mark the target.** A marker on the target door got it there in 14 of 30 runs; a minimap, 7 of 50; signs and arrow boards, nothing. A route painted on the ground decided which way it went (20 of 23 crossings at the painted crosswalk, against 3 of 29).
- **Colour the things you'll name,** and light only the one you've named when there are many: among sixteen gates, lighting the named one and greying the rest got it to the right gate 90% of the time. On `london`, Tidy Bot with its director put 95% of balls in the right bin with only the step's ball and bin in colour, against 64% with everything in colour, and sorted more than twice as many.
- **Make clicks safe to repeat.** GI clicks on a rhythm, not when it's holding something: in a claw game 141 of 194 grabbed parcels were dropped by a second click. Four fixes to the game took parcels reaching a bin from 26% to about 90%.
- **Let standing in the right place do it, instead of a one-off key press.** "Press the button" worked in 1 or 2 runs of 10 under any wording; a button pressed by standing on it, and a prompt naming its colour, got across in 12 of 20.
- **Use walls, not penalties.** GI does what walls allow, and keeps doing what only a penalty forbids: it walked onto lava that sent it back 13 times a run. Shut the wrong ways, or name the way round.
- **Fix the mechanic before the hint.** A "put it in this bin" hint did nothing until the claw stopped dropping parcels, then doubled colour matching.
- **Keep the link short.** GI's input arrives every 100 ms, and past about 100 ms of round trip it drops actions. In London, use `GI_REGION=europe-west2`.

## Weak spots

- **One-off presses** of a key at the right moment: "Press the button", "Interact with the button".
- **"Stop"**: obeyed cleanly about half the time, in every game we tried.
- **Negation and counting**, above.
- **Reacting to other characters by itself.** It didn't wave back unprompted. A director sending "Wave at the red player" the moment someone waved got it answering 68% of waves.

When a prompt doesn't work, look at the screenshot and ask: is the thing I named in view, does it have a colour, and does GI have a key named for what I want?

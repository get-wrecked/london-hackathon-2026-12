# Starter game

**Target Range** ([`index.html`](index.html)), a one-file browser game to try GI on, at `localhost:5173`. GI moves the pointer onto a target and clicks: aiming and clicking is what GI does best. The line at the top counts hits, shots and pointer moves, so a screenshot tells you whether GI's input is arriving. Nothing is loaded from outside.

## Run it

From the top of the repository:

```bash
python3 -m http.server 5173 --bind 127.0.0.1 --directory starter
```

Any static server does, as long as it listens on this computer only: `--bind 127.0.0.1` is what keeps everyone else on the Wi-Fi out. A server hands out every file in the folder it serves, so keep your `.env` out of this one.

## Things to ask your agent

Open your agent at the top of the repository, where your `.env` is, then:

> Have GI play the web game at localhost:5173. It is a target range: move the pointer onto a red and white target and click to shoot it. Tell GI the left mouse button shoots. Give it a 5 minute limit, check on it every 20 seconds, and tell me the hits and shots each time.

> GI seems stuck. Look at a screenshot, tell me what you see, and give it a better instruction.

> Pause GI. Change Target Range so the targets drift slowly, reload it for GI, and run again.

> Stop GI and quit gi-remote.

## A game of your own

- **A browser game** is the easiest: serve it on this computer only, and give the agent its address in place of `localhost:5173`. Tell the agent what the keys and the mouse buttons do, as in the prompts above.
- **Any other game:** open it in a window, and ask the agent to have GI play that window by its title. On macOS this needs the Accessibility permission as well as Screen Recording, and the agent has to take turns with GI on the keyboard and mouse.
- **Prompts** work best short, verb first, naming things by colour: "shoot the red targets", "walk to the blue door". Let the agent hold the plan and give GI one step at a time. [PROMPTS.md](../PROMPTS.md) has the rest of what we've learned.
- **A task of several steps** needs each step prompted as it comes, faster than an agent can look. [`tidy-bot`](../tidy-bot) shows how: the game reports its state and a small director script sends the next prompt.
- **Not supported yet in a browser:** games that lock the pointer, such as looking around with the mouse in first person. A pointer you can see, as in Target Range, is fine.

## Your key

Copy [`.env.example`](../.env.example) to `.env` at the top of the repository, not in this folder, and put your key in it. gi-remote finds it from any folder below. Don't commit it, and don't serve the folder it is in.

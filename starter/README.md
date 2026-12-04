# Starter: Flag Run

A one-file browser game to try GI on. A blue square moves with W, A, S and D or the arrow keys, and each green flag it reaches is a point. The line at the top counts the score and the keys the page was sent, so a screenshot shows whether GI's input is arriving.

## Run it

```bash
python3 -m http.server 5173
```

It is then at `localhost:5173`. Any static server does.

## Things to ask your agent

Open your agent in a folder that has your `.env`, then:

> Have GI play the web game at localhost:5173. The goal is to move the blue square onto the green flag, with W, A, S and D. Give it a 5 minute limit, check on it every 20 seconds, and tell me the score each time.

> GI seems stuck. Look at a screenshot, tell me what you see, and give it a better instruction.

> Pause GI. Change the game so the flag moves every three seconds, reload it for GI, and run again.

> Stop GI and quit gi-remote.

## A game of your own

- **A browser game** is the easiest: serve it, and give the agent its address in place of `localhost:5173`. Tell the agent what the keys do, as in the first prompt above.
- **Any other game:** open it in a window, and ask the agent to have GI play that window by its title. On macOS this needs the Accessibility permission as well as Screen Recording, and the agent has to take turns with GI on the keyboard and mouse.
- **Prompts** work best short and in the game's own terms: "collect wood", "reach the flag". Let the agent hold the plan and give GI one step at a time.
- **Not supported yet in a browser:** games that lock the pointer, such as looking around with the mouse in first person.

## Your key

Copy [`.env.example`](.env.example) to `.env` in the folder you open your agent in, and put your key in it. Don't commit it.

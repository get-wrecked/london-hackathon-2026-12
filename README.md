# GI at the London hackathon

GI is a model that plays games in real time: it watches a game and sends keys and mouse input, following a short prompt. `gi-remote` runs it on your computer, and a plugin lets Claude Code or Codex drive it for you: start GI on a game, tell it what to do, look at what happened, and step in where GI can't. You can also drive it from your phone, or with commands.

This repository has what you need to try it: the `gi-remote` program, the plugin, a small browser game to start on, and an SDK for building GI into a game of your own.

> Temporary repository for the hackathon. It will be deleted after the event.

For organiser announcements about the NDA, credits, gift cards, and orientation slides, see [event updates](EVENT_UPDATES.md).

## What you need

- A Mac with Apple Silicon, or a Windows PC (x64).
- A GI API key of your own. Every participant gets one from the organisers: ask them if you don't have yours yet.
- Claude Code or Codex.
- For browser games: Chrome, Edge, Chromium or Brave installed.

## Set up, in six steps

### 1. Get this repository

```bash
git clone git@github.com:get-wrecked/london-hackathon-2026-12.git
```

```bash
cd london-hackathon-2026-12
```

Over HTTPS the address is `https://github.com/get-wrecked/london-hackathon-2026-12.git`. The rest of this page is written from that folder: it has the starter game, it is where your key goes, and it is the folder to open your agent in.

### 2. Download gi-remote

Get the zip for your computer from the [dev #103 release](../../releases/tag/gi-remote-dev-103): `gi-remote-dev-103-macos-arm64.zip` or `gi-remote-dev-103-windows-x64.zip`. Unzip it: a double-click in Finder makes a folder named after the zip, beside it, usually in `Downloads`. Inside are the program, its full guide (`README.md`) and an example actions file.

#### Which build

Use gi-remote [dev #103](../../releases/tag/gi-remote-dev-103), the [`sdk`](sdk) folder for the SDK, and the `london` model.

- **Name the model in `.env`** (step 5): `GI_MODEL_ID=london`.
- `gi-remote list-models` lists the models your key can use.
- **Downloaded gi-remote before 5 December?** Download dev #103 again. `gi-remote --version` says `0.1.0` for every build, so it can't tell you which one you have.

### 3. Put it where your tools find it

**macOS.** These three run in the folder the zip unpacked into, not in this repository. That folder has the zip's name, whichever version you downloaded. Go there first; for a download from a browser this finds it:

```bash
cd ~/Downloads/gi-remote-*-macos-arm64
```

If that says there is more than one, you have downloaded two versions: name the newer folder in full.

The program isn't notarized, so clear the mark macOS puts on a download:

```bash
xattr -d com.apple.quarantine gi-remote
```

Then move it to a folder on your `PATH`. `/usr/local/bin` is on it, but a new Mac may not have the folder yet, so make it first:

```bash
sudo mkdir -p /usr/local/bin
```

```bash
sudo mv gi-remote /usr/local/bin/
```

Then come back to this repository's folder for the rest.

**Windows.** Put `gi-remote.exe` in a folder on your `PATH`.

Check it:

```bash
gi-remote --version
```

### 4. Allow it to see the screen (macOS)

In **System Settings > Privacy & Security**, give the app you run your agent in (Terminal, iTerm, the Claude or ChatGPT app) **Screen Recording**. Quit and reopen that app afterwards.

Browser games need nothing more. For any other game, give the same app **Accessibility** too, so GI's keys and mouse reach the game.

### 5. Give it your key

In this folder, the top of the repository, copy [`.env.example`](.env.example) to `.env`:

```bash
cp .env.example .env
```

Then put your key in it, and the model from [Which build](#which-build):

```text
GI_API_KEY=your-key
GI_MODEL_ID=london
GI_REGION=europe-west2
```

- **Keep `.env` here, at the top, and never inside `starter` or any folder you serve.** A web server hands out every file in the folder it serves, hidden ones too.
- This repository's `.gitignore` already leaves `.env` out of what you commit. In a project of your own, add it to yours.

### 6. Install the plugin

The plugin gives your agent two things: a skill that teaches it how to drive GI, and gi-remote's commands as tools. For the tools it runs `gi-remote mcp`, an MCP server, by itself: there is nothing to set up, as long as `gi-remote` is on your `PATH` (step 3).

**Claude Code**, in a terminal. This needs Claude Code's command-line tool, `claude`: if `claude --version` isn't found, for example because you only have the Claude desktop app, install it first from [Claude Code's setup page](https://code.claude.com/docs/en/setup). The desktop app's Code tab reads the same settings, so it gets the plugin too.

```bash
claude plugin marketplace add get-wrecked/london-hackathon-2026-12
```

```bash
claude plugin install gi-remote@medal-gi
```

**Codex**:

```bash
codex plugin marketplace add get-wrecked/london-hackathon-2026-12
```

```bash
codex plugin add gi-remote@medal-gi
```

If the first Codex line stops with `could not read Username for 'https://github.com'`, you reach GitHub over SSH. Give it the SSH address instead:

```bash
codex plugin marketplace add git@github.com:get-wrecked/london-hackathon-2026-12.git
```

Start a new session after installing, opened in this folder. To check, ask it "Is gi-remote installed? What's its status?": it runs `gi-remote --version` or calls the `status` tool. Your agent asks before it runs gi-remote's commands or tools; allowing them for the session saves a lot of approving.

Without the plugin, `gi-remote mcp` can be added to any agent that speaks MCP: the `README.md` in the zip has how, under "As an MCP server".

## Try it

The [`starter`](starter) folder has a tiny browser game, Target Range. Serve it from this folder, to this computer only:

```bash
python3 -m http.server 5173 --bind 127.0.0.1 --directory starter
```

`--bind 127.0.0.1` matters on a shared network: without it, anyone on the same Wi-Fi can open what you serve. On Windows the command may be `py` in place of `python3`.

**First, Target Range,** at `localhost:5173`: three targets to shoot with the mouse. Aiming and clicking is what GI does best. In a session opened in this folder, ask your agent:

> Have GI play the web game at localhost:5173. It is a target range: move the pointer onto a red and white target and click to shoot it. Tell GI the left mouse button shoots. Give it a 5 minute limit, check on it every 20 seconds, and tell me the hits and shots each time.

GI's mouse goes to the game's own page, in a browser window gi-remote opens for it. Your keyboard and mouse stay yours, and the window can sit behind your other apps.

[`starter/README.md`](starter/README.md) has more to ask for, and how to point GI at a game of your own. [PROMPTS.md](PROMPTS.md) is what we've learned about wording prompts and timing them, and about making a game easy for GI.

**Then, a task of several steps.** [`tidy-bot`](tidy-bot) is a small 3D game where a robot sorts coloured balls into bins, with a *director*: a script that reads the game's state and prompts GI one step at a time. On one prompt GI sorts at about chance; directed, it gets most balls into the right bin. Its README has how to run it, and why each step is worded as it is.

## Without an agent

Everything the agent does is a command you can type:

```bash
gi-remote --web localhost:5173 --prompt "shoot the red and white targets" --action LButton=shoot --max-minutes 5 --no-phone
```

gi-remote is then ready, and waits to be told to run. Tell it from another terminal:

```bash
gi-remote run
```

`gi-remote pause` and `gi-remote quit` do what they say, `gi-remote --help` lists every command, and the `README.md` in the zip is the full guide.

`--no-phone` keeps gi-remote off the network: it listens on this computer only.

### From your phone

Start gi-remote yourself in a terminal, without `--no-phone`, and it shows a QR code:

```bash
gi-remote --web localhost:5173 --action LButton=shoot --max-minutes 5
```

Scan the code with your phone's camera, open the link and tap **Confirm**. The terminal says `▣ phone connected`, and the phone is a remote for GI:

- Type a prompt, and **Run**, **Pause** or **Resume** with the big button.
- **Reset context**, while GI plays, to have it forget what it has seen and keep its prompt.
- Tap what GI plays to switch to another window, and tap **Actions** to edit what each key does.
- Watch the keys and mouse buttons GI holds, live.

Nothing is installed on the phone: it is a web page, and the phone must be on the same Wi-Fi as the computer.

- **A QR code works once, for 5 minutes.** `gi-remote pair` prints a new one, and pairs a phone with a gi-remote your agent started, which shows no code of its own.
- **The code gives control of GI on your computer to whoever opens it first.** Don't show it on a projector or in a screen share, and leave `--no-phone` on when you don't need the phone.

## Build GI into your own game

`gi-remote` watches a window and presses real keys. The SDK goes the other way in: your program hands GI the pictures it draws and gets the model's keys and mouse back as its own input, in Python, Rust or C. Nothing is captured from your screen or typed into your computer.

[`sdk`](sdk) has the SDK, a session runner, examples in each language and a mock server for working with no key or network:

```bash
cd sdk
```

```bash
cargo build --release
```

```bash
python3 session.py mock --seconds 20 -- python3 examples/python/demo.py
```

Its [README](sdk/README.md) goes from there to a real session.

## What to know

- **What leaves your computer.** While GI plays, pictures of the game it plays are sent to GI under your key. No picture is sent until a run starts, and none of your other windows.
- **Your key is yours.** It is one key for each participant. What GI plays under it is sent to GI in your name, so don't share it, don't paste it into a chat with your agent, and don't use anyone else's.
- **Whose key is used.** gi-remote takes the key from the `.env` in the folder it is started in, or the nearest one above it inside your home folder. Your agent tells you which file it was before the first run. If you open an agent in a project you downloaded from someone else, check that file is yours.
- **Play a window or a browser game, not the whole screen.** With the whole screen, GI's input goes to whichever app is in front.
- **GI stops when you say.** Ask the agent to pause or stop, or run `gi-remote pause` or `gi-remote quit` yourself.

Something not working? See [TROUBLESHOOTING.md](TROUBLESHOOTING.md).

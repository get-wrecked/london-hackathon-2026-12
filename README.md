# GI at the London hackathon

GI is a model that plays games in real time: it watches a game and sends keys and mouse input, following a short prompt. `gi-remote` runs it on your computer, and a plugin lets Claude Code or Codex drive it for you: start GI on a game, tell it what to do, look at what happened, and step in where GI can't.

This repository has what you need to try it: the `gi-remote` program, the plugin, and a small browser game to start on.

> Temporary repository for the hackathon. It will be deleted after the event.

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

Get the zip for your computer from this repository's [Releases](../../releases) page: `gi-remote-<version>-macos-arm64.zip` or `gi-remote-<version>-windows-x64.zip`, from the release that goes with your model (next). Unzip it: a double-click in Finder makes a folder named after the zip, beside it, usually in `Downloads`. Inside are the program, its full guide (`README.md`) and an example actions file.

#### Which build

GI's policy servers are moving to a new protocol, and a build of gi-remote speaks only one of the two. Use the build that goes with the model the organisers name:

| Model | gi-remote | In your `.env` |
| --- | --- | --- |
| `biquette-04`, today's servers | [dev #99](../../releases/tag/gi-remote-dev-99) | `GI_MODEL_ID=biquette-04-bf16-b1` |
| `london`, the new servers | [dev #103](../../releases/tag/gi-remote-dev-103) | `GI_MODEL_ID=london` |

- **Not told?** Start with dev #99 and `biquette-04`: it is the one GI serves today.
- **Name the model in `.env`** (step 5), so neither build picks a model of the other protocol by itself.
- **The wrong build** stops as it connects, with a `handshake failed` error (often ending `another protocol shape`). Switch to the other row.
- **`Model 'london' not found`** means the new servers aren't up yet: use the first row.
- **No zips on the dev #103 release?** They are still being attached, and until they are, the first row is the one to use.
- `gi-remote list-models` lists the models your key can use.

### 3. Put it where your tools find it

**macOS.** These three run in the folder the zip unpacked into, not in this repository. That folder has the zip's name, whichever version you downloaded. Go there first; for a download from a browser this finds it:

```bash
cd ~/Downloads/gi-remote-*-macos-arm64
```

If that says there is more than one, you have downloaded both builds (or two versions): name in full the folder of the build the [Which build](#which-build) table gives for your model, as in `cd ~/Downloads/gi-remote-dev-99-macos-arm64`. Not the newer one: it may be the other build, and both builds say `gi-remote 0.1.0` to `--version`, so the folder is the only way to tell them apart.

To switch builds later, first quit gi-remote and the agent you run it from (its plugin starts gi-remote too), then do this step again from the other build's folder: the `mv` below replaces the program you had. The `mv` also takes the program out of its folder, so to go back to a build you have used before, unzip it again first. Start your agent again afterwards.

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

**Windows.** Put `gi-remote.exe` in a folder on your `PATH`. Take it from the folder of the build the [Which build](#which-build) table gives for your model; to switch builds, quit gi-remote and the agent you run it from (its plugin starts gi-remote too), put the other build's `gi-remote.exe` in its place, then start your agent again.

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
GI_MODEL_ID=biquette-04-bf16-b1
```

- **Keep `.env` here, at the top, and never inside `starter` or any folder you serve.** A web server hands out every file in the folder it serves, hidden ones too.
- This repository's `.gitignore` already leaves `.env` out of what you commit. In a project of your own, add it to yours.

### 6. Install the plugin

You need read access to this repository through your git credentials.

**Claude Code**, in a terminal:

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

Start a new session after installing.

## Try it

The [`starter`](starter) folder has two tiny browser games. Serve them from this folder, to this computer only:

```bash
python3 -m http.server 5173 --bind 127.0.0.1 --directory starter
```

`--bind 127.0.0.1` matters on a shared network: without it, anyone on the same Wi-Fi can open what you serve. On Windows the command may be `py` in place of `python3`.

**First, Flag Run,** at `localhost:5173`: a blue square that moves with the keyboard, and a flag to reach. In a session opened in this folder, ask your agent:

> Have GI play the web game at localhost:5173. The goal is to move the blue square onto the green flag, with W, A, S and D. Give it a 5 minute limit, check on it every 20 seconds, and tell me the score each time.

GI's keys and mouse go to the game's own page, in a browser window gi-remote opens for it. Your keyboard and mouse stay yours, and the window can sit behind your other apps.

**Second, Target Range,** at `localhost:5173/target-range.html`: three targets to shoot with the mouse. Aiming and clicking is what GI does best, so this is the one to watch. Ask:

> Now have GI play the web game at localhost:5173/target-range.html. It is a target range: move the pointer onto a red and white target and click to shoot it. Tell GI the left mouse button shoots. Give it a 5 minute limit, check on it every 20 seconds, and tell me the hits and shots each time.

[`starter/README.md`](starter/README.md) has more to ask for, and how to point GI at a game of your own.

**Then, a task of several steps.** [`tidy-bot`](tidy-bot) is a small 3D game where a robot sorts coloured balls into bins, with a *director*: a script that reads the game's state and prompts GI one step at a time. On one prompt GI sorts at about chance; directed, it gets most balls into the right bin. Its README has how to run it, and why each step is worded as it is.

## Without an agent

Everything the agent does is a command you can type:

```bash
gi-remote --web localhost:5173 --prompt "move the blue square onto the green flag" --max-minutes 5 --no-phone
```

gi-remote is then ready, and waits to be told to run. Tell it from another terminal:

```bash
gi-remote run
```

`gi-remote pause` and `gi-remote quit` do what they say, `gi-remote --help` lists every command, and the `README.md` in the zip is the full guide.

`--no-phone` keeps gi-remote off the network: it listens on this computer only. It can also be controlled from a phone, by a QR code it shows when started without that option, and that is best left for a network you trust. The code is a link that gives control of GI on your computer to whoever opens it first, so on shared Wi-Fi, or with your screen on a projector, leave `--no-phone` on.

## What to know

- **What leaves your computer.** While GI plays, pictures of the game it plays are sent to GI under your key. No picture is sent until a run starts, and none of your other windows.
- **Your key is yours.** It is one key for each participant. What GI plays under it is sent to GI in your name, so don't share it, don't paste it into a chat with your agent, and don't use anyone else's.
- **Whose key is used.** gi-remote takes the key from the `.env` in the folder it is started in, or the nearest one above it inside your home folder. Your agent tells you which file it was before the first run. If you open an agent in a project you downloaded from someone else, check that file is yours.
- **Play a window or a browser game, not the whole screen.** With the whole screen, GI's input goes to whichever app is in front.
- **GI stops when you say.** Ask the agent to pause or stop, or run `gi-remote pause` or `gi-remote quit` yourself.

Something not working? See [TROUBLESHOOTING.md](TROUBLESHOOTING.md).

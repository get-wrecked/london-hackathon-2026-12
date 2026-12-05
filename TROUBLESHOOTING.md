# Troubleshooting

Most problems show up as one line from gi-remote. If your agent started it, that line is in `gi-remote.log` in the folder it works in, or in what the agent tells you.

## Installing

| What you see | What it means | What to do |
| --- | --- | --- |
| `command not found: gi-remote` | It isn't on your `PATH`. | Move it to a folder that is, such as `/usr/local/bin`, and open a new terminal. |
| macOS says the program can't be opened, or is from an unidentified developer | The download mark is still on it. | `xattr -d com.apple.quarantine gi-remote`, in the folder it is in. |
| `Unknown option --web` or `Unknown command mcp` | Your gi-remote is an older one. | Download gi-remote dev #103, as in [Which build](README.md#which-build). |

## Starting

| What you see | What it means | What to do |
| --- | --- | --- |
| `No GI API key` | No `.env` with `GI_API_KEY` was found from the folder gi-remote was started in, or the folders above it. | Put the `.env` at the top of this repository, and open your agent there or in a folder below. |
| `The key in … was refused` | GI did not accept the key in that file. | Check the key, and that the file named is the one you meant. |
| `handshake failed: ...`, often ending `another protocol shape` | Your gi-remote is an older build, or the model isn't `london`. | Use gi-remote dev #103 and `GI_MODEL_ID=london`, as in [Which build](README.md#which-build). |
| `Model 'london' not found` | Your key can't use the `london` model. | `gi-remote list-models` lists the models it can use. Ask the organisers. |
| `No monitors found` | The screen is locked, or the app you run in has no Screen Recording permission. | Unlock, or grant it in System Settings > Privacy & Security, then quit and reopen the app. |
| `Could not initialize input` | No Accessibility permission (macOS). | Grant it to the same app. Browser games don't need it. |
| `No window matches …`, followed by a list | The title you gave matches no window. | Pick from the list. |
| `Could not load http://…` | The game's address did not answer. | Start your server, then try again. |
| A browser game won't open | No Chrome, Edge, Chromium or Brave is installed. | Install one. |

## While GI plays

| What you see | What it means | What to do |
| --- | --- | --- |
| Paused, `focus_lost` | The game isn't in front, or a browser game's window is minimized. | Bring it back. GI carries on by itself. |
| Paused, `max_minutes` | It played its time limit. | Run again for as long again. |
| GI does the same thing over and over | It has lost the thread. | Ask the agent to reset GI, or give it a plainer instruction. |
| GI presses nothing useful | It doesn't know your game's keys. | Tell the agent what each key does, and have it set them. |
| The run ended after an hour | Every run ends after 60 minutes. | Run again. |

## The plugin

| What you see | What it means | What to do |
| --- | --- | --- |
| The agent doesn't know about gi-remote | The plugin isn't installed, or the session is from before it was. | Install it, then start a new session. |
| Codex: `could not read Username for 'https://github.com'` | You reach GitHub over SSH. | Add the marketplace by its SSH address: see the README. |
| The `gi-remote` MCP server shows as failed, `Executable not found` | `gi-remote` isn't on your `PATH`, or it is but the agent's app doesn't have your shell's `PATH`. The error may name `stdio` instead of `gi-remote`. | Check that `gi-remote --version` works in a new terminal (step 3 of the README). If it does, put `gi-remote` in `/usr/local/bin`, or use the agent from a terminal. |
| The `gi-remote` MCP server shows as failed, `Connection closed` | The gi-remote it found is an older one. | Download the one from this repository's Releases page. |

## Stopping everything

```bash
gi-remote quit
```

It releases every key GI holds and closes the browser window it opened. If it says gi-remote isn't running, nothing is.

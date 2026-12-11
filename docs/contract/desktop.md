# `ka-agent desktop`

Opens the web control panel in a standalone app window: no browser chrome,
no Tauri/Electron, no extra dependency. The window is an installed
Chromium-family browser started in app mode (`--app=<url>`), so it gets
its own taskbar entry and hides the tab strip and address bar. The URL is
the same one-shot login link `ka-agent dashboard` prints (10 min TTL), so
the window is authenticated on open.

```
ka-agent desktop [--config <path>] [--url <url>] [--browser <program>] [--print]
```

- `--config <path>` — config file (default: the standard location).
- `--url <url>` — skip resolution and open this URL as-is (no link minted).
- `--browser <program>` — force the browser program (started with
  `--app=<url>`).
- `--print` — print `program arg1 arg2 …` on one line and exit 0 without
  launching anything (used by tests).

## Resolution

1. `--url` is used verbatim.
2. Otherwise the daemon must be running; `web.url` is read from the state
   store and `ka_agent_web::issue_auth_url_at` mints a one-shot login link
   against its `scheme://authority`.
3. The failure texts are the dashboard's: start the daemon first, the web
   UI failed to start (port busy), or the web UI is off.

## App-mode candidates

Program precedence: `--browser` > `KA_DESKTOP_BROWSER` > `PATH`.

| Platform | Order |
| --- | --- |
| Linux/Unix | `google-chrome`, `chromium`, `chromium-browser`, `microsoft-edge`, `brave-browser`, `vivaldi` |
| Linux/WSL | Windows Chrome/Edge under `/mnt/c/...` first, then the Linux names |
| macOS | `open -na "Google Chrome" --args --app=<url>`, then Edge, Chromium, Brave |
| Windows | the installed Edge/Chrome `.exe` under `%ProgramFiles(x86)%`, `%ProgramFiles%` and `%LOCALAPPDATA%`, then `msedge`, `chrome` |

Each candidate is spawned detached with stdin/stdout/stderr null; the
first one that starts wins. If none starts, the link is handed to the
normal browser launcher and a note says the panel opened in a browser
tab. A **forced** program (`--browser` or `KA_DESKTOP_BROWSER`) is not a
preference: if it cannot start, the command fails with a message instead
of quietly opening a tab. Exit code is 0 when launched or printed,
`FAILURE` with a `ka-agent: …` line on stderr for resolution failures and
a forced program that will not start.

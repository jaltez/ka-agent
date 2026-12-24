# Ka Agent

A resident assistant on the [Ka](https://github.com/jaltez/ka-harness) coding
engine: one always-on daemon per operator that keeps working across sessions
and channels — durable memory, scheduled tasks, approvals, Telegram, Matrix —
while all model reasoning and tool execution stay in Ka engines that Ka Agent
starts, watches and stops.

## Quickstart

Linux and macOS (Windows: see [Platforms](#platforms)):

```sh
curl -fsSL https://raw.githubusercontent.com/jaltez/ka-agent/main/scripts/install.sh | sh
ka-agent                              # first run: the setup wizard
```

The wizard takes about three minutes: it picks a provider, verifies the API
key live, picks a model, detects your timezone, offers to pair Telegram or
Matrix by one-time code, offers web search, offers to install the background
service, and ends with a real first reply and a "you're live" card. Nothing
is written until you confirm. From source instead: `cargo install --path
apps/ka-agent`.

Installer knobs (all optional): `KA_AGENT_INSTALL_DIR` (default
`~/.local/bin`), `KA_AGENT_NO_SETUP=1`, `KA_AGENT_INSTALL_FROM=<tarball>`.

After setup, four things cover most days:

```sh
ka-agent                              # chat (attaches to the background service)
ka-agent dashboard                    # web control panel in your browser
ka-agent status                       # one-glance report
ka-agent doctor                       # full health check; exit 1 = fix something
```

Two rules of the house, both enforced by code:

- **Every config is explicit.** Missing or invalid config is an error, never
  a silent default (`ka-agent setup` writes the first one).
- **Nothing external happens unapproved.** External writes need a grant, are
  logged as intents (deduplicated by content hash), and approvals deny on
  expiry.

## Talking to it

Plain text is a prompt; `/commands` are optional (`/help` lists them, and
`@file`, `@dir/`, `@turn:<id>` or `@https://…` injects context). The terminal
and every paired phone share one session: an answer asked on Telegram shows
in your terminal too.

| | |
|---|---|
| `/status` | model, spend vs limits, queue, next task |
| `/mode [m]` | ask (default, asks) · accept_edits · allow · readonly (read-only) — badge when not ask; the old names guarded/free/plan still work |
| `/model [provider/model]` | switch model, applied live — bare `/model` lists providers, `/model <provider>` its models, `/model <n>` picks; Tab completes selectors |
| `/new` · `/stop` · `/resume` | fresh session · abort reply · lift a pause |
| `/retry` | re-send the last failed or interrupted question (also the ↻ button on Telegram) |
| `/diff` · `/context` · `/btw <q>` | session diff (the whole diff is attached) · what fills the context window · a quick side question on the fast model, off the transcript |
| `/remember <fact>` · `/forget <id>` | durable memory (git-backed; `/memory` lists ids) |
| `/history [query]` · `/history show <id>` | past turns |
| `/remind <when> <text>` · `/reminders` | notifications, no model turn |
| `/cron add …` · `/calendar add <url>` | scheduled prompts · daily digest |
| `/approvals` · `/y [id]` · `/n [id]` | decide pending approvals |
| `/skills` · `/skill <name> <text>` | one turn with a skill loaded |

Scheduling times are always your local time:

```
/remind in 2h30m stretch
/remind at 18:30 call the dentist
/remind tomorrow 9am send the invoice
/remind fri 17:00 week notes
/cron add every 1h check the build
/cron add every day at 08:00 summarize my inbox
/cron add every mon at 09:00 plan the week
```

In a terminal the chat is a live client: the transcript scrolls above while
the status line (spinner, context, spend, plan), tool rows and the draft stay
in place below; `Tab` completes commands and `@paths`, `Ctrl-R` searches the
history, `Ctrl-G` opens your editor on the draft, and `y`/`n`/`s` answer a
pending approval card. `Ctrl-C` stops a running reply, twice quits; `/quit`
leaves. Details: `docs/contract/terminal.md`.

`ka-agent tui` is the same chat on the whole screen, with the same keys: the
transcript and the answer streaming in above a live status line and the
draft. Ctrl-P opens the operator panels (status, queue, approvals, tasks,
memory, models, logs, usage, audit) over the same operations the web panel
uses.

## What it can do

Out of the box Ka works in its workspace (read, write, edit, run commands —
behind approvals in the default `ask` mode), keeps notes and memory,
and schedules. Three settings widen its reach:

```sh
ka-agent setup search                 # web search: Tavily (free tier) or Brave
ka-agent mcp add notes -- npx -y some-notes-mcp     # any MCP server's tools
ka-agent mcp add home --url http://homeassistant.local:8123/mcp \
  --header Authorization=secret:ha.token            # secrets stay in the store
ka-agent config set fallback '["openai/gpt-5.1"]'   # if the main model fails
```

MCP tools appear to the model as `<server>__<tool>`; in `ask` mode each
call asks first (the card names the tool). `secret:<name>` values come from
`ka-agent secret set <name>` when the agent starts and never touch the
config file. `ka-agent status` shows a `tools:` line with what is on, and
`ka-agent doctor` checks the keys and secrets they need.

### Delegating work

```sh
ka-agent config set delegate.enabled true
```

The model can then hand a bounded task to a **delegate child** — a second
engine on a fresh strand, inside the same session's posture. It may read
and write the workspace (bash only when the task asks for it, and never
beyond what the role allows), every question it raises is an approval card
on your surfaces, every approved write checkpoints, and its report comes
back as the next turn. Your session stays busy until it reports, so two
engines never work one workspace at once. `scout.enabled` is the read-only
counterpart (research only, no writes). Contract:
`docs/contract/delegate.md`.

### Permissions, grants and self-protection

Out of the box the engine works inside its workspace behind approval
cards (`ask`); `/mode allow` drops the cards for the session — the sandbox
stays, so a command that needs paths beyond the workspace and its grants
fails inside it instead of asking (`sandbox = "off"` and `grants.full` are
what turn it off). Wider or narrower reach is a `[grants]` block in
`ka-agent.toml`:

```toml
[grants]
install = true                       # sudo apt/npm -g/pip/cargo/go installs run unasked

[[grants.path]]
dir = "/srv/data"                    # absolute
access = "allow"                     # allow | ask | deny — writable without asking
```

`deny` blocks a directory outright (bash and file tools, every mode);
`grants.full = true` turns everything off-asking (sandbox, installs,
denies) and `status`/`doctor` say so (`grants.advisory = false` silences
the reminder). ka-agent's own files — config, store, secrets, memory,
the data root and the binary — stay protected in every mode, and the
engine's own catastrophic-command hardstops still ask. Details:
`docs/contract/grants.md`.

## Channels (phone)

```sh
ka-agent pair telegram        # prints /pair XXXX-XXXX to send your bot
ka-agent pair matrix          # same idea for Matrix
ka-agent pair whatsapp        # your own account as a linked device (scan the QR)
```

With the daemon running, `ka-agent pair` prints the code and the one-tap
link and returns; the daemon redeems it and the bot greets the phone.
Without a daemon the CLI polls the bot itself and prints the phone that
paired. It never prints a pairing before one happened.

Pairing happens once; the bot then answers only you (unknown senders stay
silent, and anything they tried shows in `ka-agent identity pending` with the
exact `identity link` command). Telegram setup needs a bot token from
@BotFather — the wizard asks for it and verifies it; Matrix asks for a bot
account and logs in once. Photos and files sent on Telegram land in
`<workspace>/attachments/` with an `@reference` you can paste back.

**WhatsApp** is your own account, linked as a second device through
[wacli](https://github.com/openclaw/wacli): `ka-agent pair whatsapp` shows
the QR to scan under Linked devices. Ka Agent answers only in your
self-chat ("Message yourself"); every other chat is never answered or
read. It needs the web panel on (wacli posts to its loopback port), and
wacli keeps a size-capped copy of your recent history under
`<data>/whatsapp` (0700). No streaming drafts there: answers arrive once.
Contract: `docs/contract/whatsapp.md`.

On the phone, replies stream in as they are written (Telegram drafts),
every message you send gets a 👀 receipt, and Matrix shows formatted text.
When Ka proposes remembering something, you get a card — ✅ Remember /
✖ Discard — instead of a queue to check. Voice notes work once you pick a
transcriber:

```sh
ka-agent setup voice     # OpenAI or Groq Whisper, or a local Whisper server
```

The voice note is transcribed, shown back to you (`🎙 “…”`), and handled
like typed text.

Replies can be spoken too: `/voice out on` (or `ka-agent config set
voice.out true`) and a settled answer arrives on Telegram as a voice note,
on Matrix as audio — the same `[voice]` provider speaks it (`tts-1`/`alloy`
on OpenAI, `playai-tts`/`Celeste-PlayAI` on Groq, or your local server's
with `voice.out_model`/`voice.out_voice`). A long answer, a card, or a
provider outage arrives as text with one notice saying why; `/voice` shows
the state and `/voice out off` is text again, live.

## Daily briefing

```sh
ka-agent briefing on 07:30    # every morning: calendar, reminders, what waits for you
ka-agent briefing now         # one right away
ka-agent briefing off
```

One message a day instead of a stream of nudges: it lists what needs
action and says "Nothing notable today." when that is the truth.

Scheduled prompts take local times and days — `/cron add every weekday at 9
standup notes`, `every mon,wed,fri at 18:00 …`, `every month on the 1st at 9
…` — from chat or from the shell (`ka-agent cron add …`, `cron list`, `cron
pause|resume|run|runs <id>`). Every fire is recorded; a job that cannot run
(no model, budget reached) is paused or skipped without spending anything.
A cron or briefing turn has nobody to answer a card, so its asks are
declined at once; a job that should wait for you carries a contract
(below).
`ka-agent config set notify.quiet_hours '"22:00-07:00"'` keeps scheduled
prompts quiet at night (reminders still ring).

A fire that lands while you are mid-conversation never cuts into your
reply: it waits its turn, and a recurring job whose previous run is still
going skips that occurrence instead of piling up.

A scheduled job can carry a **contract** — what its turns may do, whatever
the mode or the allow rules would say:

```text
/cron add every 1d --allow CHANGELOG.md --forbid .env* --confirm bash update the changelog from today's merges
```

Writes outside `--allow` ask first, `--forbid` is refused outright, and
`--confirm` names tools that always ask you; the job's own text is the
outcome the model sees. Paths do not bind shell commands — `--confirm
bash` does. A reminder or a shell watcher takes no contract: neither runs
a model. `/cron`, `cron list`, the web Tasks page and `cron_list` show a
job's contract in one line.

### From scripts, editors and hooks

```sh
ka-agent ask "what changed today?"     # waits and prints the answer (a pipe always waits; --wait forces it on a terminal)
ka-agent notify "build finished"       # a notice on every surface, no model turn
ka-agent hooks list                    # the [[hooks]] in the config
ka-agent hooks test turn_finished      # run those hooks now, on a real-shaped event
```

`ka-agent ask` exits non-zero and says why when the message was refused
(no model, a missing key, a paused session), when the turn failed, was
stopped or interrupted, or is still running after five minutes — the turn
itself keeps going either way.

A `[[hooks]]` entry runs a shell command when the agent does something.
`on` is one of `message_received`, `turn_finished`, `approval_requested`,
`approval_settled`, `reminder_fired`, `cron_finished`, `session_paused`,
`memory_proposed` — or an engine event such as `pre_tool_use`, which the
engine itself runs. The event is JSON on stdin, with `KA_HOOK_EVENT` and
`KA_HOOK_SUMMARY` in the environment; the command may take `timeout_secs`
(1–60, default 10) and is killed, with everything it started, past that.
Nothing said in a private conversation reaches a hook.

```toml
[[hooks]]
on = "turn_finished"
command = "~/bin/notify.sh"
timeout_secs = 5
```

### Watchers, webhooks and quiet schedules

`/watch` is work that starts outside the conversation, in three kinds:

```text
/watch every 5m build -- make test          # a command on a schedule, no model: you hear from it only when it prints
/watch every 1h ci -- git fetch -q && git log --oneline HEAD..@{u} --wake
                                           # the same, but the output wakes the model instead of you
/watch schedule every weekday at 9 "check the build"   # a prompt that runs in its own session, machine memory only
/watch schedule every 1d --allow CHANGELOG.md --confirm bash "update the changelog"
                                           # under a contract: nobody can answer a trigger's ask, so a write outside --allow is denied
/watch webhook ci/ping "a CI run finished: summarize it"
/watch                                      # your watchers and triggers · rm · pause · resume · run · runs <id>
```

A shell watcher runs `sh -c <command>` in your workspace under a 30 s
ceiling, spends nothing, and speaks only on output (`⏰ watch build: …`);
with `--wake` it asks the model only when the command prints. Shell
watchers are the operator's alone, from the terminal, CLI or web panel —
they are shell commands, like `/cron add --if`.

A trigger is something outside the chat that starts a turn: a POST from
CI, a form or another service — each delivery becomes a turn in the
trigger's own session, with machine memory only (`/watch scope <id>
creator` lets one webhook read yours) — or a schedule that keeps its
answers out of your conversation. The delivery's body is appended to the
prompt; `--filter '<regex>'` ignores non-matching deliveries, and
`--max-body <KiB>` and `--tools` bound the turn — as does a contract
(`--allow`, `--forbid`, `--confirm`, `--outcome`), which a trigger enforces
by denial. The web panel's Tasks page has a form for each kind, and the
model can set a trigger itself through `cron_manage` (`watch`, `webhook`).
The shell has the same commands
(`ka-agent watch …`), for scripts:

```sh
ka-agent watch add webhook ci/ping "a CI run finished: summarize it"
# trigger 1a2b3c4d created — webhook ci/ping
#   POST http://127.0.0.1:8480/api/hook/ci/ping
#   Authorization: Bearer <trigger.ci-ping> · X-Event-ID: <unique per delivery; a repeat is ignored>
#   secret trigger.ci-ping: NOT SET — the hook answers 404 until: ka-agent secret set trigger.ci-ping
ka-agent secret set trigger.ci-ping "pick-a-long-random-value"

ka-agent watch add schedule every weekday at 9 "check the build"   # like /cron, outside your chat
ka-agent watch add watcher every 5m build -- make test             # no model; you hear from it only if it prints
ka-agent watch list
```

## Configuration

Ka Agent keeps everything under `~/.ka-agent` (override with
`$KA_AGENT_HOME`), like other agents:

```
~/.ka-agent/
  config.toml                  # the default profile's config ($KA_AGENT_CONFIG overrides)
  skills/                      # the global SKILL.md library (fallback for every profile)
  active_profile               # written by `ka-agent profile use`
  profiles/default/            # data for the default profile
    workspace/  state.db  memory/  secrets/  backups/  logs/  …
    skills/                    # this profile's own SKILL.md library (wins over the global one)
    roles/<name>/              # a role's config-only partition (legacy trees migrate to users/)
    users/<name>/              # one account's disjoint tree (memory, workspace, notes, …)
  profiles/work/               # another profile: same tree + its own config.toml
```

`$KA_AGENT_DATA_DIR` replaces the data root wholesale (tests, service
units). The config is strict — unknown keys are errors.

**Profiles** are independent instances — data, memory, secrets, workspace,
config, web port, channels and service units:

```sh
ka-agent profile create work          # one-time copy of default's config — it never tracks later changes there; minus channels, next free web port
ka-agent profile create work --copy-keys   # also copy the provider keys
ka-agent profile create work --mode readonly --workspace ~/work-space
ka-agent -p work setup                # any command takes -p/--profile
ka-agent profile use work             # make it the default for commands without -p
ka-agent profile list | show [name] | remove <name> --yes
```

Precedence: `-p` > `$KA_AGENT_PROFILE` > `profile use` > `default`.
`ka-agent -p work service install` installs `ka-agent-work.service` /
`dev.ka-agent.work.daemon`, so profiles run side by side. A new profile
starts without Telegram/Matrix — one bot token can only be polled by one
daemon; give each profile its own bot. A fully
commented copy of the schema is in
[`examples/config/ka-agent.toml`](examples/config/ka-agent.toml). Edit it
with `ka-agent config set <key> <value>` / `config edit` — comments and key
order survive, safe changes apply to the running agent live, the rest tells
you to `ka-agent restart`. Key settings: `model`, `mode` (`ask` default),
`timezone`, `budgets.daily_usd` / `daily_tokens`, `worker_idle_timeout_secs`,
`[web]`, `[calendar]`.

Secrets never go in the file:

- Provider key: `ka-agent key set ANTHROPIC_API_KEY` (0600, in the engine's
  `.env` — exactly what ka's own key prompt would write).
- Channel tokens: `ka-agent secret set <name>` (0600 under `<data>/secrets/`,
  referenced by name from the config).

### Users and roles (a small team, one bot)

One daemon serves one organization. A channel identity resolves to a
**user** (a person); the user's **role** is the permission set they hold,
and their **groups** govern shared resources (models, knowledge bases,
agents). Terminal, web panel, CLI and local API act as the operator
(`operator`, role `admin`).

```toml
[tools]
disable = ["tool:bash"]              # profile-wide engine baseline

[[role]]
name = "member"
mode = "readonly"                    # ceiling and default
allow = ["read", "grep"]             # per-turn toolset allowlist
budget_daily_usd = 2.0
commands = ["status", "help", "history", "memory"]
# escalate = ["bash"]               # always the admin's call (D9)

[[role.grants.path]]
dir = "/srv/reports"
access = "allow"

[runtime]
max_workers = 8                      # live engines at once (LRU idle eviction)
# sandbox_engine = true              # bubblewrap per worker (measured, opt-in)
# sandbox_members = true            # bubblewrap for non-admin users only (the team case)

[retention]
# turns_days = 365                   # 0 = keep forever (default)
```

```sh
ka-agent user invite --role member --group dev   # prints a 24 h code
ka-agent user list | disable | enable | set | reset | export | purge
ka-agent identity link telegram 12345 --role member
ka-agent kb create handbook --group dev
ka-agent kb add handbook ./plan.md --title "Q3 plan"
ka-agent agent create reviewer --persona "You review changes" --group dev
```

Each user gets their own session, memory, notes, workspace, engine home and
daily quota; sessions run in parallel (up to `runtime.max_workers`, idle
workers evicted first). Approvals route by policy (D9): within their own
grants and quota a user decides their own actions; shared resources,
over-quota actions and a role's `escalate` list go to the admin queue. An
approval is re-authorized at execute time, so a revoked grant voids it with
an `approval.stale` audit row. Offboarding pauses everything (sessions,
identities, crons) until the admin decides; `user export` writes a tar and
`user purge` deletes the data trees. Unknown or removed roles fail closed
(read-only).

Workplace channels run beside Telegram: **Slack** (Socket Mode, no public
endpoint) and **Discord** (gateway) — DMs are the person's private session,
a shared channel answers only on a mention, under a read-only per-channel
account, with native approval buttons, and answers whose sources the channel
may not see are blocked (provenance). Knowledge bases index text-like
uploads (`.md .txt .csv .json`) and sync from Notion, Dropbox or git.

The full contract is [`docs/contract/rbac.md`](docs/contract/rbac.md); the
design is [ADR-0003](docs/adr/0003-multi-session-runtime.md) and
[ADR-0004](docs/adr/0004-org-users-and-approvals.md).

A pre-0.3 install (`~/.local/share/ka-agent` + `~/.config/ka-agent`) moves
itself to the new layout on the next run.

## Staying current, switching in

```sh
$ ka-agent update check
0.8.1 → 0.9.0
$ ka-agent update
0.8.1 → 0.9.0
✓ verified
✓ installed · service restarting
```

The checksum must match before anything moves; a mismatch installs nothing.
`ka-agent import hermes` (also `openclaw`, `claude`, `codex`) brings memory
and skills from another agent.

Imports respect the rules: another agent's memory arrives as **candidates**
you accept one by one, skills land in the shared library.

## Running it for real

```sh
ka-agent service install      # units + start at login + nightly 03:30 backup timer
ka-agent service status       # service-manager state + daemon answering?
ka-agent logs -f              # the daemon's journal
ka-agent restart              # graceful stop; the service brings it back
ka-agent service uninstall    # stop and remove the units
```

`service install` is idempotent: run it again after upgrading and it rewrites
the unit files with the new binary and restarts. It refuses while a
foreground `ka-agent run` or chat holds the data root. On Linux it uses
systemd user units (`sudo loginctl enable-linger $USER` keeps it alive after
logout — the installer tells you if that is missing); on macOS, launchd.
Without a service manager (containers, WSL without systemd) run
`ka-agent run` inside a terminal multiplexer.

Backups land in `<data>/backups/<timestamp>` and rotate to the newest 7
(`--keep N` overrides; a named output is never pruned). Restore with
`ka-agent restore <dir>` — it refuses a non-empty data root unless `--force`.

## When something looks wrong

```sh
ka-agent doctor               # one line per check, each with the fix; exit 1 = fix something
ka-agent doctor --online      # also verify the provider key and channels live
ka-agent logs -n 200          # what the daemon just did
```

A chat that answers "no model configured" needs `ka-agent setup` (or
`/model provider/model`); a key rejection names the exact
`ka-agent key set …` to run. `ka-agent status` shows pauses, crashes and the
next scheduled task.

## Web control panel

On by default at `http://127.0.0.1:8480` (loopback only, `[web]` in the
config):

```sh
ka-agent dashboard            # prints + opens a one-shot login URL (10 min TTL)
ka-agent desktop              # opens the panel as a desktop window (Chromium-family `--app` mode; `--print` shows the command)
```

Chat with the agent live (streaming over SSE, tool/plan cards, file
attachments), and manage the whole agent: status, models/mode/effort/
persona, profiles and roles (created, edited and deleted from the panel),
identities with link/unlink and web pairing codes, config (schema + safe
editor), queue, tasks and cron (create/pause/resume/run), memory (review,
remember, undo), skills per role, approvals, grants, keys and secrets,
extensions (MCP add/remove, plugins/hooks/tools), doctor (with safe fixes),
logs, history, usage, audit and contacts. The theme follows the OS or can
be pinned light/dark from the sidebar. The URL sets
an `HttpOnly; SameSite=Strict` session cookie; mutations are POST-only.

Several people, one panel: `ka-agent user invite --role member` (or
**Users → invite** in the admin panel) prints a one-time invite link; that
account signs in at `/login` and gets its own session, memory and toolset,
never the admin pages (ADR-0004).

From a phone or another machine: keep the daemon on loopback and put TLS in
front (Caddy, nginx or Tailscale — the recipe is in
`docs/design/web-relay.md`); the panel installs to a home screen. A program
that is not a browser — a desktop shell, a script, another app — uses a
per-user token:

```sh
ka-agent user token create --label laptop   # the secret prints once
ka-agent user token revoke tok_ab12cd34     # access ends on the next call
```

It speaks `POST /v1/op` and `GET /v1/events` with
`Authorization: Bearer <secret>`, with the account's role (a demotion lands
on the next call).

A custom domain/relay: `ka-agent setup web` writes `web.bind` and
`web.public_url`; keep the daemon behind a TLS reverse proxy (Caddy,
nginx, Tailscale) and links use the public URL. Design and deployment:
`docs/design/web-relay.md`. Details: `docs/contract/web-ui.md`.

## Platforms

Linux first-class (plugins use bubblewrap; services use systemd user units)
and macOS (launchd; plugins run under Seatbelt, via the `sandbox-exec` that
ships with the system — compile-checked so far, not yet run on a Mac).
Windows x86_64 builds and runs: the admin endpoint is a named pipe, workers
are killed with `taskkill /T`, the service is a Task Scheduler entry, and the
terminal chat uses the console API (line mode where raw mode is unavailable);
plugins are refused there. Details: `docs/contract/windows.md` and
`docs/contract/plugins.md`.

---

## For contributors

**Layout.** `apps/ka-agent/` is the binary (daemon, chat, setup, admin CLI,
hidden `__worker`/`__mcp`); `crates/` holds `ka-agent-core` (domain types,
no I/O), `ka-agent-store` (SQLite, audit chain, FTS5), `ka-agent-port` (the
`KaPort` trait — the only crate beside the binary that may touch `ka-*`),
`ka-agent-runtime` (sessions, queue, approvals, budgets, worker supervisor,
scheduler), `ka-agent-memory` (git-backed Markdown compiled into the
engine's `MEMORY.md`), `ka-agent-channels` (Telegram + Matrix + shared
router), `ka-agent-web`, `ka-agent-plugins` (signed archives, the plugin
sandbox). `docs/contract/` is one behavior contract per subsystem; `doctor`
embeds their hash so support can compare builds.

**The ka pin.** The `ka-*` engine crates are pinned to one ka-harness git
revision, `99cd108` (v0.14.1 — the line noted in `Cargo.toml`), which
`doctor` reports as `KA_PIN`. Upgrades are deliberate: bump the revision
in every `ka-*` dependency together, keep the contract suite green
(SEED §11.3); `scripts/check-ka-deps.sh` fails CI if any one of those
pins or the boundary drifts. What the pin brings, and what Ka Agent
does with it, is recorded in `docs/design/harness-0.12-integration.md`.

**Build & test.**

```sh
cargo build --workspace && cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
./scripts/check-ka-deps.sh
```

The workspace denies `unwrap`/`expect`/`todo`/`unimplemented`/`dbg` and
forbids `unsafe`; CI runs fmt, clippy, tests and the dependency gate on
Linux and macOS, and builds the binary on Windows
(`.github/workflows/ci.yml`); `release.yml` cuts tarballs for four targets
plus a Windows zip on `v*` tags, each with a SHA-256 file and a Sigstore
build-provenance attestation (`gh attestation verify ka-agent-<target>.tar.gz
--repo jaltez/ka-agent`). Windows installs with
`irm https://raw.githubusercontent.com/jaltez/ka-agent/main/scripts/install.ps1 | iex`.

**Further reading.** `SEED.md` (architecture seed),
`docs/contract/` (subsystem contracts), `docs/adr/0001-instance-per-user.md`,
`docs/ka-interface-validation.md`, `examples/plugins/probe` (a plugin, end to
end).

## License

MIT. See [LICENSE](LICENSE).

## Security

Report vulnerabilities privately; the trust model and the scope are in
[SECURITY.md](SECURITY.md).

# Ops contract — packaging, supervision, backups (SEED.md §9.1, §13.10)

## Install (user units)

```
ka-agent service install
```

The units are generated from the running binary (`ka-agent service print`
shows them): `ka-agent.service`, `ka-agent-backup.service` and
`ka-agent-backup.timer` under `$XDG_CONFIG_HOME/systemd/user/` (Linux) or
`~/Library/LaunchAgents/` (macOS). Install is idempotent and upgrade-safe:
it rewrites the definitions with the current binary and restarts the
daemon. It refuses while a foreground `ka-agent run` or chat holds the data
root.

- `ka-agent.service` — `Restart=always` (a clean exit is also a restart;
  `ka-agent restart` drives exactly that), start-rate limited (5 in 10 min
  → the unit stops until the operator intervenes), `ProtectSystem=strict`
  with write access only to the data root and config dir. It does not
  restart on exit code 78 (a refused bot token: see Restart).
- One instance per operator profile: a second operator = a second profile
  (or template instance) with its own `KA_AGENT_DATA_DIR`. Within one
  profile, roles partition subjects (ADR-0002): the terminal/web/CLI
  remain the operator, linked identities act as their role.
- One bot token, one poller: a credential lock is held while its channel
  runs and leaves with its holder — on Linux an abstract socket name the
  kernel drops with the process, so a crash leaves nothing behind and
  never blocks a restart; elsewhere `~/.ka-agent/locks/<kind>-<hash>`,
  removed on a clean shutdown, and a stale file after a crash is free. A
  second daemon on the same credential refuses the channel and names the
  holder (as one line of plain characters: the name is the holder's word
  over a socket). The name is the network namespace's: a daemon in a
  container or a private network does not see the host's lock, and two
  pollers of one token there fight on the Bot API's 409 instead.

## Transcript export and strand retention

- `ka-agent transcript [<session>] [-o PATH]` — one session's transcript as
  the self-contained HTML page (`ka export --html`'s page, rendered from the
  strand). A session with no strand file yet is named, never invented —
  a fresh session's file lands with its first append and the session is
  bound to it at the idle that follows, so the first completed turn can
  be exported.
- `retention.strands_days` (default 0 = keep forever) — the retention pass
  deletes strand files older than the window and snapshot journals no strand
  needs any more. A strand is always kept when its session has a live worker,
  a turn still in the store or a queued message (`@turn:`/`@session:` read
  them; a resume replays them). Private conversations live in a scratch root
  and never reach the sweep.

## Backups and restore

- `ka-agent backup <dir>` — consistent snapshot: `state.db` via SQLite
  `VACUUM INTO` (safe while the daemon writes), `memory/` (git history
  included), `notes/`, and the config file. Staged then renamed; a
  pointer is recorded at `<data>/backups/latest.json` (`doctor` reports
  its age).
- `ka-agent restore <dir>` — unpacks into the data root; **refuses a
  non-empty root** without `--force`, and refuses while a daemon is
  running (admin.sock present). The drill: restore into a fresh root,
  then `doctor`, then a chat turn — `ops_e2e.rs` does exactly this.

## Restart

- `ka-agent restart` — graceful stop over the admin socket
  (`{"op":"shutdown"}`; the daemon exits 0). With the unit installed,
  systemd brings it straight back; without one it simply stops.
- The daemon registers its SIGINT/SIGTERM handlers before any channel or
  socket starts, so an early kill can never bypass the graceful path.
- A channel that stops for good — the Bot API refused the bot token —
  ends the daemon with exit code 78 (`EX_CONFIG`) and one journal line.
  The token has to be fixed before the daemon is started again; the
  systemd unit does not restart it on that code (under launchd it is
  brought back, throttled).

## doctor

`ka-agent doctor` reports, for support and §6.5: the binary version, the
ka pin (the exact crates.io version, verified against the manifest by
`check-ka-deps.sh`), the contract-suite hash (sha256 of the thirteen
embedded `docs/contract/*.md` — the behavioral contract this binary
shipped with), config presence and validity (a missing config says
`ka-agent setup`, a broken one says why), data/state/workspace state, the
engine provider-key count (ka's `.env` tier — `ka-agent key set`), git
presence (memory is git-backed; a missing git is a FAIL), bubblewrap
version (the plugin sandbox prerequisite), enabled skills, linked
identities, installed/enabled plugins, and the last backup age. Read-only;
every check names what to do about it. Two scoping rules: the service,
timer and `ka-agent logs` lines describe the profile's unit — when
  `KA_AGENT_DATA_DIR` points at another root, doctor says so instead of
  reporting that unit's state as this root's; and `ka-agent doctor --fix`
  applies the safe repairs only (data/secrets dirs to 0700, secret files
  to 0600, one line per change) — everything else stays advisory.
- The audit chain is one of its checks: `audit chain intact (N records)`,
  or `✗ audit chain broken at record N` naming what to run.

## Audit chain

`ka-agent audit verify` recomputes the audit log's hash chain: exit 0 when
every record links to the one before it, exit 1 naming the first that
does not. `/status` carries the chain's state (`audit_chain`) and shows a
line when it is broken. The runtime verifies the chain the first time
`/status` or `doctor` asks and checks each record it appends against the
verified head; a row rewritten behind a running daemon is seen by the
next explicit verify or restart, not by the cached state. The chain is
unkeyed: it catches an edit, an insertion or a reordering of the log's
rows, not an editor with write access to `state.db` who recomputes the
tail, nor a tail removed after its last verified head — the chain only
links what is there. An empty log reads as intact.

## First-run setup

`ka-agent setup` writes the config (workspace under the data root),
creates the data directories, the state store and the git-backed memory
tree, and prints the next steps. `ka-agent key set <NAME>` writes the
engine provider key (0600, upsert); `ka-agent secret set <name>` writes
channel/connector tokens. All long-running paths are strict: a missing or
invalid config is an error pointing at `init`, never a silent default.

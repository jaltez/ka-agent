# Cron, @references, AGENTS.md, calendar digest (M11)

Four operator-facing features with one shared substrate: the tasks table
carries a JSON `payload` (schema v4), and the runtime scheduler fires both
reminders and generalized cron jobs. Reminders (`kind = 'reminder'`) are
notifications: on fire, the surface gets `⏰ <text>` and no engine turn is
spent. The maintenance loop sleeps until the next due task (bounded by a
15 s interval) and wakes immediately when the daemon itself schedules
something (`scheduler_tick`).

## Cron

A cron job is a `kind = 'cron'` task whose `payload` is a `CronSpec`:

```json
{"text": "…", "source": "operator|kagent", "recurrence_ms": 3600000|null,
 "mode": {"mode": "agent"} | {"mode": "no_agent", "kind": "calendar"}}
```

- `agent` jobs submit `text` to the engine as a prompt when they fire (a
  normal turn: budget, approvals and audit all apply).
- A cron job runs the `text` snapshotted at creation; daemon upgrades
  never rewrite what an existing job asks the model. The daily briefing
  (`source = "briefing"`) bakes its full prompt into `text` when enabled
  and only time-derived `briefing_context` is added at fire time; legacy
  placeholder payloads were snapshotted once at boot (B13, logged one
  line).
- `no_agent` jobs dispatch by `kind`: to a handler the app registered
  (today: `calendar`), or to the built-in shell watcher (`shell`, below).
  No engine, no LLM. A **missing** handler drops the job: `failed`, said
  on the surface, never re-armed (nothing can ever run it). A **failing**
  handler — the calendar host was down — is a blip: the occurrence is
  recorded `failed` and reported, a recurring job keeps its cadence and a
  one-shot is spent.

**Surfaces** (same grammar everywhere):

- Chat/console: `/cron [list]` · `/cron add in <Ns|Nm|Nh|Nd> <text>`
  (one-shot) · `/cron add every <Ns|Nm|Nh|Nd> <text>` (recurring) ·
  `/cron rm <id-prefix>`.
- Engine (MCP bridge): the `cron_manage` tool —
  `{"action": "schedule", "text", "in"|"every"|"repeat"|"at"}` and
  `pause|resume|remove|trigger` by cron or trigger `id` prefix; `cron_list`
  lists the caller's crons and triggers. `watch` and `webhook` create
  triggers (below). The bridge writes the store directly (SQLite WAL) and
  never touches a live reminder.
- Shell: `ka-agent cron list|add|rm|pause|resume|run|runs` on the same
  grammar, straight on the store; `--json` is a flag of `list` and `runs`
  alone. `ka-agent watch …` is the shell's surface for triggers and shell
  watchers (below).

**Task contracts** (optional `contract` in a `CronSpec` or `TriggerSpec`
payload; absent in every payload written before it existed): what a job's
turns may do, enforced by ka's engine for the turn — evaluated before
every allow rule and before the session's mode, so a contracted turn stays
inside its bounds whatever else would waive the ask.

```json
{"outcome": "changelog only", "allowed_paths": ["CHANGELOG.md"],
 "forbidden_paths": [".env*"], "require_human_approval": ["bash"]}
```

- `allowed_paths`: workspace-relative globs (`src/**`, `Cargo.toml`,
  `src/` = `src/**`). A write outside them asks — `CONTRACT — path `x` is
  outside task contract allowed_paths […]. Proceed anyway?` — and is
  denied where nobody can answer: a trigger fire's asks are denied, so a
  webhook or schedule trigger never writes outside its bounds.
- Nobody is there for a schedule: every ask of a cron or briefing turn
  that carries no contract is declined the moment it arrives — one
  Notice to the creator, the row settled `Denied` — after the
  session-allow set and the durable rules had their say (`ka-port.md`
  §5). A contracted job's asks are its author's to answer, cards as
  usual.
  `forbidden_paths` is denied in every mode and may be absolute.
  `require_human_approval` names tools or globs (`bash`, `github__*`,
  `bash:git push*`) that always ask. `outcome` is one line the model sees
  with every turn (`<task-contract>`).
- Path clauses gate `write`/`edit` targets, not shell commands: a contract
  that must bind the shell names it, `--confirm bash`. ka's `verify` and
  `max_diff_lines` are not taken — the first is a shell command the engine
  runs ungated, the second is counted over a whole strand — and a payload
  carrying either does not load.
- One grammar on every surface, before `--` and `--if`: `--allow <glob>`,
  `--forbid <glob>`, `--confirm <tool>` (each repeatable) and
  `--outcome <text>` (the job's own text when absent). `/cron add every 1d
  --allow CHANGELOG.md --confirm bash update the changelog`, the same on
  `/watch schedule` and `/watch webhook` and on `ka-agent cron add` /
  `watch add`; the web form and the `task_add`/`task_webhook` ops take the
  flags on one line (`contract`); the model's `cron_manage` takes `allow`,
  `forbid`, `confirm` and `outcome`. A contract needs at least one clause;
  a reminder or a shell watcher takes none — neither runs a model turn.
- A cron's contract is bound for its turn alone, on the live worker: the
  engine confirms the load before the prompt goes out, and the next turn
  replaces or lifts it. A message under a contract is never steered into a
  running reply — it queues and runs as a turn of its own, and keeps its
  contract in the queue (`queue.contract`, schema v25). No turn starts
  under a contract that failed to load: the message is refused with the
  reason, a queued one is dropped with it. A trigger's is bound at open on
  its own worker (`[spec] contract`), which refuses the open when the file
  does not parse.
- A contract ask is a person's to answer every time: `always` and "allow
  for this session" refuse it, and no stored rule or session-allow answers
  it (`rbac.md`).

**Recurrence semantics**: `every N…` interval (model jobs: ≥ 60 s), or
operator `every day at HH:MM` / `every <weekday> at HH:MM` in the
configured local timezone — no raw cron expressions. Durations are capped
at 366 days (`parse_duration` refuses
more; `now + ms` can never wrap i64). After a successful fire the next
occurrence is computed by skipping missed occupations (`while next <= now`,
overflow-checked), so a laptop that slept for three days fires once, not 72
times; an unrepresentable schedule fails visibly instead of spinning.

**Late and missed fires (SEED.md §7.2)**: a due fire that sat overdue still
fires within the grace hour — with the lateness on the notification
(`⏰ stretch (late by 5m)` / `cron: … (late by 40m)`); lateness under a
minute goes unmarked. Overdue beyond that hour, one-shots are recorded
`missed` (a terminal task status, off the live set) and reported
(`⏰ missed: … (overdue by 2h)`); recurring jobs keep their schedule — the
missed occupation is skipped with a note and the job re-arms strictly
after now. Times render via `ka_agent_core::fmt_interval` (truncate to
the largest unit).

**Races and restarts**: firing claims the row `queued → running`
conditionally — a cancel or pause that lands first or mid-flight wins and
the fire loop skips or leaves the row alone (never resurrects a cancelled
job). A crash mid-fire leaves the row `running`; the next boot reconciles
it to `interrupted`, shown as `[paused]` and resumable. `pause` maps to
the existing `interrupted` status (operator-driven reconciliation),
`resume` re-queues.

**Never steered, never stacked**: a fire that lands while its creator's
session is busy never interrupts or steers the running turn — a scheduled
prompt is nobody's message to it. A one-shot waits in the durable queue
and keeps its tool narrowing there (`queue` rows carry `tools`, schema
v23; the drain re-clamps them against the role); a recurring job whose
previous scheduled turn is still running, or still waiting, skips the
occurrence (`runs` row `skipped: a scheduled turn is still in flight`) and
keeps its cadence. A gate that cannot run at all (spawn error, timeout)
judges nothing: the occurrence is recorded `failed` (`gate did not run`)
and reported, a recurring job tries again at its next fire and a one-shot
is spent. `cron run` refuses a paused job (a run
would silently lift the pause); `run` and `resume` never overwrite a fire
in flight.

**Shell watchers** (`/watch <when> <name> -- <command>`, v3 #1): a cron
row whose title is the name and whose `mode` is `no_agent` with the
built-in kind `shell` — the text is the command. Each occurrence runs it
`sh -c` (Windows `cmd /C`) in the creator's workspace under the gate's
30 s ceiling, with no model and no tokens. Exit 0 with no output is
silence: the job simply re-arms — no event, no run row. Output is a
`⏰ watch <name>: <first lines>` notice (12 lines, 800 characters at most)
and a `fired` run row. A non-zero exit, a spawn error or a timeout is said
once (`exited with exit status N — <first lines>`, `could not run — <why>`),
recorded `failed`, and a recurring watcher keeps its cadence. `--wake`
makes it a wake-watch instead: an ordinary agent cron whose `gate` is the
command and whose payload carries `gate_must_print: true` (absent in every
payload written before the rule existed). A wake-watch's occurrence runs
only when the gate printed something, is announced as `⏰ watch <name>`,
and submits a prompt with the output in `<gate-output>`; quiet hours and
the model preflight apply to it as to any agent cron. A watcher of either
kind is the operator's alone, from a local surface — it is a shell command,
exactly like a gate, and `/cron add --if` follows the same rule.

## @references

Any free-text message (console, Telegram, Matrix) can inline context with a
word starting with `@`:

| Form | Expansion |
| --- | --- |
| `@<path>` | file content (8 000-char cap, read is byte-bounded at the source), workspace-relative or absolute — an image file is the exception: it stays a reference and rides along as an image input |
| `@<dir>` | shallow listing (depth 2, 50 entries, dirs get `/`) |
| `@turn:<prefix>` / `@t:<prefix>` | that turn's question and answer |
| `@session:<prefix>` / `@s:<prefix>` | that conversation's header (short id, owner, created date, turn count) plus its last three exchanges, each citing its turn id |
| `@https://…` | the URL body, under the `http_get` grant + SSRF rules |

The expansion replaces the token **before** `handle_message`, so it is
persisted in `turns.inbound_text` — auditable and searchable via FTS.
Failures are visible markers (`[ref @x: not found]`,
`[ref @url refused: no grant …]`), never a dropped message. Total
expansion budget: 24 000 chars, then `… [refs truncated]`. Words like
`bob@example.com` are not references (only a leading `@` counts).

An image reference is the exception to the replacement above: its token
is what is persisted. The bytes are read when the turn is submitted,
inside the sender's file scope, so they survive the queue and a retry;
under a model that takes no images the turn's text names the file as
saved and not attached.

`@<path>` reads inside what the caller may read, as `__guard` holds the
engine's `read`. ka-agent's own files are never expanded by anyone: the
secret store, the admin token, the engine `.env`, the backups (a copy of
the store — identities, the pairing code, every conversation — with the
memory, the notes and the config; the secrets are not backed up), the
scratch tree (`tmp/`: the preflight gate's `.env`, private conversations'
engine files) — all but the backups for every other instance under the
base directory too: the default profile, a named profile, an instance
kept beside them — less what lies inside a configured workspace (a
project of the operator's with a `config.toml` of its own keeps its own
files). Nor the pseudo-filesystems (`/proc/self/environ` is the
daemon's environment): a path that goes under `/proc`, spelled there or
through a link that leads there, is never touched. A role references
only its workspace and its `[[role.grants.path]]` allows; a deny grant
holds. A reference spells at most 64 path components. The path is
resolved first, so a `..` or a symlink out of bounds lands where it
really points, and a directory listing leaves out what the caller may
not read. What is read is what was checked: the file is opened, its
location read off the open descriptor, and that location held to the
same rule — it must name, in the daemon's own mount namespace, the very
file that was opened — so a link swapped between the check and the read
reads nothing, and the listing is of the directory that was opened (on
Windows the location is the resolved spelling: there the check and the
open are two steps). An instance rooted elsewhere (`KA_AGENT_DATA_DIR`)
is not known to another one.
A refusal is the same marker whether or not the file exists:
`[ref @x: outside your granted paths]` for a role, `[ref @x: path not
allowed]` for the operator (the protected directory is named in the
journal, not the chat); the journal gets one line
(`refs: @x refused for <user>: …`).

`@turn:` and `@session:` honor `rbac.md`'s History row: a non-admin caller
only ever resolves ids of their own partition — another user's turn or
session renders the same `[ref …: not found]` marker as a missing one (no
existence leak); the operator's history view keeps seeing everything.

## AGENTS.md

On every boot, the runtime writes `AGENTS.md` into the workspace **only if
absent**. An operator's or repo's own AGENTS.md is never touched. The file
is static: what ka-agent is, where memory lives, the operator commands, the
approval/budget precepts. A read-only workspace logs a warning and boots.

## Calendar digest

`/calendar add <url-or-path>` registers a `no_agent` cron (kind
`calendar`) that fires daily at `calendar.digest_time` (default 08:00), a
local wall-clock time in the configured zone, and renders the ICS source's
next 24 h as text. `/calendar today` renders it on demand; each user's
digest is their own. The source is checked before anything is written (a
URL needs its grant, a path must exist), and the caller's earlier digest
gives way only once the new one exists. No engine involved.

ICS support:

- `VEVENT` with `SUMMARY`, `DTSTART`, `DTEND`, `RRULE`, `EXDATE`; line
  unfolding per RFC 5545.
- Window: the operator's local day `[today 00:00, tomorrow 00:00)`; lines
  `HH:MM[-HH:MM] SUMMARY` (or `(all day)`), sorted by start.
- Times: `…Z` is UTC, `TZID=Area/City` is that zone, a bare time is
  floating (the operator's zone); every time is shown in the operator's
  zone.
- Recurrence: `FREQ=DAILY|WEEKLY|MONTHLY` with `INTERVAL`, `BYDAY` (weekly,
  plain day names), `COUNT`, `UNTIL` is expanded inside the window, stepped
  in the event's own zone (DST-correct); `EXDATE` occurrences are skipped.
  Other rules (positional `BYDAY=1MO`, `BYSETPOS`, yearly…) are noted as
  `N recurring event(s) with rules this digest does not expand`.
- URL sources need the `http:get:<host>` grant (plus `http:get:private` for
  private targets) exactly like the `http_get` tool; file paths are the
  operator's own machine, unrestricted (read-only).

## Triggers (ADR-0005)

An inbound trigger is a `kind = "trigger"` task row whose payload is a
`TriggerSpec` (beside `CronSpec`), fired by the same scheduler. Exactly two
kinds:

- `schedule` — the cron grammar (`when.rs`: `every day at 09:00`, fixed
  intervals, one-shots) with the optional zero-token shell `gate`; quiet
  hours defer a scheduled fire exactly like a cron's.
- `webhook` — fires when a delivery to `POST /api/hook/<hook-path>` is
  accepted (see `web-ui.md`'s hook row): per-trigger secret as the only
  auth, 16 KiB default / 64 KiB max body cap, optional regex `filter`
  over the normalized body (match → fire; no match answers
  `{"ok":true,"filtered":true}` and arms nothing), idempotency by the
  sender's `event.id` (`X-Event-ID` header, else the body's
  `id`/`event.id`) in the `trigger_events` table — replays answer
  `{"ok":true,"dup":true}`.

**Surfaces**: `ka-agent watch list` (a webhook's address, and whether
its secret is set), `watch add webhook <hook-path> <prompt…>`
(`--secret`, `--filter`, `--max-body-kib`, `--tools`, `--preflight`, and
the contract flags `--allow`, `--forbid`, `--confirm`, `--outcome`),
`watch add schedule <every …> <prompt…>` (`--gate`, `--tools`, and the
same contract flags), `watch add
watcher <every …> <name> [--wake] -- <command…>` (the operator's alone: no
model runs, you hear from it only when it prints), `watch
pause|resume|run|runs|rm <id>`, and `watch scope <id>
automation|creator` (webhook only); `--json` is a flag of `list` and `runs`
alone. From chat, `/watch webhook <path> <prompt…>` and `/watch schedule
<every …> <prompt…>` create the same two kinds (`--filter '<regex>'`,
`--secret`, `--max-body <KiB>`, `--tools a,b`, `--preflight`; a schedule's
`--if '<command>'` is the operator's alone), and `/watch` (the list),
`/watch rm|pause|resume|run|runs <id>` and `/watch scope <id>` cover
watchers and triggers alike. Every surface shares one rule set
(`trigger_ops`): the path is 1–3 segments of `[a-z0-9_-]`, a lane a live
trigger already owns is refused, a filter that does not compile is refused,
and the report names the secret still to be set — while it is unset the
lane answers 404. A paused webhook keeps collecting its deliveries; `run`
is schedule-only (a webhook fires when something POSTs to it). Two more
surfaces ride on it: the web panel's Tasks page (a form for a schedule
trigger and one for a webhook, the list with the lane's address and secret
state, and pause/resume/run/remove per row — `web-ui.md`) and the model's
`cron_manage` (`watch`, `webhook`, and the id operations — `mcp-bridge.md`;
a shell watcher has no action there by design).

Both kinds run as their creator, under the cron identity rule verbatim:
the role is re-resolved from the user row at fire time and `tools` are
re-clamped against it — a demoted user's trigger narrows at the next fire,
never widens. Every fire submits into the trigger's pinned lineage
session (one session row per trigger, strand resumed across fires), never
the creator's live chat. A schedule-kind trigger's turn source is
`trigger:sched:<task id>`; a webhook delivery's is `trigger:<task id>`.
Every fire publishes that source — and its memory scope — in the per-user
turn context before it opens the worker, so the bridge gates read them.
**Memory scope**: the payload's `memory_scope` is `automation` (the
default; absent in every payload written before the scope existed) or
`creator`, the webhook creator's explicit opt-in. An `automation` fire
runs inside the schedule-trigger bracket: it installs the automation
memory compile and restores the full one when the fire settles (success
or failure), gets no recall block, and is refused by `memory_search` and
`memory_propose`. A schedule trigger always runs `automation`, whatever
its payload says (`memory.md`, "Webhook memory scope"). Operators set a
webhook's scope with `ka-agent watch scope <id> automation|creator`;
schedule triggers refuse the command. An `automation` fire also writes a
per-trigger active marker so a concurrent live turn's memory tools fail
closed, and clears it at the tail (stale markers expire after one hour).

A trigger may carry a task contract ("Task contracts", under Cron). Its
fire has nobody to answer a contract ask, so a write outside
`allowed_paths` is denied and audited (`deny: a trigger turn may not ask`),
and a forbidden one is refused outright; the fire itself completes.

Degradation contract: every fire appends a `runs` row
(`kind = "trigger"`, `ref_id` = task id; the preflight gate adds
`kind = "preflight"` rows for its own spend). Consecutive failed fires
count on the spec (`error_streak`); at 3 (`TriggerSpec::ERROR_STRIKES`)
the task pauses as `interrupted` with exactly one Error notice
(`ka-agent cron resume <short>` re-arms it — a webhook delivers its
queued event then); a success resets the streak. Per-trigger in-flight
cap 1: a fire while the lineage session still holds a queued or running
turn records `skipped: previous run still in flight` and does not stack;
a *delivered event* is durable (`queue` rows on the lineage session) and
delivers on the next armed fire. The optional preflight gate (cheap LLM
triage, no memory/tools, scratch engine-home) answers `[SKIP]`/`[RUN]`
and fails open.

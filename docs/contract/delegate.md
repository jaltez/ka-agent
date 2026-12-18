# Delegate contract — the supervised, write-capable child

Status: implemented 2026-12, verified by
`crates/ka-agent-runtime/tests/delegate.rs` (a scripted mock child behind
the worker protocol) and `apps/ka-agent/tests/delegate_e2e.rs` (the real
binary, its scripted engine and the real `kagent` bridge). The child
lives in `runtime/delegate.rs`; its asks go through the one ask path
(`runtime/events.rs`, `ask_arrival`) the session's own worker uses.

## Config

```toml
[delegate]
enabled = false          # offer kagent__delegate at all
max_concurrent = 1       # children at once across the daemon
timeout_secs = 900       # per child, approval cards included
max_report_chars = 6000  # cap on the report fed back into the session
```

## The tool

`kagent__delegate{task, tools?}` — `task` is required (≤ 4000 chars);
every `tools` entry is one of `bash`. Effect `Spawn`: it spends model
turns and a worker slot and may write, so ask mode raises the card like
`kagent__scout`'s and it never joins the auto-allow profile. The bridge
lists it only while `delegate.enabled` is on; the handler refuses
otherwise.

## The start returns at once

The engine's `__mcp` relay gives a tool 120 s and a card can wait longer,
so the call never waits for the child. `Runtime::start_delegate`:

1. takes a permit (`delegate.max_concurrent`); none free answers
   `delegate is busy (N running) — try again shortly` and starts nothing;
2. claims a worker-pool slot under the spawn handshake, counted like a
   scout's (`scouts_live`); a full pool answers busy and starts nothing;
3. opens the child through the parent's `prepare_open` — the parent's
   partition, a fresh strand (`StrandSelector::New`), the session's
   effective mode (a readonly session's child is readonly), without the
   `kagent` bridge (`KA_AGENT_NO_BRIDGE`: no bridge tool is ever in its
   toolset, and the bridge's handshake would queue behind the tool call
   that started it) — and submits the prompt;
4. replies `delegate <short id> started — its questions arrive as
   approval cards; its report comes back as the next turn`.

The child then runs under the daemon, outside the tool call. A `/new`
that resets the session while the child is opening kills it at once: the
fresh conversation owns nothing of it.

## Toolset

`{read, glob, grep, write, edit}` plus `tools ∩ {bash}` when the task asks
for it, each entry intersected with the role's toolset (`role_toolset`;
no allowlist for admin, a role's subtractive specs narrow the opt-in as
they narrow a cron's tools). Always an explicit list, never `None` (on the
wire `None` means every tool). A role allowlist of `[read]` yields
`[read]` even with `tools: ["bash"]`. No bridge tool is ever in it: a
delegate can neither nest another delegate nor start a scout.

## Prompt

A `<ctx … via="delegate"/>` line, the instruction (it may write inside
the workspace; a question it raises goes to the operator as a card;
report what it did, what it changed and what it could not), then the task
in `<delegate-task>`. Never the parent transcript.

## The session stays busy while a delegate is live

The parent's turn may finish; the session does not go idle, the queue
does not drain and the turn watchdog does not fire until the child ends
— two engines never work one workspace at once. Inbound messages queue
exactly as they do mid-turn (never steered into the child, never into the
idle parent; an interrupt word has nothing to abort). The child's own
tool row (`tool: "delegate"`) is open from start to end: the terminal
status line reads it as `⧖ delegate running`. When the parent's turn ends
under a live child the transcript gets one note, `delegate <id> running —
the session stays busy until it reports`. A plan's verify waits for the
report turn.

## Asks are the session's cards

The child's ask takes the one ask path, unchanged: D9 routing (a member's
self-scope card stays theirs, anything shared escalates), the
session-allow set, the durable rules, the instant denials (a delegate of
a scheduled turn is `Unattended`; `SandboxLocked` applies), checkpoints
through `answer_allow` (a row under the parent's session, the child's
turn id), TTL expiry in `expire_approvals`, orphan denial, `/y`, `/n`,
`/y <id> session|always` and the web buttons. The card question is
prefixed `delegate <short id>: `; the rules and the session-allow set key
on the engine's question underneath. The engine ask is answered through
the DELEGATE's port: every armed ask sits in the runtime's registry
(`Shared::delegate_asks`: approval id → engine ask id, the child's port,
the call behind it), consulted by `decide`, `expire_approvals` and
`answer_allow`. When the delegate ends, whatever is still registered is
denied and settled like an orphan. A `/stop` that aborted the parent's
turn does not reach a delegate's card: the stop is over when that turn is.

## Child events

Text is collected, not streamed. `CallStarted`/`CallFinished` reach the
parent's surfaces as the parent's own tool rows do, stamped the same,
tagged `delegate:<tool>`. Every `TurnFinished` is metered on the parent
(`Runtime::charge_child`). `EngineClosed` fails the run.

## Completion

Close the port; free the slot and the permit; one `runs` row (`kind =
"delegate"`, `ref_id` = the parent turn id, status, cost, tokens); then
one runtime-authored item at the FRONT of the parent session's queue —
`<delegate-report id="<run id>" status="done|failed|timeout"
denied_asks="N">` + the escaped report (capped at
`delegate.max_report_chars`, `…[truncated]`) + `</delegate-report>` — the
plan verify/repair cycle's follow-up pattern (`QueueItem::new(sid, text,
source)`), with the parent turn's source so the report turn answers where
the parent did (a scheduled parent's report is a scheduled turn). The
report is not echoed as an inbound message. Then the session may go idle.

## Deadline

`delegate.timeout_secs` bounds the whole run, cards included. At the
deadline the child is killed, its pending asks are denied (audited:
`deny: the delegate hit its deadline`) and settled, the status is
`timeout`, and the report is enqueued.

## Stop, new, private

`/stop` aborts the parent's turn only (with a delegate alone live it
answers `delegate <id> still running — /stop ends the parent turn only`).
`/new` kills the session's live delegates; nothing of them, their reports
least of all, reaches the fresh conversation. `user disable` and role
removal are covered by the existing re-authorization at decide time.
Private conversations may delegate: the report stays inside the private
session and is never indexed. The engine's own hands `team`, `delegate`
and `external_agent` stay disabled (`OVERLAY_DISABLED_HANDS`): this is the
daemon's delegate.

## Limits carried by design

- No nesting (a child's toolset has no bridge tool), no parallel
  delegates inside one turn beyond `max_concurrent`, no remote or
  container workers.
- A delegate does not inherit its parent turn's task contract.
- A delegate's checkpoint row carries the run id as its turn: `/rewind`
  lists it (`before delegate <id>: …`) but re-proposes nothing.

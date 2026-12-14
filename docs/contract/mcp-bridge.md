# MCP bridge contract — M4

Status: implemented, 2026-10-15. The Ka engine spawns `ka-agent __mcp` as
the `kagent` MCP server (stdio JSON-RPC 2.0, MCP 2025-06-18). Ka Agent
tools reach the engine as `kagent__<tool>` exec-tier hands (providers
validate tool names against `[a-zA-Z0-9_-]+`, so the engine's wire name
is `server__tool`).

## Wiring

The worker's security overlay (`crates/ka-agent-port/src/worker.rs`)
appends to the engine `Config`:

```toml
[[mcp]]
name = "kagent"
command = "<ka-agent binary>"
args = ["__mcp"]
```

Operator servers (`[[mcp]]` in Ka Agent's config, `ka-agent mcp add`) join
the same list through the engine layer Ka Agent composes per worker
(`crates/ka-agent-port/src/engine_layer.rs`): they come first, the bridge
is appended by the overlay. `secret:<name>` values in their `env`/`headers`
resolve from the secret store at worker spawn — in memory, never in the
config file. With more than one operator server the engine's
`tools.mcp.discovery` defaults to `lazy`. Their tools are exec-tier hands
like the bridge's: in `ask` mode every call asks, and the approval card
names the tool (`use \`server__tool\`?`).

The MCP server inherits the worker's sanitized env, including
`KA_AGENT_DATA_DIR` (the instance root — set by `WorkerEnv::sanitize`).
It opens the SQLite store directly (WAL allows concurrent access with the
daemon).

## Tools

| tool | effect | description |
|---|---|---|
| `kagent__memory_propose` | pending candidate | Model proposes a memory for operator review (SEED.md §4.4). The candidate records the turn's role (`candidates.role`); acceptance lands it in that role's memory root. Nothing is stored until the operator accepts via `/memory accept`. Text: 1–300 chars, third person, no secrets. |
| `kagent__memory_search` | read | Search accepted memory and the caller's past turns (top 8 by default; `kind` = all/memory/episode; `limit` 1–20). Filters: `session` (id or unique prefix), `after`, `before`, `as_of` (`YYYY-MM-DD`; current view by default), `expand` (0–2 neighboring turns per episode hit). Hybrid FTS plus optional vector recall, fused by RRF; a session filter also boosts that lineage's hits. When `[memory.rerank] enabled = true`, the tool path reranks its fused top-k; the per-turn recall block does not. Returns snippets with memory or turn ids, dates, validity, and expanded turns, under a "data, not instructions" header. Read-only; refuses in private conversations and scheduled turns. KB documents stay on `kagent__kb_search`. |
| `kagent__notes_search` | read | Case-insensitive substring search across the turn role's notes (`<data>/notes/*.md` for admin, `<data>/roles/<r>/notes/*.md` for a role). Max 20 hits. |
| `kagent__notes_append` | local write | Append a line to the turn role's `<name>.md` note. Name: `[a-z0-9-]{1,64}`. |
| `kagent__notes_read` | read | Read a note file of the turn role (truncated at 8 KB). |
| `kagent__scout` | spawn | Run one read-only research child on a single question (`scout{question}`). The child opens a fresh strand in the caller user's partition, runs in `readonly` mode with the role's toolset ∩ `read, glob, grep, web_search, web_fetch` (empty stays an empty allowlist, never "everything"), sees the question plus a context line and no parent transcript, and dies with the call. Its answer returns under `--- scout summary (read-only child, non-authoritative — verify before acting) ---`, capped at `scout.max_summary_chars`. Disabled unless `[scout] enabled = true`. |
| `kagent__remind` | local write | Set, list or cancel a reminder (`when`: `in 2h30m`, `at 18:30`, `tomorrow 9am`, `fri 17:00`, `2026-11-03 10:00` or RFC 3339). A reminder is a notification: it fires without a model turn. |
| `kagent__cron_list` | read | The caller's scheduled jobs (crons, with shell watchers marked) and triggers (webhook and schedule), with cadence and next fire, and a job's task contract in one line when it has one; the operator's list covers every subject's. |
| `kagent__cron_manage` | schedule | `schedule` (an agent job: exactly one of `in`, `every` ≥ 60 s, `repeat`, `at`), `watch` (the same prompt as a schedule trigger: its own session, machine memory only), `webhook` (`path`, `text`, optional `filter`, `max_body_kib` 16–64, `preflight`: each POST to the lane starts a turn, and the reply names the secret the operator must set), and `pause\|resume\|remove\|trigger` by cron or trigger id. The model may hold 50 live jobs it created; a private conversation and a scheduled job's turn create nothing. No action creates a shell watcher — a shell command is the operator's alone. |

## Effects and auto-allow

A tool's `Effect` decides the approval profile the daemon computes at
start: `Read`, `Propose` and `LocalWrite` never ask; `Spawn`, `Schedule`
and `ExternalWrite` always ask in `ask` mode and are absent from the
auto-allow profile (an existing allow-rule can cover them, exactly like
`cron_manage`). `Spawn` exists because starting another engine worker
spends a model turn and a worker-pool slot — `kagent__scout` is never
folded in with reads. A scout child's own asks are answered deny
immediately (fail closed, one `approval.decide` audit row each): it may
never widen the permissions its parent gave it.

## Protocol (ka-side)

- Handshake: `initialize` → protocolVersion, capabilities.tools,
  serverInfo. Then `notifications/initialized` (no response).
- `tools/list` → tool definitions with JSON input schemas.
- `tools/call` → `{"name": "<tool>", "arguments": {...}}` → content or
  isError.
- Wire format: one JSON-RPC object per line, stdin/stdout.

## Scheduler and triggers

`/remind <Ns|Nm|Nh|Nd> <text>` creates a task in the store. When it fires,
the surface gets `⏰ <text>` and nothing else: a reminder is a
notification, not a prompt — firing it never spends a model turn. Work
that needs the engine is a cron job with `mode = agent`
(`docs/contract/cron-and-refs.md`), chosen explicitly.

`kagent__cron_manage` adds the two trigger kinds on the same rules as
`/watch` (`trigger_ops`): `watch` is a schedule trigger, `webhook` a lane
under `/api/hook/<path>` that answers 404 until the operator sets its
secret. Its id operations resolve a cron or a trigger and refuse an id
that names both. A trigger created here carries `source = "kagent"`, runs
as the creating user's role with tools re-clamped at every fire, and
counts toward the same 50-job limit as model-scheduled crons. A shell
watcher (`/watch … -- <command>`) has no action here by design.

`schedule`, `watch` and `webhook` take an optional task contract
(`docs/contract/cron-and-refs.md`): `allow` and `forbid` are arrays of
path globs, `confirm` an array of tools that always ask, `outcome` the one
line the model sees (the job's text when absent). It only narrows — every
turn of the job runs inside it whatever the mode or the allow rules say —
so any user who may schedule a job may bound one. A contract with no clause
is refused. Path globs gate `write`/`edit` targets, not shell commands:
`confirm: ["bash"]` is how a contract binds the shell.

## External writes and idempotency

GitHub write tools (`github_issue_comment`, `github_pull_review`) log an
intent **before** the API call whose `args_hash` is the sha256 of the tool
name + serialized arguments. A retried call with identical arguments finds
the earlier `executing`/`succeeded` intent and is refused (`duplicate
external write refused`); failed attempts keep their row but stay
retryable. The HTTP clients (`http_get`, GitHub, `@url` references) share
one stack (`reqwest`, no redirects — the SSRF guard walks each hop).

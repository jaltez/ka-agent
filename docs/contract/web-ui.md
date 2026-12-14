# Web UI contract

## Binding and the public URL

`[web] bind` is an IP (default `127.0.0.1`; IPv6 literals work) and
`[web] public_url` is the absolute http(s) base printed in login/pairing
links. A wildcard bind is not a URL: the local URL stays `127.0.0.1`.
`ka-agent setup web` writes both; `doctor` warns when the panel is bound
beyond loopback (pairing codes travel over it — put TLS/reverse proxy in
front, `docs/design/web-relay.md`).

## Accounts (ADR-0004, D8)

- `ka-agent user invite [--role member] [--group dev]` → a one-time code
  (24 h, five attempts, table-backed so several invites can be
  outstanding). `GET /invite` redeems it with a new password and creates
  the account (argon2id PHC string in `users.pw_hash`).
- `GET /login` (username + password) sets a server-side
  `HttpOnly; SameSite=Strict` cookie backed by the `web_sessions` table, so
  sessions survive a daemon restart; they are swept on access at expiry.
- A non-admin user is **chat-only**: `/`, `/op` (`status`, `say` and
  `history` — never `command`), `/upload`, `/file/*`, `/events` and the
  static scripts. Every other page answers
  `403 this web session is chat-only`. `/events` is filtered to envelopes
  stamped with the user's own `web:<username>` source, so escalations and
  other users' turns never reach it.
- The admin user (role `admin`) sees the full panel: status, profiles,
  config form (`/settings`), tasks, memory, skills, approvals, audit, and
  the account/resource pages (`/users`, `/groups`, `/kb`).
- 5 failed password verifies per username per 15 minutes lock that
  username out (audited).
- Role is re-derived per request from the user row; the daemon never
  trusts a role or username asserted by the client.
- **App tokens** (`ka-agent user token create --user <name> [--label …]`):
  a per-user credential for a program that is not a browser. Only its
  SHA-256 is stored (`api_tokens`); the secret prints once. It reaches
  `/v1/*` only (`whoami`, `op`, `events`), speaks as `app:<username>` —
  never a local source, so a shell watcher refuses it — and the account's
  role is read per request: a demotion, a disable or a `user token revoke`
  lands on the next call, and an open stream closes at its next non-delta
  event (≤ 25 s).
- `ka-agent pair web` and `POST /pair` are gone; the account path is
  `user invite`.

_M7, SEED.md §10 Phase 4; redesigned v0.8._

A loopback-only HTTP/1.1 server inside the daemon (`ka-agent-web`), serving
server-rendered HTML plus one embedded stylesheet (no external assets, no
CDN, no asset pipeline; light/dark via `prefers-color-scheme`). The chat
page is a shell — the chatbar's chips, an empty `#log` and the composer —
and talks to the daemon the way the terminal client does, through the
operator protocol (`admin-socket.md`): the script asks `status` for the
session (mode, model, private), `history` for the transcript, and reads
`/events` for what happens next. It loads `/static/chat.js` — the only
script, same-origin under a strict CSP — and builds DOM nodes only (never
`innerHTML`), so model Markdown can never become markup. Answers are
rendered Markdown: the same subset as every other surface (bold, `code`,
http(s) links, bullets, headings, fences), drawn by the script for every
turn, the transcript's and the live one alike: streamed raw while the
turn runs, redrawn rendered when it settles, and the whole answer — which
the daemon delivers right after `turn_finished` — lands in that same
bubble, once. The server renders no turn.

The same page installs on a phone or a desktop as an app (the manifest and
icon below, both served by the daemon); a program that is not a browser
reaches the daemon through `/v1/*` on a per-user app token. Both speak the
same operations and the same sequenced stream, so a new shell adds no
server code.

## Enabling it

| Step | Command |
|---|---|
| Start the daemon (UI on by default) | `ka-agent run` |
| Override the port for one run | `ka-agent run --web-port 8480` |
| Turn the UI off | `ka-agent config set web.enabled false` |
| Mint a login link | `ka-agent dashboard` (one-shot URL; respects the configured port) |

`[web] enabled` defaults to `true` and `port` to `8480`, so a plain
`ka-agent run` serves the panel on `127.0.0.1:8480`; `--web-port` overrides
the port for that run and `web.enabled = false` disables it. `ka-agent
dashboard` mints a one-shot token in the daemon's store (`meta` key
`web_auth_token`) with a 10-minute TTL and prints
`http://127.0.0.1:<port>/auth?token=<token>`.

## Auth flow

1. `GET /auth?token=<token>` — the operator's one-shot login: validates and
   **consumes** the token (a second use is `401`), then answers `303` with
   `Set-Cookie: ka_session=<32 random bytes hex>; HttpOnly; SameSite=Strict;
   Path=/; Max-Age=86400` (`; Secure` when `[web] public_url` is https) and
   `Location: /`. It authenticates the admin user.
2. `GET|POST /login` and `GET|POST /invite` are the account entry points
   (public, rate-limited by the username lockout).
3. Every other route requires a valid `ka_session` cookie backed by
   `web_sessions`; otherwise `401`. Sessions expire after 24 h and are
   swept on access.
4. Every mutating form POST requires the `X-Ka-Agent: 1` header —
   `/op`, `/upload`, `/login`, `/invite`, `/logout`,
   `/identities/*`, `/roles/*`, `/settings`, `/approvals/decide` and every
   other mutation. A POST without it is refused before it can act.

## Routes

Everything except `/healthz`, `/auth`, `/login`, `/invite`,
`/manifest.webmanifest`, `/icon.svg` and the bearer-token `/api/*` group
requires a valid session cookie — or, for `/v1/*`, an app token.

| Method | Path | Content |
|---|---|---|
| GET | `/healthz` | `ok` (unauthenticated liveness) |
| GET | `/auth?token=…` | login, sets the cookie |
| GET | `/` | chat: a shell the script fills — the last 20 turns from `history` (a first-visit hint when there are none), SSE live updates, Markdown rendered; `#log` carries the viewer's `data-source` (`web:<user>`) and a streamed event lands only in the pages of that source — or in every page when it carries none — so two tabs signed in as different users never show each other's reply; the composer carries a `🕶` button that starts a private conversation (`/new private`) |
| GET | `/static/chat.js` | the chat script (same-origin, CSP-gated, `no-store`) |
| GET | `/static/ui.js` | the UI script: theme preference (system/light/dark via `localStorage` + `data-theme`), loaded on every page |
| GET | `/static/admin.js` | the admin chrome script, loaded on the operator's pages: absolute sidebar badges from the `badges` operation after each event, and a throttled reload of `/approvals`, `/memory` or `/tasks` when an event changes their table; never reloads the chat and opens no second stream there |
| POST | `/op` | one operator operation as JSON, for the panel's script (`admin-socket.md`, Operations; requires the `X-Ka-Agent: 1` header): every session asks for its own `status`, `say` and `history` - the chat page is made of them - and an admin session adds `command`, the accounts set (`users`, `groups`, `user_*`, `group_*`), the resources set (`knowledge`, `kb_*`, `agents`, `agent_*`), the configuration set (`config`, `config_set`), the status and model set (`status_view`, `model`, `model_set`, `model_mode`, `model_effort`, `persona_set`) and the live set (`queue`, `queue_*`, `tasks`, `task_*`, `approvals`, `approval_decide`, `memory`, `memory_*`, `keys`, `keys_*`, `mcp_*`, `extensions`, `logs`, `skills`, `skill_toggle`, `tools_disable`, `grants`, `grant_*`, `profiles`, `role_*`, `identity_*`, `history_view`, `usage`, `audit`, `intents`, `contacts`, `badges`) - the `/users`, `/groups`, `/kb`, `/agents`, `/config`, `/status`, `/models`, `/queue`, `/tasks`, `/approvals`, `/memory`, `/keys`, `/extensions`, `/logs`, `/skills`, `/profiles` and `/grants` pages render from or save through the same operations; the request and the reply are exactly as the local endpoint speaks them, with the session's user and source (`web:<user>`) standing in for the operator; every other name is `404`, a body over 64 KiB `413`, a body that is not JSON `400` |
| GET | `/v1/whoami` | `{"ok","user","role","source"}` for the token's caller (`app:<user>`) — what a program asks first; `401 {"error"}` when the token is unknown, revoked or its account disabled |
| POST | `/v1/op` | the same operations as `/op`, for an app token (`Authorization: Bearer ka_...`): the chat three (`status`, `say`, `history`) for every token, and the admin sets (accounts: `command`, `users`, `groups`, `user_*`, `group_*`; resources: `knowledge`, `kb_*`, `agents`, `agent_*`; configuration: `config`, `config_set`; status and models: `status_view`, `model`, `model_set`, `model_mode`, `model_effort`, `persona_set`; live: `queue`, `queue_*`, `tasks`, `task_*`, `approvals`, `approval_decide`, `memory`, `memory_*`, `keys`, `keys_*`, `mcp_*`, `extensions`, `logs`, `skills`, `skill_toggle`, `tools_disable`, `grants`, `grant_*`, `profiles`, `role_*`, `identity_*`, `history_view`, `usage`, `audit`, `intents`, `contacts`, `badges`) when the account is an admin; the reply is the local endpoint's own JSON; no `X-Ka-Agent` header (a token is no ambient credential); same body caps |
| GET | `/v1/events` | the SSE stream for an app token: the same frames, `id:`/`Last-Event-ID` resume and role filter as `/events`; the token is re-checked before each non-delta event (at most once a second) and each keepalive, and the stream closes when it no longer resolves |
| GET | `/events` | the SSE stream (one `data:` frame per sequenced bus envelope; `id:` carries the `seq` so a reconnect with `Last-Event-ID` replays exactly the gap the daemon still holds; a seq from before a daemon restart, or one older than that, yields one `(missed events)` notice instead, since seqs never repeat across starts — the rule is in `admin-socket.md`, Resuming; a session that ends, or an account disabled or demoted, stops the stream at its next non-delta event, ≤ 25 s) |
| POST | `/api/notify` | `{"text"}` → a notice on every surface. **Bearer-only**: `Authorization: Bearer <web.api_token>`; `404` while no token is configured, `401` for a wrong one; 16 KiB bodies, 30 req/min |
| POST | `/api/ask` | `{"text","background","wait"}` → queues a turn (`api` / `api-bg` source); with `wait:true` the reply is held until the turn settles (300 s cap) and carries `{"ok","queued","reply","stop"}`; same bearer auth as `/api/notify` |
| POST | `/api/hook/<trigger>` | webhook ingress (ADR-0005): the trigger's **own** per-trigger secret is the only auth (`Authorization: Bearer <secret>`; `404` while it is unconfigured, `401` for a wrong one — the shared `web.api_token` plays no part here); body cap 16 KiB default / 64 KiB per-trigger (`413`), optional regex filter (no match → `200 {"ok":true,"filtered":true}`), dedupe by `X-Event-ID`/`event.id` — one of them is required (`400 {"error":"event id required"}`); a replay → `200 {"ok":true,"dup":true}`; acceptance arms the trigger → `200 {"ok":true,"queued":true}`. Triggers are created with `ka-agent watch add webhook` (`cron-and-refs.md`) |
| GET | `/login` · `/invite` | the account forms (password, or invite code + password) |
| POST | `/login` · `/invite` | sign in / redeem an invite and create the account; sets the session cookie |
| GET | `/manifest.webmanifest` · `/icon.svg` | the installable panel: the web app manifest and its icon, public and same-origin only (no external asset), a day's cache |
| POST | `/logout` | ends the session: its `web_sessions` row is deleted and the cookie expires with the answer → `303 /login` |
| GET | `/users` | accounts: create (invite), disable/enable, reset password, export, purge, groups, role, quota |
| POST | `/users/invite` · `/users/disable` · `/users/enable` · `/users/reset` · `/users/export` · `/users/purge` | the `ka-agent user …` operations (mutations require `X-Ka-Agent: 1`) |
| GET | `/groups` | groups with membership, `models_allow` and `models_default` |
| POST | `/groups/save` · `/groups/delete` | write one group and its membership |
| GET | `/kb` | knowledge bases with their access groups, documents and upload form |
| GET | `/agents` | shared agents the caller can see, with their level and (for editors/owners) the definition form |
| POST | `/agents/create` · `/agents/save` · `/agents/rm` | create an agent (optionally shared with a group as viewer), edit it (editor/owner), delete it (owner) |
| POST | `/kb/create` · `/kb/access` · `/kb/<name>/docs` · `/kb/rm` | create a KB, set its groups, upload a document (same path replaces), remove a document or the KB |
| GET | `/usage?user=<u>` | the same view scoped to one account (admins only) |
| POST | `/backup` | run the binary's own `backup` (default directory, pruned to 7) and show its output; restore stays in the CLI |
| GET | `/status` | the operator report (state, model, mode/effort, budget bars, queue/approvals, memory, worker, role/tools, worker stderr tail) plus the settings form |
| GET | `/profiles` | profiles on disk, configured `[[role]]` entries (each links to the editor), linked identities with role/link/unlink, the `[tools] disable` baseline; web accounts are created on `/users` |
| GET | `/roles/new` · `/roles/edit/<name>` | the role editor (name, mode, allow/disable, workspace, budget, commands) |
| POST | `/roles/save` · `/roles/delete` | write `[[role]]` through the validated config editor and hot-reload; delete refuses while identities/crons reference the role unless `force=1` |
| POST | `/tools/disable` | write the profile-wide `[tools] disable` baseline |
| POST | `/identities/link` · `/identities/unlink` | bind/unbind a channel identity and its role (audited) |
| POST | `/identities/role` | reassign one identity's role (validated against the config, audited) |
| POST | `/profiles/create` · `/profiles/use` | run the profile CLI and reload the page (refused under a pinned data root) |
| POST | `/profiles/remove` | the same with `--yes`; the form requires the profile name typed back |
| GET | `/models` | current model + key state, mode/effort pickers, the persona editor, and the provider catalog with one-click switching |
| POST | `/models/set` · `/models/mode` · `/models/effort` · `/persona` | apply the change and show the agent's own reply (errors keep the page with the reason) |
| GET | `/config` | the config file path, the safe (web-flagged) editor, every registered key with kind/apply/default/current, and the raw TOML |
| GET | `/queue` | messages waiting for the next turn, with remove/clear |
| POST | `/queue/remove` · `/queue/clear` | drop one queued message by id, or the whole queue |
| GET | `/grants` | scoped tool grants (`ka-agent grant list`) with add/remove |
| POST | `/grants/add` · `/grants/rm` | update the store's grant list → `303 /grants` |
| POST | `/keys/provider` · `/keys/secret` · `/keys/secret/rm` | write one provider key (engine `.env`) or secret file (0600), or remove a secret; values are never echoed |
| GET | `/keys` | provider key and secret **names** with presence, the current model's key state, the fix (`ka-agent key set …`), and the set forms (values are written 0600 and never rendered or audited) |
| GET | `/extensions` | MCP servers (add/remove below), plugins, hooks and the live tool inventory (plugin install stays in the CLI) |
| POST | `/mcp/add` · `/mcp/rm` | append/remove one `[[mcp]]` server (stdio command+args or http url, `KEY=VALUE` env/headers lines, `secret:name` refs) and hot-reload |
| GET | `/doctor` | the in-process health checks (config, model key, store, data-root permissions, web publication, channel tokens) plus the full `ka-agent doctor --json` (pin, contract hash, sandbox) |
| POST | `/doctor/fix` | run the binary's safe repairs (0700 roots, 0600 secret files) and show their output |
| GET | `/logs` | the tail (300 lines) of `<data>/logs/daemon.log`, the same file `ka-agent logs` reads |
| POST | `/upload` | one attachment (`X-Ka-Filename`, raw body, `X-Ka-Agent: 1`, max 8 MiB) under the caller user's `attachments/`; replies with the `@attachments/…` ref |
| GET | `/file/<name>` | serve one direct child of the caller user's `attachments/` or workspace; traversal and symlink escapes are refused |
| POST | `/settings` | the status page form, one control per `config_keys::KEYS` entry marked `web` (see below): format-preserving writes + live reload; only keys whose value actually changed are written and named in the flash (`nothing to save — no value changed` otherwise); a page saved over a config edited since it was rendered is refused whole; unknown keys are ignored; invalid values are refused |
| GET | `/usage` | the status-page usage view: spend per day **and model** (30 d), CSS bars, today vs the cap (`?user=<u>` adds the per-user split, `?format=csv` downloads) |
| GET | `/tasks` | reminders, crons (shell watchers among them, marked) and triggers, next fire first, with role/tools — a webhook with its lane's address and whether its secret is set, a job's task contract in one line; the create forms (same grammar as `/cron add`, `/remind`, `/watch` and `/watch schedule`, plus a webhook form), each one that runs a model turn with a `contract` line, and pause/resume/run-now/remove per row (`run now` is schedule-only) |
| POST | `/tasks/add` | `kind=cron\|reminder\|watcher\|schedule` + `args=` runs the router's own command and shows its reply; optional `contract=` is the task-contract flags on one line (`cron-and-refs.md`) — refused for a reminder or a watcher, which run no model turn |
| POST | `/tasks/calendar` | `args=` runs the router's `/calendar` (add/today) and shows its reply |
| POST | `/tasks/cron` | `id=` + `action=pause\|resume\|trigger\|remove` — the same `cron_ops` the CLI uses |
| POST | `/tasks/webhook` | `path=` + `prompt=` + optional `filter=`, `max_body=` (KiB, 16–64), `contract=` — the same creation as `/watch webhook`, from fields, so a prompt may carry quotes and dashes; shows its reply |
| POST | `/tasks/trigger` | `id=` + `action=pause\|resume\|trigger\|remove` — the same `trigger_ops` `/watch` and `ka-agent watch` use |
| POST | `/tasks/cancel` | `id=` (prefix ok) cancels a reminder or cron → `303 /tasks`; unknown/ambiguous ids render an explaining page |
| POST | `/tasks/snooze` | `id=` + `when=` (the `/remind` grammar: `30m`, `18:30`, `tomorrow 9am`, …) moves one reminder's next fire → `303 /tasks`; crons keep their cadence |
| GET | `/skills` | the skill library and a matrix of which engine home (admin + each role) has each skill, plus pending proposals |
| POST | `/skills/toggle` | `name=` + `role=` + `enable=1\|0` — provisioning into one role's engine home |
| GET | `/contacts` | linked identities + unknown contacts with their `ka-agent identity link` command |
| GET | `/history` | search form; `?q=` runs FTS over episodes (whitespace-separated terms AND together; a quoted span stays one phrase) |
| GET | `/history/show/<turn>` | one turn: inbound text + the outbound answer |
| GET | `/memory` | report (bytes/budget), remember-now and propose forms, the review inbox (candidates with role and diffs), accepted entries, commit history with undo, compiled text |
| POST | `/memory/remember` | accepts one fact now (facts.md + commit) and shows the result |
| POST | `/memory/undo` | reverts the last memory commit |
| POST | `/memory/edit` | stages a candidate (`text=`) → `303` back to `/memory` |
| POST | `/memory/candidate` | `id=` + `decision=y\|n` applies a review decision → `303` |
| POST | `/memory/forget` | `id=` removes one accepted entry → `303 /memory`; an unknown id renders an error page instead of a silent redirect |
| GET | `/approvals` | pending asks with allow/deny/allow-for-session forms |
| POST | `/approvals/decide` | `id=` + `decision=y\|n\|session` → `303 /approvals` (JSON when the `X-Ka-Agent` header is present — the inline chat card's fetch path). A missing or unknown `decision` is refused (`unknown decision …`) — nothing falls back to deny |
| POST | `/memory/candidate` | `id=` + `decision=y\|n` applies a review decision → `303`; a missing or unknown decision is refused the same way, nothing falls back to discard |
| GET | `/intents` | the last 20 MCP intents and their status |

Every page above renders inside a grouped sidebar (Chat, Operator, System);
Approvals, Memory and Queue carry live badges that `chat.js` bumps from the
SSE stream, so they stay current without a reload. The session cookie gains
`Secure` when `[web] public_url` is https; HTML responses are `no-store`
under the strict CSP.

## What stays in the CLI

OS-level and destructive operations are not web routes by design:
`service install|status|uninstall` (systemd/launchd), `restore`,
`plugin install|remove` (the panel lists them), `update` (the chat's
`/update` still works), `profile` under a pinned `KA_AGENT_DATA_DIR`, and
`models refresh`. Everything else has a page or a chat command — including
roles/identities/MCP editing, a one-click backup and the full doctor.

Anything else is `404` — including `GET` on a mutation path, so no page
can be triggered by a link.

## Settings and live rows (v0.11)

The settings form is generated from the config key registry (`plan 1.5`):
one control per `KEYS` entry marked `web: true` — currently the model
cluster (`model`, `fallback`, `effort`, `background_model`), behavior
(`sandbox`, `busy_messages`, `mode`, `approval_ttl_secs`,
`worker_idle_timeout_secs`), budgets (`budgets.daily_usd`,
`budgets.daily_tokens`), `timezone`, `calendar.digest_time`,
`search.provider`, `notify.quiet_hours`, `approvals.auto_review`, the
`grants` trio and `language`; the list follows the registry, so a key
newly marked `web` appears here without further changes. The label is the
TOML path, the control follows the key's kind (enum and bool become
selects, numbers and strings inputs, lists accept comma-separated words),
the value is the file's current value, and the apply column says `now` /
`next turn` / `restart`.

A POST is validated against the same registry before anything is written:

- `int` keys must parse and fall inside the declared `min..=max` (a
  browser-side `min`/`max` mirrors the bound, but the server enforces it),
  `float` keys must be finite and `>= min`, enum keys must be members, and
  bools must be exactly `true` or `false`.
- `model`, `background_model` and every `fallback` entry go through
  `ka_agent_port::catalog::validate_selector`, the check the CLI's
  `config set` uses, so an unknown selector is refused here too.
- Every field is validated first; if any is refused, the response names the
  key and says `refused, nothing was written` — no key of that submission is
  persisted.

Only after the whole form passes is each value applied with
`config_file::set` and the live-reload path, so a saved key takes effect
without a restart when its registered timing allows it.

The chat stream renders tool activity as muted rows inside the turn's
bubble — `▸ <tool> <detail>` while the call runs, replaced by
`✓ <tool> <ms>ms` (or `✗ <tool> <error>`) when it finishes — matching the
terminal client's wording. Rows are built with DOM nodes, never
`innerHTML`.

## Security checklist (SEED §10 exit criteria)

Reviewed 2026-10-16 (M7.1) by a read-only security pass over the HTTP
surface; every finding fixed and covered by tests:

- [x] **Loopback only.** The bind address is the literal `127.0.0.1`; there is
      no configuration that widens it. The e2e test reads the listening
      socket from `/proc/net/tcp` and asserts `0100007F` (127.0.0.1).
- [x] **Auth on every page.** Only `/auth` and `/healthz` are reachable
      without a session cookie; the e2e test asserts `401` on all six pages.
- [x] **Single-use login token.** Consumed on first use; replay is `401`.
- [x] **Cookie flags.** `HttpOnly`, `SameSite=Strict`, `Path=/`, `Max-Age`.
- [x] **CSRF.** Mutations are POST-only, the cookie is `SameSite=Strict`, and
      cookies are the only credential — no cross-site form can carry them.
- [x] **XSS.** Every user-derived string the server renders goes through
      `escape_html` (`&`, `<`, `>`, `"`, `'`); the chat page renders no turn
      at all — its script builds DOM nodes and writes text through
      `textContent`, never `innerHTML`. `crates/ka-agent-web/tests/
      chat_client.rs` runs the real script over a hostile transcript and a
      hostile stream and asserts no markup, no markup sink and only
      http(s) links and the session's own files; the e2e test seeds a turn
      containing `<script>` and asserts the page carries none of it.
- [x] **No external surface.** No CDN, no external asset, no outbound request
      is made by the UI; the responses are inline HTML + a small inline
      stylesheet.
- [x] **Parser hardening.** One `Content-Length` per request, validated as
      `u64` and capped before any arithmetic (an overflowing value is
      refused, never sliced); the head+body phase runs under one 30 s
      deadline, so a dribbling connection cannot hold a task; concurrent
      connections are capped at 64 (beyond that the connection is dropped
      without being read). Covered by `malformed_requests_do_not_kill_the_server`.
- [x] **Single-use token under concurrent redemption.** The token is
      consumed by a store-side compare-and-swap (`Store::consume_meta`):
      exactly one racing `GET /auth` wins.
- [x] **Constant-time token compare.** The stored token is compared in
      constant time; `/auth` timing leaks no prefix.
- [x] **No privilege beyond the daemon.** The UI reads the same store the
      daemon owns and calls the same runtime methods the console and Telegram
      surfaces call (`remember`, `decide`, `history_search`, `memory_report`).

## Telegram parity (SEED §10 exit criterion)

The approvals inbox matches the Telegram surface: same source
(`Approval::kind` → `KaAsk`), the question, up to 20 detail lines, the
`expires HH:MM` footer, and the same two decisions (Allow/Deny), applied
through the same `Runtime::decide`. Both surfaces are per-session, so an ask
raised by the live engine appears in both; neither can settle an ask the
engine no longer holds.

## Verification

- `crates/ka-agent-web/tests/chat_client.rs` — the chat script itself, run
  over a small document: the transcript, the chips, the live turn (tool
  rows, approvals, files, plan, errors), sends and commands as operations,
  and that nothing a model or a user said ever becomes markup or a
  non-http address.
- `apps/ka-agent/tests/web_e2e.rs` — the real binary over real sockets:
  unauthenticated `401` on every page, login → cookie flags → page matrix,
  single-use token replay, POST-only mutations, loopback-only bind, the
  memory editor round-trip, a chat through the operations (empty
  transcript → `say` → stream → `history`) with the page drawing none of
  it, `POST /op` per session (an admin's `command` is `404` for a member),
  refusal of an oversized declared `Content-Length` (no unbounded
  buffering), settings refusals for an out-of-range `approval_ttl_secs`
  and an unknown model selector (with the config file left untouched), an
  escaped persona name in the page title, the sidebar on every page
  (history/audit/intents included), AND-ing history search, the per-model
  usage split, the forget-unknown-id error page, reminder snooze, and the
  `final_chunk` settle on the SSE stream.
- App tokens, end to end (`web_e2e.rs`): mint → `whoami` and `op` → revoke
  (`401` at once); demote an admin (its `command` becomes `404` while the
  chat operations stay); disable the account (`401`); the token and cookie
  lanes never mix; a shell watcher refuses the `app:` source while the
  panel's `web:` session is allowed.
- The token stream (`web_e2e.rs`): its own turns and `app:<user>` source,
  resume by `Last-Event-ID`, a member's stream never carries the
  operator's turn, and revoking under an open stream closes it.
- The installable panel (`web_e2e.rs`): the manifest and icon are public,
  same-origin and name no external asset; every page links the manifest.
- The accounts surface on the protocol (`web_e2e.rs`,
  `an_admin_token_administers_accounts`): an admin token saves a group,
  invites into it, edits quota and membership, disables and enables,
  resets the password, exports and purges, and deletes the group; the
  panel shows the result; a member's session asks none of it.
- Knowledge and shared agents on the protocol (`web_e2e.rs`,
  `an_admin_token_manages_knowledge_and_agents`): a token creates a KB,
  replaces its access, puts and removes a document, creates an agent
  shared with a group, reads the agent list, saves the definition and
  deletes the agent; both panel pages show the same rows.
- The configuration on the protocol (`web_e2e.rs`,
  `an_admin_token_reads_and_writes_config`): a token reads the registry
  view (type with bounds, apply timing, current value, stamp), writes a
  budget, gets `unchanged` for the same value, writes nothing for a
  refused value, a stale stamp or an unknown key, and the panel's
  `/config` shows the value.
- The status and models on the protocol (`web_e2e.rs`,
  `an_admin_token_reads_status_and_switches_the_model`): a token reads
  `status_view` (report, role, tools, channels, stderr tail) and `model`
  (modes with descriptions, efforts, key state, providers, groups,
  persona), switches the mode and the effort and sees both in the next
  read, sets a catalog model and sees the provider marked current, writes
  a persona and puts it back, and a selector the catalog does not know is
  refused; the panel's `/status` and `/models` show the same values.
- The live surfaces on the protocol (`web_e2e.rs`,
  `an_admin_token_works_the_queue_tasks_and_approvals`): a token reads the
  queue (empty), clears it, removes an unknown id; creates a reminder
  through the chat's own parser, sees it in `tasks`, snoozes it, cancels
  it and sees it gone; reads `approvals` (empty) and gets a refusal for an
  unknown ask and an unknown decision; the panel's `/queue`, `/tasks` and
  `/approvals` render.
- Memory on the protocol (`web_e2e.rs`,
  `an_admin_token_reads_and_writes_memory`): a token remembers a fact and
  sees it accepted (and compiled), proposes one and sees it in the review
  inbox, gets a refusal for an unknown decision, rejects the proposal,
  forgets the accepted entry and sees it gone, then undoes the last commit
  and sees it back; the panel's `/memory` shows the same.
- Credentials and extensions on the protocol (`web_e2e.rs`,
  `an_admin_token_manages_credentials_and_extensions`): a token reads
  `keys` (names only), writes and removes a secret, writes a provider key,
  gets refusals for a bad name; adds and removes an MCP server and sees it
  in `extensions`; reads `logs` and `skills`; gets a refusal for an unknown
  skill role; writes the `tools.disable` baseline and clears it; the
  panel's `/keys`, `/extensions`, `/logs` and `/skills` render.
- Grants, roles and identities on the protocol (`web_e2e.rs`,
  `an_admin_token_manages_grants_roles_and_identities`): a token adds and
  removes a scope grant; reads the blank role draft; creates a role, sees
  it in `profiles`, reads it back, gets a refusal for a rename, links an
  identity, changes its role, unlinks it, gets refusals for an unknown
  role and a `web:` identity, and deletes the role; the panel's
  `/profiles` and `/grants` render.
- The panel never reaches past the operations (`crates/ka-agent-web/tests/
  http_units.rs`, `pages_make_no_direct_runtime_or_store_calls`): a source
  scan of `pages.rs` and `pages_accounts.rs` finds no `runtime.` / `store.`
  access outside comments and the test fixtures — page data and actions go
  through `ka_agent_channels::ops`, and the transports hand in an `OpCtx`.
- The admin chrome script (`crates/ka-agent-web/tests/admin_client.rs`, run
  on a browser-less document): an event refreshes the badges from the
  absolute `badges` counts (a zero drops the badge), `/approvals` reloads
  once per event burst and only when 1.5 s passed, the chat page opens no
  second stream and never reloads, a member's page opens no stream, and a
  `delta` touches nothing.

An approval decision only lands when the live engine still has the ask
pending (`Runtime::decide` → `UnknownApproval` otherwise); the e2e test
asserts that an undeliverable decision renders a page and leaves the row
untouched. The full approve/deny round-trip against a live engine is covered
by `chat_e2e.rs` (approval flow) — the web UI calls the same
`Runtime::decide`.

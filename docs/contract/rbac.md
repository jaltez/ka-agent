# RBAC contract — roles for linked identities

Status: implemented 2026-11 (ADR-0002); extended 2026-11 for the team
edition (ADR-0004): a **user** is a person, a **role** is the permission set
the user holds, and the partition key is the user. One daemon, one profile;
every linked identity resolves to a user, and the user's role partitions its
session, memory, workspace, grants, toolset, budget and command surface. The
terminal, web panel, CLI and local API act as the operator user (role
`admin`).

## Config

```toml
# Per-profile engine baseline (subtractive, also the admin's toolset).
[tools]
disable = ["tool:bash", "mcp:github"]

[[role]]
name = "guest"                 # [a-z0-9-]{1,32}, unique, never "admin"
mode = "readonly"              # ask|accept_edits|allow|readonly (aliases work)
allow = ["read", "grep", "kagent__notes_search"]  # per-turn allowlist
# disable = ["tool:bash"]      # OR subtractive specs — never both
# workspace = "~/projects/shared"   # default <data>/users/<name>/workspace
# budget_daily_usd = 2.0       # unset = the profile's [budgets] apply
# commands = ["status", "help", "skills", "skill", "history", "memory"]
# escalate = ["bash"]               # always the admin's call (D9)

[[role.grants.path]]           # role sessions see ONLY these grants
dir = "/srv/reports"
access = "allow"
```

Rules (all hard config errors):

- `name`: `[a-z0-9-]{1,32}`, unique; `admin` is reserved (`reserved role
  name "admin" — it is implicit`).
- `allow` XOR `disable`. `allow` entries are exact engine hand names
  (`kagent__<tool>` for the bridge); they narrow every turn and are the
  engine's session allowlist (see Enforcement). `disable` entries use the
  engine's `[features] disable` grammar and are validated with it before
  any worker spawns.
- `mode` is both the role's default and its **ceiling**.
- `workspace`: absolute or `~`-relative; it may not nest with the profile
  workspace, ka-agent's own tree (`roles/` included), or another role's
  workspace.
- `budget_daily_usd > 0` when set; `commands` entries non-empty.
- `[[role.grants.path]]`: absolute and unique; `install`, `full` and
  `advisory` are admin-only and refused on a role.

## Identity binding

```sh
ka-agent identity link telegram 12345 --role guest   # default: admin
ka-agent identity role telegram 12345 guest          # reassign (audited)
ka-agent identity list                               # prints user + role
ka-agent user invite --role guest --group dev        # account + binding
ka-agent user list | disable | enable | reset | export | purge
```

A role not defined in the active profile's config fails the command naming
the config file. An identity whose role is later removed fails closed
(read-only, engine-muted). Identity changes are audited with the new role
and `identity.role` / `identity.link` actions.

WhatsApp has no identity row: a linked device is the operator's own
account, and the self-chat (`whatsapp:<linked JID>`) resolves to the
operator. Nobody else reaches the daemon through it — every other chat is
dropped before its content is parsed (`docs/contract/whatsapp.md`).

`users.role` is what the runtime enforces once an identity is bound to a
user; `identity link --role` writes both the identity's role column and the
binding to the user that role maps to (creating it on a fresh install).
`ka-agent user invite` is the account path: it mints a code, the user
redeems it at `/invite` with a password, and the user is unbound to any
channel until an identity is linked.

## Users, groups and partitions

| Layer | Store | Partition |
| --- | --- | --- |
| user | `users`, `users_groups`, `groups` | `<data>/users/<username>/{checkpoints,memory,notes,attachments,engine-*,ka,workspace}` |
| session | `sessions.username` | one conversation per user, adopted at first message |
| identity | `identities.username` | any number of channel identities per user |
| audit | `audit.username` (beside the hash chain) | per-user views |
| web | `web_sessions`, `invites` | one login per user, role-derived reach |

An operator (role `admin`) keeps the profile's own directories; everyone
else lives under `<data>/users/<name>/`. An existing install's
`<data>/roles/<r>` trees are moved there once on first start.

Effective model policy = union of the user's groups' `models_allow` (absent
or empty ⇒ every catalog model), default = the first non-NULL
`models_default` across the user's groups in alphabetical order, else the
profile's model. A model outside the policy is a named refusal, never a
silent fallback. A user's `quota_daily_usd`, when set, overrides the
role/profile daily budget.

Effective knowledge = KBs whose `kb_access` intersects the user's groups,
plus KBs the user owns, plus (role `admin`) every KB. An unauthorized KB
answers `no knowledge base matches`, never "forbidden" (no existence leak).

## Workplace channels (Slack, Discord)

One app install serves the whole workspace, so the daemon is the single
process answering it:

```toml
[slack]
enabled = true
app_token_secret = "slack.app"      # xapp-…, connections:write
bot_token_secret = "slack.bot"      # xoxb-…
teams = ["T0123ABC"]                # allowed workspaces
auto_provision = false              # create a user for an unknown sender

[discord]
enabled = true
bot_token_secret = "discord.bot"
guilds = ["1234567890"]
auto_provision = false

[channels]
shared_channel_role = "channel"     # built-in: readonly, no grants
default_role = "member"             # role an auto-provisioned user gets
```

- A DM is the person's own private session (`slack:<team>:<user>`,
  `discord:<guild>:<user>` / `discord:dm:<user>`).
- A shared channel answers only on a mention, and the turn runs as a
  **per-channel account** (`slack-<team>-<channel>`,
  `discord-<guild>-<channel>`) holding `channels.shared_channel_role`: its
  own partition, no personal memory, notes or grants. The default
  `channel` role is read-only and grants nothing.
- Workspace/guild allowlists gate everything; an unknown workspace is
  ignored with one `<platform>.unauthorized_workspace` audit row.
- Approval cards render as native buttons; `Runtime::decide` authorizes
  server-side (the acting user or an admin), so a click by anyone else is
  refused.
- Share-time provenance: before posting to a shared channel, the answer's
  `turn_sources` groups are intersected with the channel account's groups;
  a miss blocks the post with an admin notice and a `provenance.blocked`
  audit row.

## Enforcement points

| Layer | Mechanism | Failure mode |
| --- | --- | --- |
| Spawn | `[features] disable` = `[tools]` + role `disable`, merged under the operator layer, cross-checked with the engine parser | worker refuses to spawn, spec named |
| Session posture | `[features] allow` = role `allow` — hand names as they are, every `kagent__*` tool as `mcp:kagent` — intersected with the operator layer's own `features.allow`; the engine hides every other hand and rejects a stray call by name. The per-turn list (next row) still narrows each turn | composition refused, the role and the entry named: an allow entry that is a disable spec, or names an MCP server the role cannot see; a toolset that shares nothing with the operator allowlist (an empty allowlist would mean "every tool") |
| Models (engine layer) | for a role, `[fallback]` — the profile's chain and the operator layer's own — and the fast role composed from `background_model` keep only models inside the user's `models_allow`; an empty chain emits no `[fallback]`. The operator's own sessions are not narrowed | the engine never switches to, or runs its chores on, a model the user may not use |
| Turn | `Submit.allowed_tools` = role `allow` (or cron `tools` ∩ role allow) | tool filtered from the model specs and rejected at admit |
| Scout | the child opens through the parent user's `prepare_open` (same HOME/`KA_DATA_DIR`/grants, its own partition) on a fresh strand in `readonly` mode and without the `kagent` bridge; `Submit.allowed_tools` = the role allowlist ∩ `read, glob, grep, web_search, web_fetch`, and an empty intersection is an empty allowlist (never `null` = every tool). It sees the question, not the parent transcript. A scout answer is labeled non-authoritative by contract | a child ask is denied fail-closed (audited); a full worker pool or scout queue answers busy, it never spawns past the cap |
| Delegate | the child opens through the parent user's `prepare_open` on a fresh strand in the session's effective mode (readonly stays readonly) and without the `kagent` bridge; `Submit.allowed_tools` = role allow ∩ `read, glob, grep, write, edit` (+ `bash` when the task asks and the role has it), always an explicit list; its asks are the session's cards (prefixed `delegate <id>: `), routed by D9 and answered through the child's port, checkpointed under the parent's session; the session stays busy until it ends (`docs/contract/delegate.md`) | a start past `max_concurrent` or a full pool answers busy; the TTL declines a card; the deadline kills the child and denies its cards |
| Mode | role `mode` ceiling; worker re-asserts it after strand replay | a looser `/mode` clamps to the ceiling |
| Commands | role `commands` + `help`/`status` floor (an empty list means every non-admin command; a role the config no longer defines has the floor alone); `update`, `keys`, `quit`, `persona`, `config`, `voice out` are admin-only whatever the list says; `model` follows the group allowlist. `/help`, `/help <command>`, the unknown-command suggestion and terminal completion show a sender only what that rule lets them run: a command outside it is answered as unknown, and an inline button is held to the rule of the command it acts for. The Telegram bot-command menu is per bot and is not filtered | one-line refusal |
| Files | `__guard`: every other user root, every role root and the profile tree are write-protected; user reads of the profile's memory/notes/strands/store are refused. `@path` references go through the same lists: a user's never leave their workspace and grants; the operator's are held by the lists alone | tool call denied · `[ref @x: outside your granted paths]` |
| Memory | disjoint user roots; accepted candidates land in the proposing user's root | n/a (routing) |
| Notes | `turn.username` store key → `<data>/users/<u>/notes` | absent key = admin (in-flight turn) |
| History | FTS/`/history` scoped to the user's sessions | other users' turns are invisible |
| Dream | the child opens through the parent user's `prepare_open` on a fresh strand in `readonly` mode and without the `kagent` bridge; `Submit.allowed_tools = []` (no tools). It sees the daemon-assembled excerpt and compiled memory, never the store; scheduled-source turns and `automation`-scope webhook fires are excluded through `turn_origins` and the source/scope checks. With `[memory.dream] auto` the maintenance tick starts the same child by itself behind the B15c gates, one per daemon at a time, audited `dream.auto` (memory.md, "Dream extraction") | a child ask is denied fail-closed (audited); a full pool answers busy; the pass stages candidates only, never accepts or removes; no free worker slot, a spent budget, a recent `rate_limit`, a cold session or a failure under 30 minutes old: no automatic pass starts |
| Approvals | self-scope cards go to the acting user's surfaces and their decision; shared-resource, over-quota, `escalate` hits and a plan-mode ask (the engine's `plan mode: …` plan approval — a plan is the operator's to build) go to the admin queue; a foreign decision is refused and audited (D9); durable rules (`/y <id> always`) answer only non-escalated self-scope asks of the rule's own subject, after D9 routing, within the creation mode and looser (grants.md §Durable allow-rules) | `approvals are decided by the admin role` |
| Unattended asks | a cron or briefing turn that carries no task contract, and the engine's grant-only ask under `mode = "allow"`, are declined the moment they arrive — after the session-allow set and the durable rules, before any card exists (`runtime/events.rs`, `InstantDenial`); a contracted cron keeps its cards | `ask auto-denied: a scheduled turn has nobody to answer (…)` · `sandbox kept in allow mode: …` |
| Non-permission asks | a permission ask is an ask with options exactly `allow`, `always`, `deny`; every other ask on the engine's `ask` event (its `continue`/`stop` session guards, a checkpoint confirmation, an MCP elicitation) is routed the same way (D9) but is never pre-answered: no session-allow, no durable rule, and `always` is refused. `allow` answers its first option, `deny` its decline (the last), and the scout, dream, preflight and automation children decline theirs the same way | `that ask offers its own options — …` |
| Task contracts | a job's `contract` (cron or trigger) only narrows: whoever may schedule a job may bound one. Its bounds are the engine's, evaluated before every allow rule and before the session mode, so they hold for a member's turn as for the operator's; a contract ask (`CONTRACT — …`) is routed like any card (D9) but never pre-answered — no session-allow, no durable rule — and `always` / allow-for-session refuse it | a trigger fire's contract ask is denied fail-closed (audited); `a task-contract ask is decided one call at a time — …` |
| Re-auth | every approved intent re-resolves the actor at execute time: disabled user, removed role or withdrawn grant ⇒ deny + `approval.stale` | the external write never happens |
| Models | the user's groups' `models_allow` union; a non-allowed model is refused by name | named refusal |
| KBs | KBs whose `kb_access` intersects the user's groups, plus owned, plus all for admin; `kagent__kb_search`, `@kb:` refs and the web KB route share the check | `no knowledge base matches` |
| Budget | the user's `quota_daily_usd` when set, else the role cap, else the profile; `meta["budget:user:<username>"]` | that user pauses; nobody else |
| Audit | every row carries the acting username beside the chain, and the role | n/a (stamped) |
| Cron, Trigger, Watch | creator username in the payload; tools re-clamped at every fire (a trigger's role is re-resolved from the user row first — ADR-0005); `/cron list`, `/reminders`, `/cron rm`, `/watch` and every `/watch <verb> <id>` are scoped to the caller's user; a gate and a shell watcher (`--if`, `/watch … -- <command>`) are the operator's alone, from a local surface — a member's web session is a local surface and still not the operator's | a user never sees or cancels another's jobs; a demoted user's trigger narrows at the next fire; no subject's surface can schedule a shell command |
| Users | `user disable` clears web sessions, silences identities, pauses crons; identity resolution refuses disabled users | no reply + one `<channel>.unauthorized` audit row |

## Web relay and browser sessions

- `ka-agent user invite [--role member] [--group dev]` prints a one-time
  code (24 h, five attempts, constant-time compare). `GET /invite` redeems
  it with a new password and creates the account (`argon2id`).
- `GET /login` takes username + password; 5 failed verifies per username
  per 15 minutes lock that username out (audited).
- Sessions live in the `web_sessions` table (survive restarts, swept on
  access) behind the same `HttpOnly; SameSite=Strict` cookie.
- A non-admin user's cookie reaches `/` (their chat, a shell the script
  fills), `/op` (`status`, `say` and `history` — never `command`),
  `/upload`, `/file/*` and `/events` only. `/events` is
  filtered server-side: a stream carries envelopes stamped with its own
  `web:<user>` source, never another user's turns or admin-only events.
- Admin (the user whose role is `admin`) sees the full panel; the role is
  re-derived per request from the user row, never trusted from the captured
  session.
- Every mutating form POST requires the `X-Ka-Agent: 1` header, so only the
  panel's own JS can post.
- **App tokens** are a per-user credential for programs (a desktop shell, a
  phone app, a script): only `/v1/*` accepts them, they speak as
  `app:<username>`, and the role is re-derived from the user row on every
  request — a `ka-agent user token revoke`, a disable or a demotion lands on
  the next call, and an open stream closes at its next non-delta event.
  `app:` is not a local source: a shell watcher (local-only, operator-only)
  refuses it even for an admin's token.
- The daemon never trusts a username asserted by the client.

## Delivery

Turn-scoped events carry their source (`telegram:<uid>`, `matrix:@user:domain`,
`console`, …). Telegram keeps one chat per sender and Matrix one room per
sender; escalations (admin approval cards, memory proposals) go to the
admin's chat/room, self-scope cards to the asking user's own surface. A
message for another user never steers into or submits over that user's live
turn: it is queued on their own session.

## What users do not get

- Their own provider keys, bot token or model catalog.
- Approval authority over shared resources, config/keys/persona/model
  commands.
- OS-level isolation from each other: every user runs as the same UID.
  Partitions are filesystem + `__guard` + per-user engine HOME, and the
  bubblewrap-per-engine profile measured in ADR-0003 did not clear its cost
  gate, so it ships disabled (`runtime.sandbox_engine = false`);
  `runtime.sandbox_members = true` wraps the workers of non-admin users
  alone — the team case, at the measured cost for them (ADR-0003).
  Revisit when a deployment has untrusted members.

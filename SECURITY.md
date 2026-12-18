# Security Policy

ka-agent is a resident assistant daemon: it starts, watches and stops coding
engines a model drives, and it is the layer that decides what those engines
may do. This file names how to report a vulnerability and what the project
treats as a security boundary, so reporters and operators reason in the same
terms. The behavior itself is specified in `docs/contract/`.

## Reporting a vulnerability

Report privately through GitHub Security Advisories:
<https://github.com/jaltez/ka-agent/security/advisories/new>. Do not open a
public issue or pull request that discloses an unfixed vulnerability, an
exploit path, a secret or a proof of concept.

A useful report has the affected component, the version (`ka-agent --version`)
or commit, a reproduction against `main` or the latest release, and which
trust boundary below it crosses. Reports that only show the limits of a
layer this policy does not treat as a boundary are answered as regular
issues — still welcome, just not through the private channel.

The latest release line is supported; a fix ships in the next patch
release and is credited in the release notes unless the reporter asks
otherwise.

## Trust model

### 1. The organization is the trust boundary

One daemon serves one organization. Every user runs as the same OS user:
partitions are filesystem trees, the `__guard` hook and a per-user engine
home, and `runtime.sandbox_engine` (one bubblewrap per worker) is off by
default. ka-agent is not a barrier between adversarial users on one host —
put those on separate hosts or OS users (`docs/contract/rbac.md`, "What
users do not get").

### 2. The engine never holds the policy

Reasoning and tool execution run in a worker process the daemon spawns,
watches and kills; scheduling, approvals, budgets, the queue and the store
stay in the daemon. The worker can forward only an allowlisted set of engine
commands, so no channel input can ever reach the engine's raw shell, its
configuration writers or its session-scoped automation, and the engine's
own hands that would schedule, spawn or delegate inside the worker are
disabled (`docs/contract/ka-port.md`, §2). The daemon's children — a
scout, a delegate, a dream pass, a trigger's preflight — open through the
runtime with an explicit tool list intersected with the role's, never
through the bridge, and a delegate's asks are the session's own approval
cards (`docs/contract/rbac.md`, `docs/contract/delegate.md`).

### 3. The model is not a trusted principal

Assume injected content can steer the model. What holds is policy, not the
model's cooperation: every effect outside the workspace asks unless a grant
says otherwise; an ask nobody answers denies when its TTL lapses; grants are
explicit, revocable and audited; the actor behind an approved intent is
re-authorized when it executes (`docs/contract/grants.md`).

The engine's OS sandbox (`sandbox = "auto"` or `"fs"`) is the only thing
that confines a hostile shell command; `runtime.sandbox_engine` and
`runtime.sandbox_members` add a mount-and-PID namespace around the whole
worker (off by default). The permission gate, `__guard`, the command
rules and the engine's catastrophic hardstops are accident prevention on
top of them. With `sandbox = "off"` or `grants.full = true`, nothing
confines bash beyond the OS user's own reach.

### 4. Memory and skills change only through a person

The agent proposes; the operator accepts. Stable memory is Markdown under
git, a candidate lands as a reviewed diff, removal is the operator's alone,
and turns a schedule or a webhook started neither read nor write personal
memory (`docs/contract/memory.md`). A skill is installed by `/skills
accept`, never by the model, and a skill body that runs a shell line at
load is refused at every entry point.

### 5. Every inbound surface is gated

Channel senders pair or link to an identity before anything they send
becomes a turn; unknown senders stay silent. WhatsApp is a linked device
of the operator's own account: the assistant answers only in the
self-chat, and never reads or answers another chat. Webhooks carry a
per-trigger secret and a deduplicated event id, run in their own session
against machine memory only, and their asks are denied. The web panel
binds loopback, sets an `HttpOnly; SameSite=Strict` session cookie and
takes mutations as POST only; a non-admin account never reaches the admin
pages.

### 6. Credentials and artifacts

Provider keys live in the per-user engine `.env` (0600), channel tokens in
the secret store (0600), never in the config file. Release tarballs carry a
SHA-256 file and a Sigstore build-provenance attestation. Plugins are
signed archives run under a sandbox (bubblewrap on Linux); there is no
skill or plugin marketplace. Another agent's memory arrives through
`ka-agent import` as candidates, never as accepted entries.

## In scope

- A channel identity, a trigger, a webhook or a plugin reading or writing
  another user's partition, or an approval answered by someone `may_decide`
  refuses.
- Any path from channel input, a trigger payload or a tool result to a
  command outside the allowlisted set, or to an engine hand the overlay
  disables.
- An approval that does not deny at its TTL, a rule or a session-allow that
  answers an escalated, contract or non-permission ask, or a command rule
  that matches more than its own test cases.
- A scheduled or webhook turn that reads or writes personal memory.
- Path traversal in a plugin archive, a skill package or an attachment;
  a secret reaching the config file, a log line or a channel.
- `http_get` reaching a private or loopback host without the
  `http:get:private` grant.

## Out of scope

- Prompt injection that crosses none of the boundaries above.
- A trusted operator's own break-glass choices: `grants.full`,
  `sandbox = "off"`, `mode = "allow"` (no cards), a public `web.bind`
  against the documented deployment.
- A malicious plugin or skill after the operator installed or accepted it.
- Several adversarial users sharing one daemon (boundary 1).
- Crashes, hangs or resource exhaustion without a boundary crossing.

# Grants contract — M5

Status: implemented, 2026-10-15. Grants are scope strings stored in the
store's `meta` table as a JSON array. They gate scoped tools in the MCP
bridge (SEED.md §8.2).

## CLI

```sh
ka-agent grant add http:get:example.com
ka-agent grant add github:issues:read
ka-agent grant add http:get:*
ka-agent grant list
ka-agent grant rm http:get:example.com
```

## Enforcement

- The MCP bridge (`ka-agent __mcp`) loads grants from the store **on every
  tools/call** (never cached; the daemon may change them between calls).
- Unscoped tools (always available): `memory_propose`, `notes_search`,
  `notes_append`, `notes_read`.
- Scoped tools (require a matching grant): `http_get` (`http:get:<host>`),
  `github_issues_list` (`github:issues:read`), `github_pulls_get`
  (`github:pulls:read`).
- Wildcards: `http:get:*` matches any host in that tier.
- Denial: the tool returns `isError` naming the required scope so the model
  can tell the operator what to grant.
- SSRF guard for `http_get`: private/loopback hosts require the additional
  `http:get:private` grant.

## Store

Grants persist in `meta(key = "grants")` as `{"scopes":["..."]}`. The MCP
server opens the store directly (same SQLite WAL instance as the daemon).

## Operator grants (`[grants]`) — paths, installs, full access

Status: implemented 2026-10-29. `[grants]` widens (or narrows) what the
engine may do without an approval card. Scope-string grants above stay
as they were; this section is the TOML surface.

```toml
[grants]
install = false     # app installs without asking (default false)
full = false        # everything without asking (default false)
advisory = true     # keep the one-line full-access warning (default true)

[[grants.path]]
dir = "/srv/data"   # absolute; duplicates are a config error
access = "allow"    # allow | ask | deny ("always" still reads as allow)
```

### Path grants

- `allow`: the dir is writable without asking. Two pieces: it joins
  the engine sandbox's `allow_write` (so bash redirects inside it
  compute no sandbox-grant ask), and the `__guard` hook pre-approves
  `write`/`edit` calls whose resolved target lands inside the dir
  (`{"decision":"allow"}`) — per path, so any number of granted dirs
  behaves identically. The operator's own engine-layer `[[rules]]`
  pass through untouched.
- `ask`: the engine's normal ask flow decides (identical to no entry).
- `deny`: blocked in every mode, for bash and the file tools
  (`write`/`edit` always; `read`/`grep` too). In bash the guard reads
  the paths the command names, the way bash spells them. An absolute,
  `~`- or dot-spelled path is read wherever it appears in the raw text
  — in a comment, a heredoc body, a pattern-valued option — as it always
  was. Everything else is read where the shell uses it: a redirect
  target (glued or behind a descriptor number), the value of a directory
  flag (`git -C`, `cp -t`, `tar -C`, `cmake --build`, glued or apart) and
  of `--kebab=value` / `NAME=value`, a `cd` target, a bare directory
  operand of the programs that take one (`ls`, `cp`, `rm`, `tar`,
  `grep -r`, `git add`…), a file a program opens by its own flag (`ssh
  -i`, `docker -v`, `tar -f`, `unzip -d`…), and a glob or brace as what
  it may expand to. Each is spelled against the directory in effect
  where it appears: a `cd` is followed wherever it stands (behind
  reserved words, assignments, redirects and `time`, in a function body)
  and kept inside a subshell, a pipeline segment and a background job,
  and a `cd` into the entry is refused by itself, run or not. What the
  shell spells through something else is spelled out first: quotes and
  `$'…'` escapes, `$PWD`, `$HOME`, `$(pwd)`, a variable the command
  assigned (arrays, slices, defaults, replacements, name references), a
  symlink the command made (`ln -s`), and a script handed to a shell —
  `sh -c`, `eval`, `trap`, `$(…)`, backticks, a pipe into a shell, a
  here-string or a process substitution before one, a file the command
  wrote and then ran, the lines a `read` is fed and runs — through a
  pipe, a here-string, a heredoc or a process substitution, behind a
  filter — and what they leave in their names after the loop (a `while
  read` that may `break` is read as stopping at its first line). A
  function is read where it is called, with its arguments; a body nobody
  calls reports nothing. A command another machine or a container runs
  names no file here, save what it mounts. A comment, a heredoc body, a
  here-string and arithmetic are data unless a shell runs them; a
  pattern-valued option (`ls -I`, `diff -x`, `--exclude`) and a quoted
  glob are the program's pattern, not a file. The error
  names the entry: `denied by grant for <dir> — remove or change the
  `[[grants.path]] entry to allow it`. A `~name/…` spelling (not `~/`)
  is refused: bash expands it through the passwd database and the scan
  cannot know whose home it names, so the command is answered `a ~user
  path cannot be checked — write the full path`. A `cwd` argument of the
  hand is read as a `cd` ahead of the command. What the scan reads where
  a reference is a slice whose bounds are not literals is the whole
  value; a command substitution inside a `${…}` is not modelled. The
  scan is lexical — save a
  package manager's install, read by convention below: a path a
  program derives without naming it (`cd $X` from a command's output,
  `python3 -c "open(…)"`, a file's content, text a program decodes before
  a shell runs it — `base64 -d | bash`), a command that walks the whole
  workspace without naming it (`tar -cf x .`, `grep -r x .`), and a
  mount namespace are the sandbox's business, not the hook's.
- One directory no word names is read by convention: a package manager's
  install. When the command word is `npm`, `pnpm`, `yarn` or `bun` —
  behind `sudo`/`env`…, after a `cd` — and its subcommand puts, moves or
  removes packages (`install`, `ci`, `add`, `update`, `uninstall`,
  `remove`, `link`, `unlink`, `dedupe`, `prune`, `rebuild`,
  `install-test`, `npm audit fix`, with npm's and pnpm's aliases `i`,
  `ic`, `it`, `in`, `isntall`, `up`, `upgrade`, `un`, `rm`, `r`, `ln`,
  `ddp`, `rb`…, pnpm's `fetch` and `clean`, yarn's `upgrade-interactive`
  and `autoclean`, bun's `a`), the scan names the `node_modules` beside
  the nearest `package.json` or `node_modules` up from the directory in
  effect (npm's `prefix`; the directory itself when there is none), as a
  plain path — no pattern, no `cd`. The install the command moves is
  named where it lands: `--prefix DIR`, `--prefix=DIR` and npm's
  `-C DIR`/`-CDIR` name `DIR/node_modules` exactly; `--cwd`, `--dir` and
  the others' `-C` name the `node_modules` the nearest `package.json` up
  from DIR decides; yarn's `--modules-folder DIR` and pnpm's
  `--modules-dir DIR` name DIR itself. Written apart, the value of
  `--prefix`, `--cwd`, `--dir`, `-C` is a path of its own, as any
  directory flag's value is. These options are read wherever they stand,
  before or after the subcommand; `--` ends them. What follows a
  subcommand that writes nothing there (`npm cache add x`,
  `npm run install`) is its own, read like any word; any other word
  before the subcommand is an option's value (`npm --cache secret install`
  installs, and `secret` is still read as a directory flag's value).
  `-g`/`--global` — in a short cluster too, `-Dg` — and `yarn global add`
  write nothing there, nor do `--dry-run`, `--package-lock-only` and
  `--lockfile-only` (`npm install --package-lock-only` rewrites
  `node_modules/.package-lock.json`: accepted); npm's global install lands
  in the prefix the command gave (`npm i -g --prefix=DIR`, or
  `npm_config_prefix=DIR` / `NPM_CONFIG_PREFIX=DIR` assigned or exported
  in the same command — a local install ignores it), which is then named
  itself. Out of reach: the other `node_modules` a workspace install
  writes (`npm install -w a -w b`, `pnpm install -r`), a package manager
  another program runs (`xargs npm install`, `find -exec npm install`),
  an environment a command before it set, and `npm audit` without `fix`.
- Built-in sensitive locations, denied in every mode — `allow` and
  `full` and the operator's own posture alike, for bash and the file
  tools (`read`, `grep`, `code_map`, `write`, `edit`): under the
  daemon's home (the operator's `~`) and the worker's own HOME —
  `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.kube`, `~/.config/gh`,
  `~/.config/gcloud`, `~/.docker/config.json`, `~/.netrc`,
  `~/.git-credentials`, `~/.npmrc`, `~/.pgpass` — and `/etc/shadow`,
  `/etc/sudoers`. A workspace `.env` is not on the list. A
  `[[grants.path]]` (or `[[role.grants.path]]`) `access = "allow"` entry
  covering a path lifts the rule; a `deny` entry adds to it. Refusal:
  `denied: <path> is in a sensitive location (<entry>) — a
  [[grants.path]] allow entry covering it permits it`.

### Install gate

`grants.install = false` (default): install-class commands are denied
with `app installs are denied — set grants.install = true to allow
them`. Install-class means the first program of any shell segment
(after `sudo`/`doas`) is `apt`/`apt-get`/`dnf`/`yum`/`pip`/`pip3`/
`pipx`/`cargo`/`go` with an `install` subcommand, `dpkg -i/--install`,
`pacman -S…`, `npm install|i|add -g/--global` (local installs never
match), or `nix-env -i/-iA/--install`. Plain `apt list` or `pip show`
never match.

`grants.install = true`: the `__guard` pre-approves the call
(`{"decision":"allow"}` on stdout). The engine's catastrophic
hardstops (fork bomb, `rm -rf /`, raw devices, `curl | sh`) still ask —
they outrank every hook, engine-side.

### Full access

`grants.full = true`: the OS sandbox is off, installs are granted and
deny dirs are ignored; bash and file writes are pre-approved. ka-agent's
own files stay protected in every mode: the enumerated file list always,
and the whole data root (minus the workspace and `attachments/`) plus
the binary whenever no operator gate remains (`mode = "allow"` or
`full`) — for bash and the file tools alike, whatever an `allow` entry
inside the data root says.

With `grants.advisory = true` (default), `/status` shows
`⚠ full access (grants.full): nothing asks` and `doctor` a warn line
(plus the `--json` check entry); `advisory = false` silences both
without changing access. `doctor` also lists
`grants: N paths (…), install on/off`.

### `mode = "allow"` keeps the sandbox

The pinned engine (ka `crates/ka-engine/src/voice.rs`, the `Gate::Allow`
arm of the bash gate) poses a "sandbox grant for `…`" ask even when the
permission gate already returned `Gate::Allow` — an exec call that
computes sandbox grants (paths beyond the policy) asks regardless. So
`allow` used to compose no sandbox at all: bash ran with the operator's
full reach, and a write outside the workspace happened with no grant.

Now `allow` composes the sandbox exactly as `ask` does, and the runtime
declines that grant-only ask the moment it arrives
(`runtime/events.rs`, `InstantDenial::SandboxLocked`): no card, one
Notice naming the `[[grants.path]]` entry that would allow the path, and
the command runs confined — a write outside the workspace and its grants
fails instead of happening unapproved. "Allow" means *stop asking me*,
never *leave the sandbox*: the cards go, the grants stay the rule.
`sandbox = "off"` and `grants.full` are the two switches that turn the
sandbox off. In `ask` mode the operator's card covers both the command
and its grants.

The ask is the engine's, and it exists only for what the engine can read
off a command: redirect targets, environment assignments, network for
network tools. A write it cannot read off (a `touch <path>` argument) is
refused by the sandbox itself, exactly as in `ask` mode, with no ask and
no Notice.

### Enforcement points

- Engine layer (`ka-agent-port/src/engine_layer.rs`): the sandbox in
  every mode but `grants.full` (and `sandbox = "off"`), `allow_write`
  widening. No `[[rules]]` are composed for
  grant dirs — the hook owns that.
- `ka-agent __guard` (`apps/ka-agent/src/guard.rs`): the
  `pre_tool_use` hook for `bash|write|edit|read|grep`. Grant decisions
  arrive as `KA_AGENT_GUARD_GRANTS` JSON
  (`{"install":bool,"full":bool,"hard":bool,"deny":[…],"allow":[…]}`,
  set by the daemon; absent = all-false, behavior unchanged).
- `hard` marks that no operator gate remains for bash (allow mode or
  full): then the whole data root is protected for bash, not just the
  enumerated own files — in ask mode the approval card is the
  operator's veto instead.

### Ordering: hook pre-approve vs operator engine rules

The pinned engine runs `pre_tool_use` hooks before the permission gate
(`crates/ka-engine/src/voice.rs:3607-3660`, rev f41ecf9), and a hook
pre-approve may only *downgrade an ask*: with `hook_allowed` set it
computes the normal gate first and IGNORES the pre-approve when that
gate is a `Gate::Deny` (`voice.rs:3663-3680`, "hook pre-approve ignored").
Rules are evaluated inside `gate` (`voice.rs:4241`), so the effective
order is:

1. the guard's own blocks (protected files, deny grants) — exit 2,
   before anything engine-side;
2. an operator engine-layer **deny** rule — stands, the pre-approve is
   ignored (no bypass);
3. the hook pre-approve (allow grant / install / full);
4. an operator **ask** rule or the mode gate — downgraded to allow by
   the pre-approve.

So a `deny` grant and an operator deny rule both outrank every grant;
only ask-class decisions are skipped. The guard checks deny/protected
before printing any allow, which keeps that order true on its side too.

## Role grants (`[[role.grants.path]]`)

A role's sessions never see the operator's `[grants]`: `install`, `full`
and `advisory` are admin-only (a non-default value on a role is a config
error), and only the role's own `[[role.grants.path]]` list applies. The
same rules hold (absolute, unique, `allow | ask | deny`), and the
`__guard` hook enforces the role's list for that role's worker only.
Role roots are also write-protected from every other role (and from the
admin), so a granted dir never widens into another subject's tree.

## Durable allow-rules (v4 B7)

`/y <id> always` settles an engine ask Allow and persists a **rule** — the
absence of a future card for matching asks, never a grant (the engine's
permission gate, path grants and role ceilings all still apply upstream).

- **Permission asks only**: a rule — like allow-for-session and `always` —
  exists solely for an ask whose options are exactly `allow`, `always`,
  `deny` (`ka_agent_core::approval::is_permission_ask`). Every other ask on
  the engine's `ask` event (its `continue`/`stop` session guards, a
  checkpoint confirmation, an MCP elicitation) carries its own options and
  is answered once, by them: `allow` takes the first, `deny` the decline
  (always the last). `/y <id> always` and `/y <id> session` on such an ask
  are refused with `that ask offers its own options — …`, before anything
  is stored or remembered.
- **Shapes** (`grant_rules.kind`): `command` (a provably-plain bash prefix —
  `cargo test` also answers `cargo test --color never`, never
  `cargo test && …`), `call_key` (a byte-identical bash command — the
  compound landing shape, because the engine decorates permission questions
  with volatile context that makes question text unstable between identical
  asks), `tool` (one tool hand name; never `bash`), `ask_key` (the exact
  question+detail pair — the no-call-context fallback). The ladder in
  `RuleShape::for_ask` always picks the narrowest derivable shape.
- **Fail-closed creation**: a shape must pass `validate()` and its own
  generated cases (`passes_cases()`) before anything is stored; a failing
  rule is refused with nothing written.
- **Evaluation ordering**: rules are consulted in the `PortEvent::Ask` arm
  **after** D9 routing and the `awaiting` transition, and only when
  `awaiting && !escalated` — a rule answers exactly the asks the acting
  user themselves decides. Escalated, over-quota and orphan asks never see
  a rule; orphan asks keep their deny.
- **Mode scoping** (B8): a rule fires iff `mode_rank(current) <=
  mode_rank(rule.mode)` — the creation mode and more permissive ones only.
  Role ceilings compose through the session's effective mode. This closes
  gap G12: durable "always" lives here, and the engine's own `always`
  answer (which writes `.ka/ka.toml`) is never sent — every settle answers
  `Allow` (choice 0).
- **Single settle site**: every allow-class settle — operator `/y`, the
  session-allow set, a rule — routes through `Runtime::answer_allow`
  (answer → settle row → labeled audit → session back to Running), so one
  place observes them all.
- **Partitioning**: rules are subject-partitioned (the asking user's
  partition, even when the admin approves a member's card); `/rules` shows
  the caller's own (the admin: all), `/rules rm` removes own-only (admin:
  any). Terminal and web only — a phone `/y <id> always` is refused with
  the same wording as `session`.
- **Store**: loaded fresh at every ask (never cached, the MCP-bridge rule).
  Audit: `rule.add`, `rule.rm`, and each rule settle as
  `approval.decide` with label `Allow (rule <id>)`. CLI:
  `ka-agent grant rule check <cmd>` (dry-run, grants nothing) · `list` ·
  `rm <id>`.

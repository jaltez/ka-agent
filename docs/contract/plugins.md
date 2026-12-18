# Plugin contract — M8 (SEED.md §6, Phase 5)

Third-party plugins without trusting third-party code: a plugin is an
MCP-stdio subprocess the **bridge** spawns inside a sandbox — bubblewrap on
Linux, Seatbelt on macOS; Windows has no sandbox and refuses plugins.
Installing a plugin grants nothing — every scope is a separate operator
grant (`ka-agent grant add <scope>`), and enabling is CLI-only policy.

Decisions recorded for SEED.md §12-Q3: the model is **MCP-stdio + the OS
sandbox** (bubblewrap on Linux, Seatbelt on macOS — not WASM, not
manifest-only); **v1 plugins have no network egress** on either backend, so
`requires.network` must be empty and network-capable connectors stay
first-party (`http_get`, `github.*`).

## Manifest v1

`manifest.toml` at the archive root. Strict TOML — unknown keys are errors
(mirroring `ka-agent.toml`). Top-level tables may appear in any order, but
**scalar keys (`[plugin]`'s fields) must live inside their table section**.

```toml
[plugin]
id = "probe"                       # [a-z0-9-]+, no doubled/dangling '-'
version = "0.1.0"                  # MAJOR.MINOR.PATCH, numeric only
api = 1                            # this host supports 1
kind = "tool"                      # tool | connector | skill-pack
description = "what it does"
entry = { type = "mcp-stdio", command = "/plugin/bin/probe", args = [] }

[requires]
secrets = ["probe.token"]          # names resolved from the secret store
network = []                       # must be empty in v1 (no egress)

[[tools]]
name = "probe.sandbox"             # must start with "<id>."
effect = "read"                    # read | local_write | external_write
scopes = []                        # granted separately by the operator
```

Validation (rejects with a visible reason, never half-loads):

- `plugin.id` charset; `api` must equal 1; semver numeric only.
- `entry.type` is `mcp-stdio`; `entry.command` non-empty.
- **`requires.network` must be `[]`** — the sandbox denies the network on
  every backend, so a declared host would be a lie. Use a first-party
  connector for network.
- Tool names are `<id>.<tail>` ([a-z0-9_.]), unique.
- Effects are `read | local_write | external_write`. `exec` and
  `irreversible` require an ask round-trip the bridge does not own — they
  are not loadable in v1.

## Sandbox profile (per tool call)

One call = one confined subprocess (spawn, MCP handshake, call, kill — no
reuse, nothing survives). The MCP framing, the wall clock, the output cap
and the environment rule are the same code on every backend; only the
confinement differs.

**Fail-closed on every backend.** A missing sandbox tool, a spawn error or
a refused profile is an error naming the fix — a plugin never runs
unsandboxed. A host without a backend (Windows) refuses plugins outright.

### Linux — bubblewrap

```
bwrap --unshare-net --die-with-parent
      --ro-bind-try /usr /usr
      --symlink usr/bin /bin   --symlink usr/lib /lib
      --symlink usr/lib64 /lib64 --symlink usr/sbin /sbin
      --proc /proc --dev /dev --tmpfs /tmp
      --ro-bind <plugins>/<id> /plugin
      --clearenv --setenv PATH /usr/bin:/bin --setenv HOME /tmp/home
      --setenv <SECRET_ENV> <value>      # one per declared secret
      /plugin/bin/probe -- <args>
```

- **No network** (`--unshare-net`): any `connect()` fails.
- **Read-only system**: only `/usr` (+ the merged-usr symlinks), the plugin
  root at `/plugin` (read-only), private `/tmp` tmpfs and `/tmp/home`.
  `/etc`, the operator's home and the daemon's data are absent.
- **Environment**: `PATH`, `HOME` and the declared secrets. Nothing else.

### macOS — Seatbelt

```
/usr/bin/sandbox-exec -p '<profile>' -- <command> <args>
```

The profile (SBPL, built per call) **denies by default** and is
last-match-wins; every deny precedes the two trees it gives back — the
plugin's own directory and the per-call temp dir.

- **Read-only system**: `/usr`, `/bin`, `/sbin`, `/System`,
  `/Library/Frameworks`, `/private/etc`, and where `/usr/share/zoneinfo`
  points (`/private/var/db/timezone`, `/private/var/db/dyld`). `/lib*` has
  no macOS counterpart (`/usr/lib` is under `/usr`).
- **Interpreters**: `/opt/homebrew` and `/usr/local` (Homebrew on Apple
  silicon and Intel, the official node package, Python.org builds) are
  readable — except their `etc/` and `var/`, the formulas' configuration
  and state.
- **Devices**: `/dev/null`, `/dev/zero`, `/dev/full`, `/dev/random`,
  `/dev/urandom` readable; only `/dev/null` writable. No tty: stdio is the
  MCP pipe.
- **No home directory**: `/Users` is denied for read and write, any
  account's; so is the daemon's data root (`<data>`: the secret store,
  `state.db`, every other plugin).
- **The plugin's own directory**: read-only (the `/plugin` mount on Linux).
- **One writable tree**: a private temp dir the host creates per call under
  its `TMPDIR` (0700, random name) and wipes when the call ends. It is the
  process's `HOME` and `TMPDIR`; a daemon killed mid-call can leave one
  behind.
- **Path components above** the granted trees are stat-able (metadata
  only), so an interpreter can resolve its real path; nothing below them
  can be listed or read.
- **The `sh` launcher**: since macOS 15 `/bin/sh` is not a shell but a
  selector — it lists `/`, stats `/private/var/select/sh` and execs the
  shell that symlink names (`/bin/bash` by default). So the profile allows
  the listing of `/` (names only; nothing under it opens) and the stat of
  the selector. Denied the listing, the launcher aborts (`SIGABRT`, no
  message); denied the selector, it runs anyway after a warning on stderr.
- **Execution** (`process-exec`): the plugin's own files, `/usr/bin/env`,
  `/bin/sh`, and the shells the selector can name — `/bin/bash`,
  `/bin/zsh`, `/bin/dash` — then `/opt/homebrew`, `/usr/local`,
  `/Library/Frameworks`: the whole list. `process-fork` is allowed (a shell
  runs its commands), so a grandchild that detaches from stdio can outlive
  the call, as on Linux. Not covered: Xcode's `/usr/bin/python3` shim (it
  execs out of `/Library/Developer`), Rosetta binaries.
- **`sysctl-read`** for the kernel facts runtimes read at start — except
  `kern.proc*`, other processes' arguments and environments, the daemon's
  among them.
- **No network**: `(deny network*)`.
- **Environment** (`--clearenv` parity): `PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin`,
  `HOME`, `TMPDIR`, `PLUGIN_ROOT` (the plugin's real directory) and the
  declared secrets. Nothing else.
- **cwd**: the plugin's own directory.

**`/plugin/…` paths.** Seatbelt cannot mount, so the declared command and
every argument that *is* a `/plugin` path (the whole argument) is rewritten
to the plugin's real directory before `sandbox-exec` runs. A macOS plugin
addresses its files relatively (it starts in its own directory) or through
`PLUGIN_ROOT`; a `/plugin/...` literal inside the plugin's own code resolves
on Linux only. Declare an absolute command (`/plugin/bin/probe`,
`/usr/bin/env`, `/bin/sh`): the PATH lookup of a bare name is left to
`sandbox-exec` and is not part of this contract.

A path the profile cannot express (quotes, backslashes or non-ASCII in the
data root or `TMPDIR`) refuses the call with a named error instead of being
escaped — keep both to plain paths.

### Limits, secrets, diagnostics (every backend)

- **Secrets**: only the names in `requires.secrets`, resolved from the
  secret store and injected as `KA_AGENT_SECRET_*`-convention env names
  (`probe.token` → `PROBE_TOKEN`). Undeclared secrets, the bot token and
  provider keys are never in the environment.
- **Limits**: 30 s wall clock per call (watchdog `kill -9`), 64 KiB output
  cap (truncated), and the bridge caps concurrent plugin connections at 64.
- `KAGENT_PLUGIN_DEBUG=1` streams the plugin's stderr (authoring).

### Host prerequisites

- **Linux**: bubblewrap needs **unprivileged user namespaces**. Ubuntu 23.10+
  restricts them by default, so an unprivileged operator must either

  ```
  sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0   # or set it in sysctl.d
  ```

  or ship an AppArmor profile that grants `userns` to `/usr/bin/bwrap`.
  Without it `bwrap` exits immediately; the bridge reports the plugin's exit
  status and stderr tail (e.g. `setting up uid map: Permission denied`)
  rather than a bare timeout. `ka-agent doctor` reports the `bwrap` version
  or its absence.
- **macOS**: stock. `/usr/bin/sandbox-exec` ships with the system (Apple
  marks it deprecated; it still applies profiles). `ka-agent doctor` runs
  the plugin profile around `/bin/sh -c :` and reports a refusal with
  `sandbox-exec`'s diagnostic.

## Verification

- The Seatbelt profile, the `sandbox-exec` argv/env composition and the
  `/plugin` translation are pure functions, unit-tested on every OS (CI
  runs them on Linux).
- `sandbox.rs` carries one live smoke test per backend: bubblewrap on CI
  (Linux), Seatbelt on the macOS CI job, under the real `sandbox-exec`
  (`runs_a_script_plugin_under_seatbelt_and_sees_only_the_sandbox_view`),
  and by the doctor probe. That job is what found the launcher's two needs
  above; before it ran, the backend was compile-checked only.
- `apps/ka-agent/tests/plugin_e2e.rs` is Linux-only: the probe's `/tmp`,
  `/plugin` and `/etc/passwd` checks assert the bubblewrap view.
- Cross-checks on a non-Mac development machine:
  `cargo check -p ka-agent-plugins --all-targets --target x86_64-apple-darwin`
  (and the clippy equivalent) compile the macOS-only code; the application
  does not cross-check that far (`ring`'s build script needs the macOS
  SDK).

## Signing and distribution

- `ka-agent plugin keygen` — one ed25519 keypair per instance under
  `<data>/plugins/keys/` (seed 0600). The public line goes to vendors.
- `ka-agent plugin pack <dir> --out <archive>` — tars the directory
  (deterministic order) and signs the exact archive bytes; the signature is
  written next to the archive as `.sig`.
- `ka-agent plugin install <archive>` — verifies the signature against
  every trusted key, checks the **TOFU pin** (the key that signed an id's
  first install is the only key allowed to sign its updates), unpacks to
  `<data>/plugins/<id>/`, and records the tree digest in
  `installed.json`. Install never enables.
- Updates keep the operator's enable state; installs of new ids start
  disabled.
- **Tampering with installed files is detected at bridge load**: the
  recomputed tree digest must match the pinned one, otherwise the plugin is
  disabled with a visible reason and its tools disappear from `tools/list`.

## Lifecycle

```
ka-agent plugin keygen
ka-agent plugin pack ./my-plugin --out ./my-plugin-0.1.0.kplug
ka-agent plugin install ./my-plugin-0.1.0.kplug
ka-agent plugin enable my-plugin
ka-agent plugin list          # id, version, state, tools
ka-agent plugin disable my-plugin
ka-agent plugin rm my-plugin  # refuses while enabled
```

Enable/disable is policy and therefore CLI-only (SEED.md §5); a change takes
effect the next time the engine spawns the bridge. On Windows `install` and
`enable` refuse: plugins need Linux or macOS.

## Policy at call time

For each `tools/call` of a plugin tool the bridge:

1. checks every declared scope against the grants store
   (refusal message names the `ka-agent grant add` line);
2. for `local_write`/`external_write` records an intent
   (`executing` → `done`/`failed`) — the same audit trail as first-party
   writes;
3. spawns the sandbox and forwards the call;
4. settles the intent.

Effect floors in v1: `read` needs only the plugin to be enabled;
`local_write`/`external_write` need their scopes granted (the grant is the
approval, as for the first-party GitHub tools). Plugin tools reach engines
as `kagent__<tool>` through the single `[[mcp]]` bridge, so ka's own
permission logic never gates them.

## Authoring

- `examples/plugins/probe` is the reference: a dependency-free Rust MCP
  server with three read tools and the sandbox-escape report
  (`probe.sandbox`, whose checks assert the bubblewrap view).
- Tool answers are plain text (put in `content[0].text`), truncated at
  64 KiB; errors set `isError: true`.
- Print one JSON-RPC line per response, flush per line, and answer
  `initialize` → `tools/call`. The process is killed after each call:
  stateless tools only.
- Test locally with `KAGENT_PLUGIN_DEBUG=1 ka-agent __mcp` and JSON-RPC on
  stdin.

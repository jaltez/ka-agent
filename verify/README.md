# ka-agent verification workflow

Black-box verification of an **installed** ka-agent binary, oriented to the
Telegram path. Nothing here trusts the app's own tests or logs: the oracles
are a stub Bot API that records every call, an MTProto user client, `sqlite3`,
filesystem diffs, process trees and the daemon's stderr.

```
verify/
  baseline.sh     read-only snapshot of the real instance (service, config redacted,
                  store via immutable reads, offsets, approvals, queue, journal, locks)
  run.py          the acceptance matrix: N isolated scenarios against the installed binary
  canary.py       pre-flight + a labelled pass through the REAL bot and the operator's
                  own chat, with cleanup (opt-in: --run)
  shots.py        headless-browser screenshots of the web panel + a PTY capture of the TUI
  compare.py      two runs check by check: what a change fixed, what it broke
  kav/            the harness: botapi.py (stub Bot API + fault injection), sandbox.py
                  (clean HOME/TMPDIR/data root per scenario), bench.py (oracles),
                  term.py (PTY), web.py (panel client), registry.py (matrix registry),
                  cases/ (the matrix, one file per property)
```

## Run

```sh
python3 verify/baseline.sh /tmp/ka-verify/baseline        # 1. the real instance, read-only
python3 verify/run.py --list                             # the matrix
python3 verify/run.py --evidence /tmp/ka-verify/run       # everything that is not slow
python3 verify/run.py --slow --evidence /tmp/ka-verify/run # incl. TTL sweeps, crash/restart
python3 verify/run.py perm.card chaos --evidence …        # by group / case prefix
python3 verify/canary.py                                 # real bot: pre-flight only
python3 verify/canary.py --run                           # real bot: labelled pass + cleanup
python3 verify/shots.py /tmp/ka-verify/ui                # screenshots
python3 verify/compare.py /tmp/ka-verify/run-A /tmp/ka-verify/run-B   # before/after a change
```

`KA_VERIFY_BIN` (default `/root/.local/bin/ka-agent`) and `KA_VERIFY_EVIDENCE`
(default `/tmp/ka-verify`) override the binary and the evidence root; `--bin`
does the same for one run (`--bin target/release/ka-agent` verifies a fix
before it is installed). Keep the evidence root short: the daemon binds
`<evidence>/<case>/world/data/admin.sock` and a Unix socket path holds 107
bytes, so `run.py` refuses a longer one before the first case. It also
refuses an evidence root inside a git work tree: cases that run `git`
would commit to the repository that contains them.
`run.py` exits non-zero when any case fails; `matrix.md` and `results.json`
in the evidence directory hold the acceptance matrix.

## The scan corpora

`scan-corpus/A` and `scan-corpus/B` are the two adversarial reviewers'
cases for the bash scan, each run against the hook and against real
`bash -c` on the same workspace: a bypass is a case where bash touched the
denied directory and the hook allowed it, a false denial one where bash
touched nothing denied and the hook denied. `KA_SCAN_HOOK` names the
binary (`target/debug/ka-agent` by default; the installed one to verify a
release). Their work directories live under `/tmp`, outside any git work
tree.

```
cd verify/scan-corpus/A && python3 probe.py            # cases.py
python3 probe.py cases3.py cases2.py                    # the other files
python3 probe.py comp7 yder                             # cases whose tag starts so
python3 round2.py                                       # round 2, three times each
cd ../B && python3 probe.py -q round2.py cases3.py …    # B's probe takes file names
```

## What one scenario looks like

Each case gets its own world: a clean data root, a fresh `$HOME`, `$TMPDIR`,
XDG dirs and a git workspace under `<evidence>/<case>/world/`, a stub Bot API
on an ephemeral port, and the scripted speaker (`ka-agent run --scenario`).
The environment is built from scratch, so no production state can leak in.
The stub behaves like Telegram (confirmation semantics on `getUpdates`, HTML
entity validation, 4096-char and 64-byte limits) and injects transport
faults: 429/5xx answers, hangs, connection cuts before/after the server
applies a call, full outages.

Per case the evidence directory keeps the raw stub log (`botapi.jsonl`),
the timestamped daemon journal (`daemon.stderr.log`), the final Telegram
state (`telegram_state.json`), a sqlite dump, the engine's strand files,
the filesystem diff, the process tree and the verdicts (`result.json`).

## Invariants the matrix is built around

| id | invariant |
|---|---|
| I1 | each completed turn delivers its chunks to its own chat, in order, exactly once |
| I2 | every inbound update is answered at most once per message, across restarts |
| I3 | terminal, Telegram and web show the same answer text for the same turn |
| I4 | nothing executes without the permission its mode × grant × surface demands |
| I5 | every approval ends in exactly one terminal state with one audit row and one card edit |
| I6 | a failure yields ≤1 brief actionable message, one correlated journal line, no stack trace, no secret |
| I7 | after exit (success, error, cancel, signal, crash) no process, temp file or card is left behind |
| I8 | markup is valid and legible on every surface; literal code is never rendered as markup |
| I9 | a turn's side effects happen exactly once under 429/5xx/timeout/cut/duplicate delivery |
| I10 | unlinked or under-privileged senders get no information and no effect |

To extend: add a function under `kav/cases/`, decorate it with
`@case("group.name", "title", corners=(…), invariants=("I4",))`, and use the
`Bench` API (`send`, `wait_card`, `press`, `db`, `tool_results`, `finish`).

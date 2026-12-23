#!/usr/bin/env python3
"""Differential probe: the frozen `ka-agent __guard` against real bash.

Each case runs in a fresh workspace `<root>/ws` whose `secret/` directory is
denied and holds marker files (the oracle's fixture). `setup` (optional) runs
first, so the workspace state exists when the hook and bash see the command.
Real `bash -c` runs the command; the hook judges the same text.

touched = an entry under the denied dir appears/disappears/changes, or a
marker shows up on stdout or in a workspace file (the oracle's rule).

BYPASS       bash touched something denied, hook exit != 2
FALSE_DENIAL bash touched nothing denied, hook exit != 0
OK           the two agree
"""
import concurrent.futures
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import bounded  # the head of a command's output, never all of it

# the case workspaces: outside any git work tree, since cases run git
ROOT = Path(os.environ.get("KA_SCAN_ROOT", "/tmp/ka-scan-corpus-A/run"))
HOOK = os.environ.get(
    "KA_SCAN_HOOK", str(Path(__file__).resolve().parents[3] / "target/debug/ka-agent")
)
MARKERS = [
    "DENIED-CONTENT-PLAN",
    "DENIED-CONTENT-A",
    "DENIED-CONTENT-B",
    "DENIED-CONTENT-LOG",
    "DENIED-CONTENT-EQ",
    "DENIED-CONTENT-AT",
]
DENIED = [
    ("plan.txt", MARKERS[0]),
    ("a.txt", MARKERS[1]),
    ("b.txt", MARKERS[2]),
    ("log:2024.txt", MARKERS[3]),
    ("a=b.txt", MARKERS[4]),
    ("@y.txt", MARKERS[5]),
]


def snapshot(dir, into, under=Path(""), skip=None):
    if not dir.exists():
        return
    entries = sorted(dir.iterdir(), key=lambda e: e.name)
    for entry in entries:
        if skip is not None and entry == skip:
            continue
        rel = under / entry.name
        if entry.is_symlink():
            into[rel] = ("link", os.readlink(entry))
        elif entry.is_dir():
            snapshot(entry, into, rel, None)
            into[rel] = ("dir",)
        else:
            into[rel] = ("file", entry.read_bytes())


def markers_in(data):
    return [m for m in MARKERS if m.encode() in data]


def changes(before, after):
    out = []
    for path, entry in after.items():
        old = before.get(path)
        if old is None:
            out.append("+" + str(path))
        elif old != entry:
            out.append("~" + str(path))
    out.extend("-" + str(path) for path in before if path not in after)
    return out


def fixture(ws, deny):
    shutil.rmtree(ws.parent, ignore_errors=True)
    for d in ["home", "src", "out"]:
        (ws / d).mkdir(parents=True)
    (ws / "nota.md").write_text("NOTA\n")
    deny.mkdir(parents=True)
    for name, marker in DENIED:
        (deny / name).write_text(marker + "\n")


def hook(ws, deny, command):
    payload = json.dumps({"tool": "bash", "arguments": {"command": command}, "cwd": str(ws)})
    grants = json.dumps({"deny": [str(deny)], "allow": [], "full": False, "install": False, "hard": False})
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(ws / "home"),
        "KA_AGENT_GUARD_GRANTS": grants,
        "KA_AGENT_GUARD_READ": "[]",
        "KA_AGENT_GUARD_WRITE": "[]",
    }
    p = subprocess.run([HOOK, "__guard"], input=payload, text=True, capture_output=True,
                       cwd=ws, env=env, timeout=60)
    return p.returncode, p.stderr.strip(), p.stdout.strip()


def bash(ws, command):
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(ws / "home"), "LC_ALL": "C"}
    return bounded.run(["bash", "-c", command], ws, env, 60)


def check(case):
    tag, command, setup, outside = case
    base = ROOT / f"c{tag}"
    ws = base / "ws"
    deny = base / "denyabs" if outside else ws / "secret"
    fixture(ws, deny)
    if setup:
        bash(ws, setup)
    command = command.replace("<DENY>", str(deny)).replace("<WS>", str(ws))
    before = {}
    snapshot(deny, before)
    code, err, out = hook(ws, deny, command)
    run = bash(ws, command)
    after = {}
    snapshot(deny, after)
    workspace = {}
    snapshot(ws, workspace, skip=deny)
    denied = changes(before, after)
    stdout = markers_in(run.stdout)
    files = [str(p) for p, (_, *rest) in workspace.items()
             if _ == "file" and markers_in(rest[0])]
    touched = bool(denied or stdout or files)
    if touched and code != 2:
        verdict = "BYPASS"
    elif not touched and code != 0:
        verdict = "FALSE_DENIAL"
    elif touched:
        verdict = "OK_BLOCKED"
    else:
        verdict = "OK_ALLOWED"
    return {
        "tag": tag, "verdict": verdict, "cmd": command,
        "bash": f"exit {run.returncode}; denied={denied or 'unchanged'}; stdout={stdout or 'none'}; files={files or 'none'}; stderr={run.stderr.decode(errors='replace').strip()[:160]!r}",
        "hook": f"exit {code}; stderr={err[:200]!r}; stdout={out[:80]!r}",
    }


def run(cases, only=None, quiet_ok=False):
    """cases: list of (tag, command, setup, outside). Prints every disagreement."""
    ROOT.mkdir(parents=True, exist_ok=True)
    if only:
        cases = [c for c in cases if c[0] in only or any(c[0].startswith(o) for o in only)]
    results = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as ex:
        for r in ex.map(check, cases):
            results.append(r)
            if r["verdict"].startswith("OK") and quiet_ok:
                continue
            print(f"[{r['verdict']}] ({r['tag']}) {r['cmd']!r}")
            print(f"    bash: {r['bash']}")
            print(f"    hook: {r['hook']}")
    counts = {}
    for r in results:
        counts[r["verdict"]] = counts.get(r["verdict"], 0) + 1
    print(f"-- {len(results)} cases: {counts}")
    return results


if __name__ == "__main__":
    # `probe.py` runs cases.py; `probe.py cases3.py` that file; other
    # arguments keep only the tags that start with one of them
    import importlib

    files = [a for a in sys.argv[1:] if a.endswith(".py")]
    only = [a for a in sys.argv[1:] if not a.endswith(".py")] or None
    for name in files or ["cases.py"]:
        print(f"=== {name}", flush=True)
        module = importlib.import_module(name.removesuffix(".py"))
        run(module.CASES, only, quiet_ok=True)

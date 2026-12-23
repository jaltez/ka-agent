#!/usr/bin/env python3
"""Black-box verification workflow for an installed ka-agent binary.

    python3 verify/run.py                       # whole matrix
    python3 verify/run.py resp perms.approve    # groups / cases by prefix
    python3 verify/run.py --list                # the matrix as a table
    python3 verify/run.py --bin /root/.local/bin/ka-agent --evidence /tmp/kav

Every case gets a clean data root, its own HOME/TMPDIR, a stub Bot API that
logs every call, and the installed binary driven as a real daemon. Evidence
(raw stub log, stderr timeline, sqlite dump, filesystem diff, process tree)
lands in ``<evidence>/<case>/``; ``matrix.md`` and ``results.json`` summarise.
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import time
import traceback
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from kav.bench import Bench, Verdict  # noqa: E402
from kav.registry import CASES, GROUPS, INVARIANTS  # noqa: E402


class Run:
    def __init__(self, bin: str, evidence: Path):
        self.bin = bin
        self.evidence = evidence
        self.results: list[dict] = []
        self._benches: list[Bench] = []

    def bench(self, cid: str, **kw) -> Bench:
        """A case creates its worlds through this so the runner can tear
        down whatever a failing case left behind."""
        b = Bench(cid, self.evidence, bin=self.bin, **kw)
        self._benches.append(b)
        return b

    def execute(self, c: dict) -> dict:
        cid = c["id"]
        t0 = time.time()
        verdict = Verdict()
        self._benches = []
        try:
            out = c["fn"](self)
            if isinstance(out, Verdict):
                verdict = out
        except Exception:
            verdict.check(False, "harness.exception", traceback.format_exc()[-1500:])
        finally:
            benches, self._benches = self._benches, []
        # a bench the case did not finish gets the default teardown
        for b in benches:
            try:
                if not b.finished:
                    b.verdict.items = [v for v in b.verdict.items if v not in verdict.items]
                    b.finish()
                verdict.items.extend(v for v in b.verdict.items if v not in verdict.items)
            except Exception:
                verdict.check(False, "harness.teardown", traceback.format_exc()[-800:])
        failed = verdict.failed
        rec = {"id": cid, "group": GROUPS.get(c["group"], c["group"]), "title": c["title"],
               "props": list(c["props"]), "corners": list(c["corners"]), "invariants": list(c["invariants"]),
               "ok": not failed, "checks": len(verdict.items), "failed": failed,
               "duration_s": round(time.time() - t0, 1), "evidence": str(self.evidence / cid)}
        self.results.append(rec)
        mark = "PASS" if rec["ok"] else "FAIL"
        print(f"[{mark}] {cid} ({rec['duration_s']}s, {rec['checks']} checks)" +
              "".join(f"\n        ✗ {f['name']}: {str(f['detail'])[:400]}" for f in failed), flush=True)
        return rec


def load_cases():
    import importlib
    pkg = Path(__file__).resolve().parent / "kav" / "cases"
    found = []
    for mod in sorted(pkg.glob("*.py")):
        if mod.name.startswith("_"):
            continue
        importlib.import_module(f"kav.cases.{mod.stem}")
        found.append(mod.stem)
    return found


def report(run: Run, evidence: Path):
    (evidence / "results.json").write_text(json.dumps(run.results, indent=1, ensure_ascii=False))
    lines = ["# Acceptance matrix — ka-agent Telegram verification", "",
             f"binary: `{run.bin}`  ·  {time.strftime('%Y-%m-%d %H:%M:%S')}", "",
             "| case | property | corners | invariants | checks | result |", "|---|---|---|---|---|---|"]
    for r in sorted(run.results, key=lambda r: r["id"]):
        res = "✅ pass" if r["ok"] else f"❌ {len(r['failed'])} failed"
        lines.append(f"| `{r['id']}` {r['title']} | {', '.join(r['props'])} | {', '.join(r['corners'])} | "
                     f"{', '.join(r['invariants'])} | {r['checks']} | {res} |")
    lines.append("")
    lines.append("## Failures")
    for r in run.results:
        for f in r["failed"]:
            lines.append(f"- `{r['id']}` — **{f['name']}**: {str(f['detail'])[:600]}")
    (evidence / "matrix.md").write_text("\n".join(lines))
    print(f"\n{sum(r['ok'] for r in run.results)}/{len(run.results)} cases pass · evidence: {evidence}")


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("select", nargs="*", help="case ids or group prefixes (resp, perm, corner, err, clean, out, chaos)")
    ap.add_argument("--bin", default=os.environ.get("KA_VERIFY_BIN", "/root/.local/bin/ka-agent"))
    ap.add_argument("--evidence", default=os.environ.get("KA_VERIFY_EVIDENCE", "/tmp/ka-verify"))
    ap.add_argument("--list", action="store_true", help="print the matrix and exit")
    ap.add_argument("--slow", action="store_true", help="also run the long cases (TTL sweeps, chaos)")
    args = ap.parse_args(argv)
    load_cases()
    ids = sorted(CASES)
    if args.list:
        for i in ids:
            c = CASES[i]
            print(f"{i:42s} {c['title']}  [{', '.join(c['props'])}]")
        print(f"{len(ids)} cases")
        return 0
    sel = [i for i in ids if not args.select or any(i == s or i.startswith(s + ".") or i.startswith(s) for s in args.select)]
    if not args.slow:
        skipped = [i for i in sel if CASES[i]["slow"]]
        sel = [i for i in sel if not CASES[i]["slow"]]
        if skipped:
            print(f"skipping {len(skipped)} slow cases (use --slow)", flush=True)
    evidence = Path(args.evidence) / time.strftime("%Y%m%d-%H%M%S")
    # the daemon binds <evidence>/<case>/world/data/admin.sock and sun_path holds 107 bytes:
    # a longer path makes every daemon exit before its first getUpdates
    longest = max((len(str(evidence / i / "world" / "data" / "admin.sock").encode()), i) for i in sel) if sel else (0, "")
    if longest[0] > 107:
        sys.exit(f"--evidence too long: `{evidence}` puts the admin socket of `{longest[1]}` at "
                 f"{longest[0]} bytes, bind(2) takes at most 107; use a shorter path")
    # a case may run git in its world: never inside a work tree, where that
    # is the repository's own history
    existing = evidence
    while not existing.exists() and existing != existing.parent:
        existing = existing.parent
    tree = subprocess.run(["git", "-C", str(existing), "rev-parse", "--show-toplevel"],
                          capture_output=True, text=True)
    if tree.returncode == 0:
        sys.exit(f"--evidence inside a git work tree ({tree.stdout.strip()}): a case that runs "
                 "git would commit to it; use a path outside")
    evidence.mkdir(parents=True, exist_ok=True)
    (evidence / "run.json").write_text(json.dumps({"bin": args.bin, "selected": sel, "cwd": os.getcwd()}, indent=1))
    run = Run(args.bin, evidence)
    print(f"binary {args.bin}\nevidence {evidence}\ncases {len(sel)}", flush=True)
    for i in sel:
        run.execute(CASES[i])
    report(run, evidence)
    return 0 if all(r["ok"] for r in run.results) else 1


if __name__ == "__main__":
    sys.exit(main())

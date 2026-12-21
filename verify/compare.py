#!/usr/bin/env python3
"""Compare two matrix runs check by check: what a change fixed, what it broke.

    python3 verify/compare.py <baseline-run-dir> <new-run-dir>   # each holds results.json

A case that fails in both runs but with different checks shows up under
both headings; a check missing from one run is listed as such.
"""
from __future__ import annotations

import json
import sys
from pathlib import Path


def load(run: str) -> dict[str, dict]:
    results = json.loads((Path(run) / "results.json").read_text())
    return {r["id"]: r for r in results}


def failed_checks(r: dict) -> set[str]:
    return {c["name"] for c in r.get("failed", [])}


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__)
        return 2
    old, new = load(sys.argv[1]), load(sys.argv[2])
    fixed, broken, missing = [], [], []
    for case in sorted(set(old) | set(new)):
        if case not in old or case not in new:
            missing.append(f"{case}: only in {'the new run' if case not in old else 'the baseline'}")
            continue
        was, is_now = failed_checks(old[case]), failed_checks(new[case])
        for name in sorted(was - is_now):
            fixed.append(f"{case}: {name}")
        for name in sorted(is_now - was):
            detail = next(c["detail"][:160] for c in new[case]["failed"] if c["name"] == name)
            broken.append(f"{case}: {name}  —  {detail}")
    print(f"baseline {sum(r['ok'] for r in old.values())}/{len(old)} pass · new {sum(r['ok'] for r in new.values())}/{len(new)} pass")
    print(f"\nFIXED ({len(fixed)}) — checks that failed before and pass now")
    print("\n".join("  ✓ " + line for line in fixed) or "  (none)")
    print(f"\nBROKEN ({len(broken)}) — checks that pass before and fail now (regressions unless intended)")
    print("\n".join("  ✗ " + line for line in broken) or "  (none)")
    print(f"\nCASE SET ({len(missing)})")
    print("\n".join("  · " + line for line in missing) or "  (same cases)")
    return 1 if broken else 0


if __name__ == "__main__":
    sys.exit(main())

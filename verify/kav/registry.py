"""The acceptance-matrix registry: every case declares its property,
corners and the invariants it guards, so the report can be sliced by any
of them and new cases slot in without touching the runner."""
from __future__ import annotations

CASES: dict[str, dict] = {}
GROUPS: dict[str, str] = {
    "resp": "Responses — correct, deterministic, coherent across surfaces",
    "perm": "Permissions — mode × grant × route × surface, bypass attempts, TTL",
    "corner": "Corners — every feature reachable from Telegram",
    "err": "Errors — brief notice, correlated detail, no noise, redacted",
    "clean": "Cleanup — zero orphans after success/error/cancel/crash",
    "out": "Output — legibility, escaping, chunking, entities per surface",
    "chaos": "Chaos — signals, restart, duplicates, rate limits, cuts, expiry",
}

# The invariants the matrix is built around (strong first).
INVARIANTS: dict[str, str] = {
    "I1": "each completed turn delivers its chunks to its own chat, in order, exactly once",
    "I2": "every inbound update is answered at most once per message (no duplicate turns), "
          "across restarts; none lost after the offset was persisted",
    "I3": "terminal, Telegram and web show the same answer text for the same turn",
    "I4": "nothing executes without the permission its mode × grant × surface demands "
          "(effect oracle: filesystem/process, not the reply)",
    "I5": "every approval ends in exactly one terminal state with one audit row and one card edit",
    "I6": "a failure yields ≤1 brief actionable message, one correlated detail line per turn, "
          "no stack trace, no secret",
    "I7": "after exit (success, error, cancel, signal, crash) no process, temp file or card is left behind",
    "I8": "markup is valid and legible on every surface; literal code is never rendered as markup",
    "I9": "a turn's side effects happen exactly once under 429/5xx/timeout/cut/duplicate delivery",
    "I10": "unlinked or under-privileged senders get no information and no effect",
}


def case(cid: str, title: str, *, props: tuple = (), corners: tuple = (), invariants: tuple = (),
         timeout: float = 180.0, slow=False, skip_if: str | None = None):
    def deco(fn):
        if cid in CASES:
            raise SystemExit(f"duplicate case id {cid}")
        CASES[cid] = {"id": cid, "title": title, "fn": fn, "props": props or (cid.split(".")[0],),
                      "corners": corners, "invariants": invariants, "timeout": timeout,
                      "slow": slow, "skip_if": skip_if, "group": cid.split(".")[0]}
        return fn
    return deco

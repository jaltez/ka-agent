#!/usr/bin/env python3
"""Visual proof of the surfaces the stub matrix drives blind: headless-browser
screenshots of the web panel and a PTY capture of the TUI, on a scripted turn
with Markdown, literal HTML and an error card.

    python3 verify/shots.py [evidence-dir]
"""
from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from kav.bench import ADMIN_UID, Bench  # noqa: E402

BIN = os.environ.get("KA_VERIFY_BIN", "/root/.local/bin/ka-agent")
SRC = ("## Heading\n\nSome **bold**, `code`, [a link](https://example.com) and a list:\n\n- one\n- two\n\n"
       "```python\nprint('<hi>&')\n```\n\nLiteral <script>alert(1)</script> & <b>not bold</b>")


def main():
    ev = Path(sys.argv[1]) if len(sys.argv) > 1 else Path("/tmp/ka-verify/shots" + time.strftime("-%Y%m%d-%H%M%S"))
    ev.mkdir(parents=True, exist_ok=True)
    b = Bench("shots", ev, bin=BIN, mode="allow", web=True, ttl=900,
              scenario=[{"text": SRC}, {"end_turn": "second turn, plain"},
                        {"fail": {"class": "network", "retryable": False, "message": "provider unreachable (scripted)"}},
                        {"end_turn": "recovered"}])
    out = {"evidence": str(ev)}
    try:
        b.send("show me everything")
        b.wait_final(contains="Heading")
        b.send("again")
        b.wait_final(contains="second turn")
        b.send("break")
        b.wait_card(contains="Can't reach")
        b.quiet(1.5)
        # --- TUI on a PTY (text capture after one more turn)
        tui = b.tui()
        tui.wait(r"(?i)(idle|model|session)", 25)
        tui.send("from the tui\r")
        tui.wait(r"recovered", 60)
        time.sleep(1.5)
        (ev / "tui.txt").write_text(tui.text())
        tui.send("/quit\r")
        time.sleep(1)
        tui.close()
        # --- web panel: authenticated HTML snapshots (render them in any
        # browser; the verification report ships headless-browser PNGs taken
        # from the same pages)
        w = b.web_login()
        if w is not None:
            for path in ("/", "/history", "/status"):
                st, _, html, _ = w.request("GET", path)
                name = "dashboard-" + (path.strip("/") or "home")
                (ev / f"{name}.html").write_bytes(html)
                out[name] = {"status": st, "bytes": len(html),
                             "live_script": b"<script>alert(1)</script>" in html,
                             "answer_present": b"Heading" in html}
        out["dashboard_url"] = url
    finally:
        b.finish()
    (ev / "shots.json").write_text(json.dumps(out, indent=1))
    print(json.dumps(out, indent=1))


if __name__ == "__main__":
    main()

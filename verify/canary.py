#!/usr/bin/env python3
"""Controlled canary against the REAL Telegram Bot API in the operator's own
chat with the bot: labelled messages, independent oracles (an MTProto user
client, raw Bot API reads, the daemon's journal, sqlite), full cleanup.

    python3 verify/canary.py                 # pre-flight only — nothing is sent
    python3 verify/canary.py --run           # the labelled passes + cleanup
    python3 verify/canary.py --run --keep    # leave the labelled messages in place

Why this isolation (see the verification report): the channel answers private
chats of linked identities only, so a "test chat" can only be a linked
account's private chat; the only authorised account here is the operator's.
A clean data root keeps production state out; the production token lock
(KA_AGENT_HOME) keeps two pollers off one token; the pre-flight refuses to run
when another poller is active or real updates are pending (a canary poller
would consume them). The bot token is read from the production secret file,
passed to the daemon by environment only, scrubbed from every byte of
evidence and never printed. Side effects on the real bot: the command menu
and description are re-registered by the canary daemon (same binary), and
the server-side update offset advances past the labelled messages.
"""
from __future__ import annotations

import argparse
import asyncio
import hashlib
import json
import os
import signal
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from kav.sandbox import Sandbox  # noqa: E402

BIN = os.environ.get("KA_VERIFY_BIN", "/root/.local/bin/ka-agent")
TOKEN_FILE = Path(os.environ.get("KA_CANARY_TOKEN_FILE", "/root/.ka-agent/profiles/default/secrets/telegram.bot_token"))
PROD_HOME = Path(os.environ.get("KA_CANARY_HOME", "/root/.ka-agent"))
TG_DIR = Path(os.environ.get("KA_CANARY_TG_DIR", "/root/.ka-agent/tgtest"))
EVIDENCE_ROOT = Path(os.environ.get("KA_VERIFY_EVIDENCE", "/tmp/ka-verify")) / "canary"
TG_PYTHON = TG_DIR / "venv" / "bin" / "python"


# ------------------------------------------------------------------ plumbing

class RedactingTee(threading.Thread):
    """Timestamp every line the daemon writes; scrub the token before it lands."""

    def __init__(self, path: Path, secrets: list[bytes]):
        super().__init__(daemon=True)
        self.path, self.secrets = path, [s for s in secrets if s]
        self.lines: list[tuple[float, str]] = []
        self.leaks = 0
        self.pipe = None
        self.buf = b""

    def run(self):
        with open(self.path, "ab", buffering=0) as f:
            for raw in self.pipe:
                for s in self.secrets:
                    n = raw.count(s)
                    if n:
                        self.leaks += n
                        raw = raw.replace(s, b"<REDACTED_TOKEN>")
                f.write(raw)
                self.buf += raw
                while b"\n" in self.buf:
                    line, self.buf = self.buf.split(b"\n", 1)
                    self.lines.append((time.time(), line.rstrip(b"\r").decode(errors="replace")))


def bot_api(token: str, method: str, **params):
    req = urllib.request.Request(f"https://api.telegram.org/bot{token}/{method}",
                                 data=json.dumps(params).encode(), headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.status, json.loads(r.read().decode())
    except urllib.error.HTTPError as e:
        try:
            return e.code, json.loads(e.read().decode())
        except Exception:
            return e.code, {}


def token_lock_path(token: str) -> Path:
    return PROD_HOME / "locks" / ("telegram-" + hashlib.sha256(token.encode()).digest()[:8].hex())


def lock_held(path: Path) -> bool:
    import fcntl
    if not path.exists():
        return False
    fd = os.open(path, os.O_RDWR)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        fcntl.flock(fd, fcntl.LOCK_UN)
        return False
    except OSError:
        return True
    finally:
        os.close(fd)


def _leftover(world: Path) -> list:
    out = []
    for pid in os.listdir("/proc"):
        try:
            if str(world).encode() in open(f"/proc/{pid}/environ", "rb").read() \
                    and b"ka-agent" in open(f"/proc/{pid}/cmdline", "rb").read():
                out.append(int(pid))
        except OSError:
            continue
    return out


def chat_of(u: dict):
    m = u.get("message") or u.get("callback_query", {}).get("message") or u.get("edited_message") or {}
    return (m.get("chat") or {}).get("id")


# ------------------------------------------------- the MTProto user client

USER_SCRIPT = r'''
import asyncio, json, sys, time, pathlib
from telethon import TelegramClient
BASE = pathlib.Path(sys.argv[1]); BOT = sys.argv[2]; CMD = sys.argv[3]
creds = {k.strip(): v.strip() for k, v in (l.split("=", 1) for l in (BASE / "creds.env").read_text().splitlines() if "=" in l)}
def ser(m):
    react = [getattr(rr, "emoticon", None) or getattr(rr, "emoji", None) or "?" for rr in (m.reactions.results if m.reactions else []) for _ in range(rr.count)]
    return {"id": m.id, "out": m.out, "date": m.date.timestamp() if m.date else None,
            "edit_date": m.edit_date.timestamp() if m.edit_date else None, "text": m.message or "",
            "entities": [{"type": type(e).__name__.replace("MessageEntity", ""), "offset": e.offset, "length": e.length,
                          **({"url": e.url} if getattr(e, "url", None) else {}),
                          **({"language": e.language} if getattr(e, "language", None) else {})} for e in (m.entities or [])],
            "media": type(m.media).__name__ if m.media else None,
            "buttons": [[b.text for b in row] for row in m.buttons] if m.buttons else None,
            "reaction": react, "reply_to": m.reply_to_msg_id}
def key(m):
    return (m.id, m.edit_date.timestamp() if m.edit_date else 0, tuple(ser(m)["reaction"]), bool(m.buttons))
async def main():
    client = TelegramClient(str(BASE / "tgtest.session"), int(creds["api_id"]), creds["api_hash"])
    await client.connect()
    if not await client.is_user_authorized():
        print(json.dumps({"ok": False, "error": "session not authorised"})); return
    me = await client.get_me()
    bot = await client.get_entity(BOT)
    out = {"ok": True, "me": {"id": me.id, "bot": me.bot}, "bot_id": bot.id}
    async def fetch(min_id, quiet, timeout):
        seen = {}; t0 = last = time.time()
        while time.time() - t0 < timeout:
            async for m in client.iter_messages(bot, min_id=min_id, limit=60):
                k = key(m)
                if k not in seen:
                    seen[k] = ser(m); last = time.time()
            if seen and time.time() - last >= quiet:
                break
            await asyncio.sleep(0.4)
        return sorted(seen.values(), key=lambda d: (d["id"], d["edit_date"] or 0))
    stdin = sys.stdin.read()
    if CMD == "send":
        m = await client.send_message(bot, stdin)
        out["sent"] = ser(m)
        out["replies"] = await fetch(m.id - 1, float(sys.argv[4]), float(sys.argv[5]))
    elif CMD == "click":
        mid, row, col = int(sys.argv[4]), int(sys.argv[5]), int(sys.argv[6])
        msgs = [m async for m in client.iter_messages(bot, min_id=mid - 1, max_id=mid + 1, limit=1)]
        try:
            await msgs[0].click(row, col)
            out["clicked"] = True
        except Exception as e:
            out["clicked"] = False; out["click_error"] = str(e)[:120]
        out["replies"] = await fetch(mid - 1, float(sys.argv[7]), float(sys.argv[8]))
    elif CMD == "delete":
        ids = sorted({int(x) for x in stdin.split()})
        if ids:
            await client.delete_messages(bot, ids, revoke=True)
        out["deleted"] = ids
    elif CMD == "sweep":
        msgs = [m async for m in client.iter_messages(bot, limit=300)]
        labelled = [m for m in msgs if stdin and stdin in (m.message or "")]
        first = min((m.id for m in labelled), default=None)
        # the labelled questions and everything the bot answered after the first one
        ids = sorted({m.id for m in labelled} | {m.id for m in msgs if first is not None and m.id > first and not m.out})
        if ids:
            await client.delete_messages(bot, ids, revoke=True)
        out["swept"] = ids
    elif CMD == "list":
        label = sys.argv[4]; want = {int(x) for x in stdin.split()}
        out["remaining"] = [{"id": m.id, "out": m.out, "text": (m.message or "")[:60]}
                            async for m in client.iter_messages(bot, limit=300) if m.id in want or (label and label in (m.message or ""))]
    await client.disconnect()
    print(json.dumps(out))
asyncio.run(main())
'''


def tg(bot: str, cmd: str, *args, stdin: str = "", timeout=180) -> dict:
    r = subprocess.run([str(TG_PYTHON), "-c", USER_SCRIPT, str(TG_DIR), bot, cmd, *args], input=stdin.encode(),
                       capture_output=True, timeout=timeout)
    lines = r.stdout.decode().strip().splitlines()
    if not lines:
        raise RuntimeError(f"tg {cmd}: no output; stderr: {r.stderr.decode()[-400:]}")
    return json.loads(lines[-1])


# ------------------------------------------------------------------- probes

LONG = "\n\n".join(f"P{i:03d} " + ("lorem ipsum dolor sit amet consectetur " * 6).strip() for i in range(1, 41))
SPEAKER_PROBES = [
    # (name, text, steps, kind)
    ("markdown", "show formatting",
     [{"text": "**bold** and `code` and [a link](https://example.com/x).\n\n- item one\n- item two\n\n```rust\nfn main() {}\n```"}],
     "entities"),
    ("literal_html", "show literal html", [{"text": "<script>alert(1)</script> & <b>not bold</b>"}], "literal"),
    ("unicode", "show unicode", [{"text": "👨‍👩‍👧‍👦 family · 中文测试 · مرحبا · café · 🇪🇸"}], "lossless"),
    ("long_chunks", "show a long answer", [{"text": LONG}], "chunks"),
    ("error_card", "break please",
     [{"fail": {"class": "rate_limit", "retryable": False, "message": "slow down a bit"}}], "error_card"),
]
ROUTER_PROBES = [  # (command, exact number of bot messages expected)
    ("/help", 1), ("/skills", 1), ("/btw", 1), ("/remember", 1), ("/foobar", 1), ("/status", 1), ("/approvals", 1),
]


def check(results, name, ok, detail):
    results.append({"name": name, "ok": bool(ok), "detail": str(detail)[:400]})
    print(f"  [{'PASS' if ok else 'FAIL'}] {name} — {str(detail)[:240]}", flush=True)


def bot_msgs(replies):
    return [m for m in replies if not m["out"]]


def verify_speaker(name, text, steps, kind, replies, results):
    bots = bot_msgs(replies)
    if not bots:
        check(results, f"{name}.answered", False, "no reply from the bot"); return
    t = bots[0]["text"]
    ents = bots[0]["entities"]
    results.append({"name": f"{name}.receipt_reaction_note", "ok": True,
                    "detail": f"reaction seen on the question via MTProto: {replies[0]['reaction'] if replies else None} (👀 is set with setMessageReaction; the user client may not refresh it)"})
    if kind == "entities":
        types = sorted(e["type"] for e in ents)
        check(results, "markdown.one_message", len(bots) == 1, f"{len(bots)} messages")
        check(results, "markdown.entities", {"Bold", "Code", "TextUrl", "Pre"} <= set(types), f"entities: {types}")
        check(results, "markdown.link_url", any(e.get("url") == "https://example.com/x" for e in ents), str(ents))
        check(results, "markdown.no_raw_markup", "**" not in t and "](" not in t and "```" not in t, repr(t[:90]))
    elif kind == "literal":
        check(results, "literal.shown_verbatim", t == "<script>alert(1)</script> & <b>not bold</b>", repr(t))
        check(results, "literal.no_entities", not any(e["type"] in ("Bold", "Url", "TextUrl") for e in ents), str(ents))
    elif kind == "lossless":
        check(results, "unicode.lossless", t == "👨‍👩‍👧‍👦 family · 中文测试 · مرحبا · café · 🇪🇸", repr(t))
    elif kind == "chunks":
        joined = "".join(m["text"] for m in bots)
        check(results, "chunks.lossless", joined.replace("\n\n", "") == LONG.replace("\n\n", ""), f"{len(bots)} messages")
        check(results, "chunks.ordered", all(re_match(r"^P\d{3} ", m["text"]) for m in bots), str([m["text"][:9] for m in bots]))
        check(results, "chunks.under_cap", all(len(m["text"]) <= 4096 for m in bots), str([len(m["text"]) for m in bots]))
        gaps = [round(bots[i + 1]["date"] - bots[i]["date"], 1) for i in range(len(bots) - 1)]
        check(results, "chunks.spaced_1s", all(g >= 0.9 for g in gaps), f"gaps={gaps}")
    elif kind == "error_card":
        check(results, "error.one_card", len(bots) == 1 and "Rate limited" in t, str([m["text"][:50] for m in bots]))
        check(results, "error.brief_actionable", "tap ↻ Retry" in t or "/retry" in t.lower(), t)
        check(results, "error.brief", len(t) <= 500 and "slow down a bit" in t, f"{len(t)} chars")


def re_match(p, s):
    import re
    return re.match(p, s)


# --------------------------------------------------------------------- main

def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--run", action="store_true", help="run the labelled passes (default: pre-flight only)")
    ap.add_argument("--keep", action="store_true", help="do not delete the labelled messages afterwards")
    ap.add_argument("--accept-pending", action="store_true", help="run even if real updates are pending (they would be consumed)")
    ap.add_argument("--only", default="", help="comma-separated phases: speaker,router,approval (default all)")
    args = ap.parse_args(argv)

    run_id = time.strftime("%Y%m%d-%H%M%S")
    label = f"KAV{run_id}"                    # every message the canary sends starts with it
    ev = EVIDENCE_ROOT / run_id
    ev.mkdir(parents=True, exist_ok=True)
    report: dict = {"run": run_id, "label": label, "preflight": {}, "phases": {}, "cleanup": {}}
    print(f"canary {label} · binary {BIN} · evidence {ev}")

    token = TOKEN_FILE.read_text().strip()
    secrets = [token.encode()]
    # ------------------------------------------------------------ pre-flight
    st, me = bot_api(token, "getMe")
    if st != 200 or not me.get("ok"):
        print(f"ABORT: getMe -> {st} {str(me.get('description', me))[:120]}"); return 2
    bot = me["result"]["username"]
    lock = token_lock_path(token)
    st, upd = bot_api(token, "getUpdates", timeout=0, limit=100)     # no offset: nothing is confirmed
    pending = upd.get("result", []) if upd.get("ok") else None
    svc = subprocess.run(["systemctl", "--user", "is-active", "ka-agent.service"], capture_output=True, text=True).stdout.strip()
    try:
        who = tg(bot, "me")
    except Exception as e:
        who = {"ok": False, "error": str(e)[-200:]}
    _, hook = bot_api(token, "getWebhookInfo")
    pre = {"bot": bot, "getUpdates_error": (upd.get("error_code"), upd.get("description")) if not upd.get("ok") else None,
           "pending_updates": None if pending is None else len(pending),
           "webhook": (hook.get("result") or {}).get("url") or None,
           "production_lock_held": lock_held(lock), "production_service": svc or "inactive",
           "user_session": {"ok": who.get("ok"), "id": (who.get("me") or {}).get("id"), "error": who.get("error")}}
    report["preflight"] = pre
    print(json.dumps(pre, ensure_ascii=False))
    uid = (who.get("me") or {}).get("id")
    foreign = [u for u in (pending or []) if chat_of(u) != uid]
    blockers = []
    if not upd.get("ok"):
        blockers.append(f"getUpdates refused ({upd.get('error_code')}) — another poller or a webhook is active")
    if pre["webhook"]:
        blockers.append(f"a webhook is set ({pre['webhook']})")
    if pre["production_lock_held"]:
        blockers.append("the production token lock is held (ka-agent is running)")
    if svc == "active":
        blockers.append("ka-agent.service is active")
    if not who.get("ok"):
        blockers.append(f"user session not available: {who.get('error')}")
    if foreign and not args.accept_pending:
        blockers.append(f"{len(foreign)} real update(s) pending from other chats would be consumed by a canary poller")
    (ev / "report.json").write_text(json.dumps(report, indent=1, ensure_ascii=False))
    if blockers:
        print("ABORT (pre-flight):\n  - " + "\n  - ".join(blockers)); return 3
    if not args.run:
        print("pre-flight OK — nothing sent (use --run for the labelled passes)"); return 0

    # ----------------------------------------------------------------- run
    created: set[int] = set()
    journal: list[tuple[float, str]] = []
    leaks = 0
    world = ev / "world"

    def spawn(mode, scenario):
        nonlocal leaks
        config = {"workspace": "{WS}", "mode": mode, "approval_ttl_secs": 120, "turn_grace_secs": 3,
                  "telegram": {"enabled": True, "token_secret": "telegram.bot_token", "allow_user_ids": [uid]},
                  "web": {"enabled": False}}
        sb = Sandbox(world, bin=BIN, token=token, config=config, scenario=scenario, git_init=not world.exists())
        sb.config_path.write_text(sb.config_path.read_text().replace("{WS}", str(sb.ws)))
        env = sb.env({"KA_AGENT_HOME": str(PROD_HOME), "KA_AGENT_PROFILE": "default"})
        o = RedactingTee(ev / "daemon.stdout.log", secrets)
        e = RedactingTee(ev / "daemon.stderr.log", secrets)
        p = subprocess.Popen([BIN, "run", "--config", str(sb.config_path), "--scenario", str(sb.scenario_path)],
                             cwd=sb.ws, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             start_new_session=True)
        o.pipe, e.pipe = p.stdout, p.stderr
        o.start(); e.start()
        time.sleep(3)
        return sb, p, o, e

    def stop(p, o, e):
        nonlocal leaks, journal
        if p.poll() is None:
            os.killpg(p.pid, signal.SIGTERM)
            try:
                p.wait(30)
            except subprocess.TimeoutExpired:
                os.killpg(p.pid, signal.SIGKILL); p.wait(10)
        time.sleep(0.5)
        for t in (o, e):
            t.join(5)
            leaks += t.leaks
        journal += e.lines
        return p.returncode

    def ask(text, quiet=1.0, timeout=60):
        r = tg(bot, "send", str(quiet), str(timeout), stdin=text)
        created.add(r["sent"]["id"])
        created.update(m["id"] for m in r["replies"])
        return r

    phases = [p for p in ("speaker", "router", "approval") if not args.only or p in args.only.split(",")]
    procs_left = []
    try:
        if "speaker" in phases:
            print("\n# phase speaker (readonly, scripted model)")
            steps: list[dict] = []
            for name, _, st_, _ in SPEAKER_PROBES:
                steps += st_ + ([] if name == "error_card" else [{"end_turn": True}])
            sb, p, o, e = spawn("readonly", {"steps": steps, "stop": "done"})
            res = []
            report["phases"]["speaker"] = res
            check(res, "daemon.started", p.poll() is None, [l for _, l in e.lines][-3:])
            menu = [l for _, l in e.lines if "setMyCommands" in l]
            check(res, "telegram.command_menu_registered", not menu, f"the real Bot API refused setMyCommands: {menu}")
            for name, text, st_, kind in SPEAKER_PROBES:
                r = ask(f"[{label}] {text}")
                (ev / f"probe-{name}.json").write_text(json.dumps(r, ensure_ascii=False, indent=1))
                verify_speaker(name, text, st_, kind, r["replies"], res)
            code = stop(p, o, e)
            check(res, "daemon.clean_exit", code == 0, f"exit {code}")
        if "router" in phases:
            print("\n# phase router (slash commands on the real API)")
            sb, p, o, e = spawn("readonly", {"steps": [{"end_turn": "ENGINE-LEAK"}] * 6, "stop": "done"})
            res = []
            report["phases"]["router"] = res
            for cmd, want in ROUTER_PROBES:
                n0 = len(e.lines)
                r = ask(cmd)                       # a command cannot carry a label: tracked by id for cleanup
                bots = bot_msgs(r["replies"])
                (ev / f"router-{cmd[1:]}.json").write_text(json.dumps(r, ensure_ascii=False, indent=1))
                check(res, f"router.{cmd[1:]}.messages", len(bots) == want,
                      f"{len(bots)} message(s) for {cmd}: {[m['text'][:50] for m in bots]}")
                check(res, f"router.{cmd[1:]}.no_engine_turn", not any("ENGINE-LEAK" in m["text"] for m in bots), "")
                new = [l for _, l in e.lines[n0:] if "HTML refused" in l or "picker" in l or l.startswith("!")]
                check(res, f"router.{cmd[1:]}.journal_quiet", not new, str(new[:2]))
            code = stop(p, o, e)
            check(res, "daemon.clean_exit", code == 0, f"exit {code}")
        if "approval" in phases:
            print("\n# phase approval (ask mode, `true`)")
            sb, p, o, e = spawn("ask", {"steps": [{"call": {"tool": "bash", "args": {"command": "touch kav-canary.txt"}}}, {"text": "approved and ran"}],
                                        "stop": "done"})
            res = []
            report["phases"]["approval"] = res
            r = ask(f"[{label}] run it")
            bots = bot_msgs(r["replies"])
            (ev / "probe-approval-card.json").write_text(json.dumps(r, ensure_ascii=False, indent=1))
            card = next((m for m in bots if m["buttons"]), None)
            check(res, "approval.card", card is not None and [b for row in card["buttons"] for b in row][:2] == ["✅ Allow", "⛔ Deny"],
                  str([(m["text"][:50], m["buttons"]) for m in bots]))
            if card:
                c = tg(bot, "click", str(card["id"]), "0", "0", "1.5", "40")
                created.update(m["id"] for m in c["replies"])
                (ev / "probe-approval-click.json").write_text(json.dumps(c, ensure_ascii=False, indent=1))
                final = [m for m in bot_msgs(c["replies"]) if "approved and ran" in m["text"]]
                check(res, "approval.final_after_allow", bool(final), str([m["text"][:40] for m in bot_msgs(c["replies"])]))
                settled = [m for m in c["replies"] if m["id"] == card["id"] and m["edit_date"]]
                check(res, "approval.card_settled", bool(settled) and settled[0]["text"].startswith("[Approved]"),
                      f"card edit seen: {[(m['text'][:40], m['buttons']) for m in c['replies'] if m['id'] == card['id']]}")
            code = stop(p, o, e)
            check(res, "daemon.clean_exit", code == 0, f"exit {code}")
    finally:
        # whatever happened mid-phase, no canary daemon stays behind
        import signal as _sig
        for pid in os.listdir("/proc"):
            try:
                env = open(f"/proc/{pid}/environ", "rb").read()
                cmd = open(f"/proc/{pid}/cmdline", "rb").read()
            except OSError:
                continue
            if str(world).encode() in env and b"ka-agent" in cmd:
                try:
                    os.kill(int(pid), _sig.SIGTERM)
                except OSError:
                    pass
        time.sleep(3)
        report["leftover_processes"] = _leftover(world)
        report["journal"] = {"lines": [l for _, l in journal], "token_leaks_scrubbed": leaks,
                             "menu_registration": [l for _, l in journal if "setMyCommands" in l]}
        # ---------------------------------------------------------- cleanup
        if args.keep:
            report["cleanup"] = {"kept": True, "message_ids": sorted(created)}
        else:
            sw = tg(bot, "sweep", stdin=f"[{label}]") if "speaker" in phases or "router" in phases or "approval" in phases else {}
            dl = tg(bot, "delete", stdin=" ".join(str(i) for i in sorted(created))) if created else {}
            left = tg(bot, "list", label, stdin=" ".join(str(i) for i in sorted(created))) if created else {"remaining": []}
            report["cleanup"] = {"swept_labelled": sw.get("swept", []), "deleted_by_id": dl.get("deleted", []),
                                 "remaining": left.get("remaining", [])}
        report["token_lock_released"] = not lock_held(lock)
        report["production_service_after"] = subprocess.run(["systemctl", "--user", "is-active", "ka-agent.service"],
                                                            capture_output=True, text=True).stdout.strip() or "inactive"
        import shutil
        shutil.rmtree(world, ignore_errors=True)
        (ev / "report.json").write_text(json.dumps(report, indent=1, ensure_ascii=False))
    allr = [r for ph in report["phases"].values() for r in ph]
    failed = [r for r in allr if not r["ok"]]
    print(f"\ncanary {label}: {len(allr) - len(failed)}/{len(allr)} checks pass · token leaks scrubbed from journal: {leaks} · "
          f"cleanup remaining: {report['cleanup'].get('remaining', 'kept')}")
    print("journal:\n  " + "\n  ".join(l for l in report["journal"]["lines"] if "shutting down" not in l))
    return 0 if not failed else 1


if __name__ == "__main__":
    sys.exit(main())

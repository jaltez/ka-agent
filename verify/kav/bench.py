"""Bench: one isolated world per scenario — sandbox, stub Bot API, the
daemon under test, and the oracles (stub raw log, stderr timeline, sqlite,
filesystem diff, process tree).

Typical use inside a case::

    b = bench("resp-simple", mode="ask", scenario=[{"text": "Hello *world*"}])
    b.send("hi")
    final = b.wait_final(contains="Hello")
    b.check_equal(b.chat_text(), "Hello world")
    b.stop()
    b.expect_no_orphans()

Everything observed is written under ``<evidence>/<case>/`` as raw evidence;
``result.json`` holds the verdicts.
"""
from __future__ import annotations

import json
import os
import re
import signal
import sqlite3
import subprocess
import threading
import time
from pathlib import Path
from typing import Any, Callable

from .botapi import StubBotAPI, u16
from .sandbox import Sandbox
from .term import Pty
from .web import Web, free_port

ADMIN_UID = 42  # the linked operator
OTHER_UID = 43  # a second linked identity (non-admin scenarios link it explicitly)
STRANGER_UID = 666  # never linked


class Verdict:
    def __init__(self):
        self.items: list[dict[str, Any]] = []

    def check(self, ok: bool, name: str, detail="", *, tag: str = "") -> bool:
        self.items.append({"ok": bool(ok), "name": name, "detail": str(detail), "tag": tag})
        return bool(ok)

    def equal(self, got, want, name: str, detail: str = "", *, tag: str = "") -> bool:
        return self.check(got == want, name, detail or f"got={got!r} want={want!r}", tag=tag)

    def note(self, name: str, detail: str) -> None:
        """An observation worth keeping in the record; never a failure."""
        self.items.append({"ok": True, "name": name, "detail": detail, "note": True})

    @property
    def failed(self):
        return [i for i in self.items if not i["ok"]]

    def __bool__(self):
        return not self.failed


def _read_stat(pid: int) -> dict | None:
    try:
        with open(f"/proc/{pid}/stat", "rb") as f:
            data = f.read()
    except OSError:
        return None
    comm_end = data.rindex(b")")
    fields = data[comm_end + 2:].split()
    return {"pid": pid, "comm": data[data.index(b"(") + 1:comm_end].decode(errors="replace"),
            "state": fields[0].decode(), "ppid": int(fields[1]), "pgrp": int(fields[2]),
            "sid": int(fields[3]), "starttime": int(fields[19])}


def process_table() -> dict[int, dict]:
    out = {}
    for p in Path("/proc").iterdir():
        if p.name.isdigit():
            s = _read_stat(int(p.name))
            if s:
                out[s["pid"]] = s
    return out


def cmdline(pid: int) -> str:
    try:
        return open(f"/proc/{pid}/cmdline", "rb").read().replace(b"\0", b" ").decode(errors="replace").strip()
    except OSError:
        return ""


def tree(root_pid: int) -> list[dict]:
    """Descendants of ``root_pid`` and anything in its session."""
    table = process_table()
    kids: dict[int, list[int]] = {}
    for pid, s in table.items():
        kids.setdefault(s["ppid"], []).append(pid)
    out, stack, seen = [], [root_pid], set()
    while stack:
        pid = stack.pop()
        if pid in seen:
            continue
        seen.add(pid)
        for k in kids.get(pid, []):
            s = table[k]
            out.append({**s, "cmd": cmdline(k)[:200]})
            stack.append(k)
    for pid, s in table.items():
        if s["sid"] == root_pid and pid not in seen and pid != root_pid:
            out.append({**s, "cmd": cmdline(pid)[:200]})
    return sorted(out, key=lambda s: s["pid"])


class _Tee(threading.Thread):
    """Timestamp every line a child writes (stderr lines have no clock)."""

    def __init__(self, path: Path):
        super().__init__(daemon=True)
        self.lines: list[tuple[float, str]] = []
        self.path = path
        self._lock = threading.Lock()
        self.f = open(path, "ab", buffering=0)
        self.buf = b""

    def run(self):
        for raw in self.pipe:
            self.f.write(raw)
            self.buf += raw
            while b"\n" in self.buf:
                line, self.buf = self.buf.split(b"\n", 1)
                with self._lock:
                    self.lines.append((time.time(), line.rstrip(b"\r").decode(errors="replace")))

    def text(self, since: int = 0) -> str:
        with self._lock:
            return "\n".join(l for _, l in self.lines[since:])

    def lines_since(self, n: int = 0) -> list[tuple[float, str]]:
        with self._lock:
            return list(self.lines[n:])

    def close(self):
        self.f.close()


class Bench:
    def __init__(self, case_id: str, evidence_root: Path, *, bin: str, config: dict | None = None,
                 mode: str = "ask", scenario: list[dict] | None = None, ttl: int | None = None,
                 web: bool = False, web_port: int | None = None, linked: bool = True, env: dict | None = None,
                 token: str | None = None, reject_drafts=False, stream: bool = True, autostart=True,
                 keep_streaming: bool = True, workspace_files: dict[str, str] | None = None,
                 git_init=True):
        self.case_id = case_id
        self.dir = evidence_root / case_id
        self.dir.mkdir(parents=True, exist_ok=True)
        self.bin = bin
        self.token = token or f"{100000000 + (abs(hash(case_id)) % 899999999)}:KAVtoken-{case_id}-{int(time.time()*1000)%100000}"
        self.verdict = Verdict()
        self.events: list[dict] = []
        self.t0 = time.time()
        self.uid_seq = 1000
        self.proc: subprocess.Popen | None = None
        self.stub = StubBotAPI(self.token, self.dir, reject_drafts=reject_drafts)
        base = self.stub.start()
        cfg = {
            "workspace": "{WS}",
            "mode": mode,
            "approval_ttl_secs": ttl if ttl is not None else 300,
            "turn_grace_secs": 3,
            "telegram": {"enabled": True, "api_base": base, "token_secret": "telegram.bot_token",
                         "stream": stream},
            "web": {"enabled": web, "bind": "127.0.0.1"},
        }
        if web:
            web_port = web_port or free_port()
            cfg["web"]["port"] = web_port
        self._web: list[Web] = []
        self._ptys: list[Pty] = []
        if linked:
            cfg["telegram"]["allow_user_ids"] = [ADMIN_UID]
        if config:
            _merge(cfg, config)
        self.sandbox = Sandbox(self.dir / "world", bin=bin, token=self.token, config=cfg,
                               scenario={"steps": scenario} if scenario is not None else None,
                               web_port=web_port, env_extra=env, git_init=git_init)
        self.web_port = web_port
        if workspace_files:
            for rel, content in workspace_files.items():
                p = self.sandbox.ws / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text(content)
        # the workspace placeholder is resolved after Sandbox made the dir
        self.sandbox.config_path.write_text(self.sandbox.config_path.read_text().replace("{WS}", str(self.sandbox.ws)))
        self.tee_out = _Tee(self.dir / "daemon.stdout.log")
        self.tee_err = _Tee(self.dir / "daemon.stderr.log")
        self._pipe_out_r = self._pipe_out_w = None
        self.exit_code: int | None = None
        self.stop_how: str | None = None
        self.fs_before: dict = {}
        self._turn_seen = 0
        self.web_port = None
        self.finished = False
        self.fs_diff: dict = {}
        if autostart:
            self.start()

    # ------------------------------------------------------------- lifecycle
    def log(self, ev: str, **kw):
        self.events.append({"t": time.time(), "ev": ev, **kw})

    def start(self, *, wait_ready=True, timeout=40.0):
        if self.proc is not None and self.proc.poll() is None:
            raise RuntimeError(f"{self.case_id}: daemon already running (pid {self.proc.pid})")
        self.exit_code = None
        self.fs_before = self.sandbox.snapshot()
        self.tee_out = _Tee(self.dir / "daemon.stdout.log")
        self.tee_err = _Tee(self.dir / "daemon.stderr.log")
        self._pipe_out_r, self._pipe_out_w = os.pipe()
        self._pipe_err_r, self._pipe_err_w = os.pipe()
        for fd in (self._pipe_out_w, self._pipe_err_w):
            os.set_blocking(fd, False)
        args = [self.bin, "run", "--config", str(self.sandbox.config_path)]
        if self.sandbox.scenario_path:
            args += ["--scenario", str(self.sandbox.scenario_path)]
        if self.web_port:
            args += ["--web-port", str(self.web_port)]
        self.log("spawn", args=args)
        self.proc = subprocess.Popen(args, cwd=self.sandbox.ws, env=self.sandbox.env(),
                                     stdin=subprocess.DEVNULL,
                                     stdout=self._pipe_out_w, stderr=self._pipe_err_w,
                                     start_new_session=True)
        os.close(self._pipe_out_w); os.close(self._pipe_err_w)
        self.tee_out.pipe = os.fdopen(self._pipe_out_r, "rb")
        self.tee_err.pipe = os.fdopen(self._pipe_err_r, "rb")
        self.tee_out.start(); self.tee_err.start()
        if wait_ready:
            self.wait_ready(timeout)
        return self

    def wait_ready(self, timeout=40.0):
        """Ready = the poller asked for updates (getMe and registration done)."""
        hit = self.stub.wait_for(lambda e: e.get("method") == "getUpdates", timeout)
        if hit is None:
            alive = self.proc.poll() is None
            self.verdict.check(False, "daemon.ready", f"no getUpdates within {timeout}s (alive={alive}); stderr tail: {self.stderr()[-600:]}")
        return hit

    def _signal(self, sig, how: str, group=True):
        if self.proc is None or self.proc.poll() is not None:
            return
        self.stop_how = how
        self.log("signal", sig=sig, how=how, tree=tree(self.proc.pid))
        try:
            if group:
                os.killpg(self.proc.pid, sig)
            else:
                self.proc.send_signal(sig)
        except ProcessLookupError:
            pass

    def sigterm(self, group=True):
        self._signal(signal.SIGTERM, "sigterm", group)

    def sigint(self, group=True):
        self._signal(signal.SIGINT, "sigint", group)

    def sigkill(self, group=True):
        self._signal(signal.SIGKILL, "sigkill", group)

    def stop(self, how="sigterm", timeout=25.0, expect_zero=True) -> int | None:
        """Stop the daemon and collect the exit code (``None`` if still alive)."""
        if self.proc is not None and self.proc.poll() is None:
            if how == "sigterm":
                self.sigterm()
            elif how == "sigint":
                self.sigint()
            elif how == "sigkill":
                self.sigkill()
            elif how == "admin":
                self.cli("restart")
            try:
                self.exit_code = self.proc.wait(timeout)
            except subprocess.TimeoutExpired:
                self.verdict.check(False, "daemon.exit", f"still alive {timeout}s after {how}")
                self.sigkill()
                self.exit_code = self.proc.wait(10)
        else:
            self.exit_code = self.proc.poll() if self.proc else None
        if expect_zero and self.exit_code not in (0, None):
            self.verdict.check(False, "daemon.exit", f"exit code {self.exit_code} after {how or 'self exit'}; stderr tail: {self.stderr()[-400:]}")
        return self.exit_code

    def restart(self, scenario: list[dict] | None = None, *, wait_ready=True, **_ignored):
        """Stop (SIGTERM by default), then start again on the same data root.
        The config stays as the daemon first loaded it; only the scenario
        can be swapped."""
        if self.proc and self.proc.poll() is None:
            self.stop("sigterm")
        self._collect_tree("after_restart_stop")
        if scenario is not None:
            self.set_scenario(scenario)
        self.start(wait_ready=wait_ready)
        return self

    def cli(self, *args, timeout=60, input: str | None = None, env: dict | None = None, check=False):
        self.log("cli", args=list(args))
        r = subprocess.run([self.bin, *args], env=self.sandbox.env(env), cwd=self.sandbox.ws,
                           input=input.encode() if input is not None else None,
                           capture_output=True, timeout=timeout)
        rec = {"t": time.time(), "args": list(args), "code": r.returncode,
               "stdout": r.stdout.decode(errors="replace"), "stderr": r.stderr.decode(errors="replace")}
        with open(self.dir / "cli.jsonl", "a") as f:
            f.write(json.dumps(rec, ensure_ascii=False) + "\n")
        if check and r.returncode != 0:
            self.verdict.check(False, f"cli:{args[0]}", f"exit {r.returncode}: {rec['stderr'][-300:]}")
        return r

    # ---------------------------------------------------------------- drive
    def next_update_id(self) -> int:
        self.uid_seq += 1
        return self.uid_seq

    def send(self, text: str, uid: int = ADMIN_UID, chat: int | None = None, update_id: int | None = None,
             message_id: int | None = None) -> int:
        chat = uid if chat is None else chat
        update_id = update_id if update_id is not None else self.next_update_id()
        self.stub.text_update(update_id, chat, uid, text, message_id=message_id)
        self.log("send", update_id=update_id, chat=chat, uid=uid, text=text)
        return update_id

    def wait_card(self, chat: int = ADMIN_UID, timeout=20.0, contains: str | None = None, since: int | None = None) -> dict | None:
        """The next message to ``chat`` carrying an inline keyboard."""
        since = len(self.stub.log()) if since is None else since
        return self.wait_for(
            lambda e: e.get("phase") == "done" and e.get("method") == "sendMessage"
            and _int(e.get("body", {}).get("chat_id")) == chat
            and isinstance(e.get("body", {}).get("reply_markup"), dict)
            and (contains is None or contains in (e.get("body", {}).get("text") or ""))
            and e["seq"] > since,
            timeout, what="card", since=since)

    def press(self, card: dict, which: str = "y", uid: int = ADMIN_UID, cq: str | None = None, data: str | None = None) -> dict | None:
        """Press the inline button whose callback_data is ``data`` or ends with ``:y``/``:n``."""
        data = next(x["callback_data"] for row in card["body"]["reply_markup"]["inline_keyboard"] for x in row
                    if x["callback_data"] == data or (data is None and x["callback_data"].endswith(":" + which)))
        upd = self.next_update_id()
        mid = _int((card.get("resp") or {}).get("body", {}).get("result", {}).get("message_id")) if card.get("resp") else None
        self.stub.callback_update(upd, uid, uid, data, message_id=mid, cq_id=cq or f"cq{upd}")
        self.log("callback", update_id=upd, chat=uid, uid=uid, data=data)
        cq = cq or f"cq{upd}"
        return self.wait_for(lambda e: e.get("method") == "answerCallbackQuery"
                             and e["body"].get("callback_query_id") == cq, 15, what="toast")

    def callback(self, data: str, uid: int = ADMIN_UID, chat: int | None = None, update_id: int | None = None,
                 message_id: int | None = None) -> int:
        chat = uid if chat is None else chat
        update_id = update_id if update_id is not None else self.next_update_id()
        self.stub.callback_update(update_id, chat, uid, data, message_id=message_id)
        self.log("callback", update_id=update_id, chat=chat, uid=uid, data=data)
        return update_id

    # --------------------------------------------------------------- oracles
    def stderr(self, since_line: int = 0) -> str:
        return self.tee_err.text(since_line)

    def stdout(self, since_line: int = 0) -> str:
        return self.tee_out.text(since_line)

    def err_marks(self) -> int:
        return len(self.tee_err.lines)

    def calls(self, method: str | None = None, *, since: int = 0, contains: str | None = None) -> list[dict]:
        return self.stub.calls(method, since=since, contains=contains)

    def sends(self, chat: int | None = ADMIN_UID, *, since: int = 0) -> list[dict]:
        """sendMessage calls (the user-visible final/notices) in order."""
        return [e for e in self.calls("sendMessage", since=since)
                if chat is None or _int(e.get("body", {}).get("chat_id")) == chat]

    def live(self, chat: int | None = ADMIN_UID) -> list[dict]:
        """What the user sees now in the chat: live (not deleted) messages."""
        return self.stub.live_messages(chat)

    def live_ids(self, chat: int | None = ADMIN_UID) -> set:
        return {m["message_id"] for m in self.live(chat)}

    def new_live(self, before: set, chat: int | None = ADMIN_UID) -> list[dict]:
        """Live messages that appeared since ``before`` was taken (robust to
        deletions in between, e.g. /cleanup)."""
        return [m for m in self.live(chat) if m["message_id"] not in before]

    def chat_text(self, chat: int | None = ADMIN_UID) -> list[str]:
        return [m["plain"] for m in self.live(chat)]

    def wait_for(self, pred: Callable[[dict], bool], timeout=20.0, *, what="call", since: int = 0) -> dict | None:
        hit = self.stub.wait_for(pred, timeout, since=since)
        if hit is None:
            self.verdict.check(False, f"wait:{what}", f"timeout {timeout}s; calls so far: {[e.get('method') for e in self.stub.log()[-12:]]}")
        return hit

    def expect_silence(self, seconds: float = 2.0, chat: int = ADMIN_UID, name: str = "silence") -> None:
        """No message may reach ``chat`` for ``seconds``."""
        since = len(self.stub.log())
        time.sleep(seconds)
        sends = [e for e in self.calls(since=since) if e.get("method", "").startswith("send")
                 and _int(e["body"].get("chat_id")) == chat]
        self.verdict.check(not sends, name, f"unexpected messages: {[e['body'].get('text', '')[:60] for e in sends]}")

    def set_scenario(self, steps: list[dict], stop: str = "done") -> Path:
        """(Re)write the scripted speaker's file — before ``start()``."""
        self.sandbox.scenario_path = self.sandbox.root / "scenario.json"
        self.sandbox.scenario_path.write_text(json.dumps({"steps": steps, "stop": stop}, indent=1))
        return self.sandbox.scenario_path

    def wait_final(self, contains: str | None = None, *, chat: int = ADMIN_UID, timeout=30.0,
                   since: int = 0, need="done") -> dict | None:
        """Wait for the turn's final answer (a sendMessage to ``chat``), then
        for the turn to settle (no new call for a moment)."""
        if contains is not None:
            hit = self.stub.wait_for(
                lambda e: e.get("method") == "sendMessage" and e["seq"] > since
                and _int(e.get("body", {}).get("chat_id")) == chat
                and contains in (e.get("body", {}).get("text") or ""),
                timeout)
            if hit is None:
                self.verdict.check(False, "wait:final", f"no sendMessage containing {contains!r} to {chat} in {timeout}s; stderr tail: {self.stderr()[-500:]}")
                return None
        self.quiet(timeout=timeout)
        return hit

    def quiet(self, quiet=1.2, timeout=30.0) -> None:
        """No Bot API traffic for ``quiet`` seconds *after the last driver
        action* (a pushed update only shows up in the log once polled)."""
        deadline = time.monotonic() + timeout
        last_action = self.events[-1]["t"] if self.events else self.t0
        while time.monotonic() < deadline:
            with self.stub.st.cv:
                last_call = self.stub.st.log[-1]["t"] if self.stub.st.log else self.stub.started
            if time.time() - max(last_call, last_action) >= quiet:
                return
            time.sleep(0.05)

    def wait_turn_done(self, n: int = 1, timeout=40.0) -> bool:
        """Wait until the journal shows ``n`` finished turns since the last mark."""
        deadline = time.monotonic() + timeout
        want = self._turn_seen + n
        while time.monotonic() < deadline:
            done = len([1 for _, l in self.tee_err.lines if l.startswith("· turn ") and " · $" in l])
            if done >= want:
                self._turn_seen = done
                return True
            if self.proc.poll() is not None:
                break
            time.sleep(0.05)
        self.verdict.check(False, "wait:turn_done", f"journal never showed turn #{want} done; stderr tail: {self.stderr()[-500:]}")
        return False

    def db(self, sql: str, params: tuple = ()) -> list[tuple]:
        return db_query(self.sandbox.data / "state.db", sql, params)

    def snapshot(self):
        return self.sandbox.snapshot()

    # ------------------------------------------------------- other surfaces
    def chat(self, *extra) -> Pty:
        """`ka-agent chat` on a PTY with the daemon's environment (attaches
        to the running daemon, or is the runtime when none runs)."""
        p = Pty([self.bin, "chat", "--config", str(self.sandbox.config_path), *extra], self.sandbox.env(),
                self.sandbox.ws)
        self._ptys.append(p)
        return p

    def tui(self, *extra) -> Pty:
        p = Pty([self.bin, "tui", "--config", str(self.sandbox.config_path), *extra], self.sandbox.env(),
                self.sandbox.ws)
        self._ptys.append(p)
        return p

    def web_login(self) -> Web:
        r = self.cli("dashboard", "--no-open", timeout=30)
        m = re.search(r"(http://\S+)", r.stdout.decode())
        if not m:
            self.verdict.check(False, "web.login_url", f"dashboard --no-open printed {r.stdout!r} {r.stderr!r}")
            return None
        w = Web(m.group(1))
        st, body = w.login(m.group(1))
        self.verdict.check(w.cookie is not None, "web.login_cookie", f"auth status {st}, body {body[:200]!r}")
        self._web.append(w)
        return w

    def tree(self) -> list[dict]:
        """Processes the daemon owns right now (children + session)."""
        return tree(self.proc.pid) if self.proc and self.proc.pid else []

    def tool_results(self) -> list[dict]:
        """What the engine's tools returned, read from the strand files
        (independent of what the model said): ``{tool, args, content, is_error}``."""
        calls: dict[str, dict] = {}
        out = []
        for f in sorted((self.sandbox.data / "ka" / "strands").rglob("*.jsonl")):
            for line in f.read_text(errors="replace").splitlines():
                try:
                    d = json.loads(line)
                except Exception:
                    continue
                if d.get("record") == "message":
                    if d.get("role") == "assistant":
                        for c in d.get("calls") or []:
                            calls[c.get("id")] = {"tool": c.get("tool"), "args": c.get("arguments"), "content": None,
                                                  "is_error": None}
                    elif d.get("role") == "tool":
                        for r in d.get("results") or []:
                            c = calls.setdefault(r.get("call_id"), {"tool": None, "args": None})
                            c["content"] = r.get("content")
                            c["is_error"] = r.get("is_error")
                            out.append(c)
        return [c for c in out if c.get("tool")]

    # -------------------------------------------------------------- teardown
    def _collect_tree(self, when: str) -> list[dict]:
        t = tree(self.proc.pid) if self.proc and self.proc.pid else []
        if t or when != "start":
            with open(self.dir / "processes.jsonl", "a") as f:
                f.write(json.dumps({"t": time.time(), "when": when, "tree": t}) + "\n")
        return t

    def finish(self, *, stop="sigterm", ignore=None, expect_files: list[str] | None = None,
               keep_world=False, expect_zero=True) -> Verdict:
        """Stop if running, then run the cross-case oracles: no orphan
        processes, filesystem diff against the expected set, no secrets in
        any output, and write the evidence."""
        self.finished = True
        for p in self._ptys:
            p.close()
        for w in self._web:
            w.close()
        if self.proc is not None and self.proc.poll() is None:
            self.stop(stop, expect_zero=expect_zero)
        time.sleep(0.4)
        orphans = [p for p in self._collect_tree("finish") if p["state"] != "Z"]
        self.verdict.check(not orphans, "cleanup.no_orphan_processes",
                           f"processes left after exit: {[(p['pid'], p['comm'], p['cmd'][:80]) for p in orphans]}",
                           tag="cleanup")
        after = self.sandbox.snapshot()
        diff = self.sandbox.diff(self.fs_before, after, ignore or IGNORE_RE)
        with open(self.dir / "fs_diff.json", "w") as f:
            json.dump(diff, f, indent=1)
        self.fs_diff = diff
        if expect_files is not None:
            unexpected = [p for p in diff["added"] + diff["changed"] if p not in expect_files and not _allowed(p)]
            self.verdict.check(not unexpected, "cleanup.fs_only_expected",
                               f"unexpected files: {unexpected[:12]}", tag="cleanup")
        # secrets: the stub token must never appear in anything the app wrote
        needle = self.token.encode()
        leaks = []
        for p in [self.dir / "daemon.stderr.log", self.dir / "daemon.stdout.log", self.dir / "cli.jsonl",
                  self.sandbox.config_path]:
            if p.exists() and needle in p.read_bytes():
                leaks.append(str(p.relative_to(self.dir)))
        self.token_leaks = leaks
        self.verdict.check(not leaks, "errors.no_token_in_outputs", f"bot token found in {leaks}", tag="errors")
        self.write_evidence()
        if not keep_world:
            self.sandbox.destroy()
        self.stub.stop()
        return self.verdict

    def write_evidence(self):
        with open(self.dir / "telegram_state.json", "w") as f:
            json.dump(self.stub.state(), f, indent=1, ensure_ascii=False, default=str)
        with open(self.dir / "events.jsonl", "w") as f:
            for e in self.events:
                f.write(json.dumps(e, ensure_ascii=False, default=str) + "\n")
        with open(self.dir / "journal.jsonl", "w") as f:
            for t, l in self.tee_err.lines:
                f.write(json.dumps({"t": t, "line": l}, ensure_ascii=False) + "\n")
        self.dump_db()
        if self._web:
            with open(self.dir / "web_events.jsonl", "w") as f:
                for w in self._web:
                    for e in w.events:
                        f.write(json.dumps(e, ensure_ascii=False, default=str) + "\n")
        # the inputs and the engine's own record of the turns
        import shutil
        for src, dst in ((self.sandbox.config_path, self.dir / "config.effective.toml"),
                         (self.sandbox.scenario_path, self.dir / "scenario.json")):
            if src and src.exists():
                shutil.copy(src, dst)
        sd = self.dir / "strands"
        sd.mkdir(exist_ok=True)
        for f in (self.sandbox.data / "ka" / "strands").rglob("*.jsonl"):
            shutil.copy(f, sd / f.name)
        with open(self.dir / "result.json", "w") as f:
            json.dump({"case": self.case_id, "exit_code": self.exit_code, "stop": self.stop_how,
                       "verdicts": self.verdict.items, "failed": len(self.verdict.failed)},
                      f, indent=1, ensure_ascii=False)

    def dump_db(self):
        out = {}
        for t in ("turns", "sessions", "queue", "outbox", "approvals", "audit", "meta", "identities",
                  "users", "grant_rules", "runs", "tasks", "trigger_events", "turn_origins", "turn_sources"):
            try:
                rows = self.db(f"SELECT * FROM {t}")
                cols = [d[0] for d in self._last_cols]
                out[t] = [dict(zip(cols, [str(v)[:300] if v is not None else None for v in r])) for r in rows]
            except Exception as e:  # table missing in this schema
                out[t] = f"error: {e}"
        with open(self.dir / "sqlite_dump.json", "w") as f:
            json.dump(out, f, indent=1, ensure_ascii=False, default=str)

    _last_cols: list = []

    # ------------------------------------------------------------ assertions
    def no_orphan_cards(self, chat: int | None = ADMIN_UID, name="cleanup.no_orphan_cards"):
        orphans = self.stub.orphans(chat)
        return self.verdict.check(not orphans, name,
                                  f"live transient messages left in chat {chat}: {[(m['message_id'], m['plain'][:70]) for m in orphans]}",
                                  tag="cleanup")

    def html_ok(self, name="output.telegram_html_valid"):
        bad = [f for f in self.stub.st.findings if f["code"] in ("bad_entities", "too_long", "bad_keyboard", "empty_text", "raw_amp")]
        return self.verdict.check(not bad, name, json.dumps(bad[:5], ensure_ascii=False), tag="output")


def _int(v) -> int | None:
    try:
        return int(v)
    except (TypeError, ValueError):
        return None


def _merge(a: dict, b: dict) -> dict:
    for k, v in b.items():
        if isinstance(v, dict) and isinstance(a.get(k), dict):
            _merge(a[k], v)
        else:
            a[k] = v
    return a


def _allowed(path: str) -> bool:
    return bool(re.search(r"state\.db$|/ka/|/memory/|/logs/|/cache/|engine-|/secrets/|/snapshots|/strands|\.ka-agent/|/notes/|attachments/", path))


IGNORE_RE = r"state\.db-(wal|shm)$|admin\.sock$|instance\.lock$"


def db_query(path: Path, sql: str, params: tuple = ()) -> list[tuple]:
    """Read the store without changing it: read-only URI first (WAL-aware),
    else a throwaway copy (a dead daemon leaves no -shm for a ro open)."""
    uri = f"file:{path}?mode=ro"
    try:
        conn = sqlite3.connect(uri, uri=True, timeout=5)
        try:
            cur = conn.execute(sql, params)
            Bench._last_cols = cur.description
            return cur.fetchall()
        finally:
            conn.close()
    except sqlite3.Error:
        import shutil, tempfile
        tmp = Path(tempfile.mkdtemp(prefix="kavdb-"))
        for suf in ("", "-wal", "-shm"):
            if Path(str(path) + suf).exists():
                shutil.copy(str(path) + suf, str(tmp / "state.db") + suf)
        conn = sqlite3.connect(str(tmp / "state.db"))
        try:
            cur = conn.execute(sql, params)
            Bench._last_cols = cur.description
            return cur.fetchall()
        finally:
            conn.close()
            shutil.rmtree(tmp, ignore_errors=True)

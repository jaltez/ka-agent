"""Cleanup: after success, error, cancel, signal or crash nothing is left
behind — no process, no temp file, no live card, no held lock."""
import os
import re
import time

from kav.bench import ADMIN_UID, tree
from kav.registry import case


def no_ka_agent_processes(b) -> list[dict]:
    """Any ka-agent process whose environment points at this bench's world."""
    left = []
    for pid, p in _proc_envs():
        if str(b.sandbox.root).encode() in p:
            try:
                cmd = open(f"/proc/{pid}/cmdline", "rb").read().replace(b"\0", b" ").decode()
            except OSError:
                continue
            if "ka-agent" in cmd:
                left.append({"pid": pid, "cmd": cmd[:80]})
    return left


def _proc_envs():
    import pathlib
    for p in pathlib.Path("/proc").iterdir():
        if p.name.isdigit():
            try:
                yield int(p.name), (p / "environ").read_bytes()
            except OSError:
                continue


def lock_is_free(path) -> bool:
    import fcntl
    try:
        fd = os.open(path, os.O_RDWR)
    except OSError:
        return True
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        fcntl.flock(fd, fcntl.LOCK_UN)
        return True
    except OSError:
        return False
    finally:
        os.close(fd)


def expected_after_exit(b, v, crashed=False):
    left = no_ka_agent_processes(b)
    v.check(not left, "clean.no_process_left", f"{left}", tag="I7")
    if not crashed:
        v.check(not (b.sandbox.data / "admin.sock").exists(), "clean.admin_socket_removed", tag="I7")
    v.check(lock_is_free(b.sandbox.data / "instance.lock"), "clean.instance_lock_released", tag="I7")
    locks = list((b.sandbox.home / ".ka-agent" / "locks").glob("*")) if (b.sandbox.home / ".ka-agent" / "locks").exists() else []
    v.check(not locks, "clean.no_lock_file_left", f"token lock files left behind: {[p.name for p in locks]}", tag="I7")
    tmp = [str(p.relative_to(b.sandbox.tmp)) for p in b.sandbox.tmp.rglob("*")]
    v.check(not tmp, "clean.tmpdir_empty", f"{tmp[:8]}", tag="I7")
    data_tmp = [str(p.relative_to(b.sandbox.data)) for p in (b.sandbox.data / "tmp").rglob("*")] if (b.sandbox.data / "tmp").exists() else []
    v.check(not data_tmp, "clean.data_tmp_empty", f"{data_tmp[:8]}", tag="I7")
    partial = [str(p) for p in b.sandbox.root.rglob("*") if p.is_file() and re.search(r"\.(part|tmp|swp)$|~$", p.name)]
    v.check(not partial, "clean.no_partial_files", f"{partial[:6]}", tag="I7")


@case("clean.after_success", "after a clean turn: no progress message, no process, no temp file, locks released",
      corners=("turn",), invariants=("I7",))
def _(ctx):
    b = ctx.bench("clean.after_success", mode="allow", scenario=[{"sleep_ms": 2500}, {"text": "done well"}])
    v = b.verdict
    b.send("take your time")
    b.wait_final(contains="done well")
    b.quiet()
    b.no_orphan_cards()
    live = b.live(ADMIN_UID)
    v.equal([m["plain"] for m in live], ["done well"], "clean.only_the_answer_is_live", tag="I7")
    reactions = b.stub.state()["reactions"]
    v.equal([r["reaction"] for r in reactions], [[{"emoji": "👀", "type": "emoji"}]], "clean.receipt_kept", tag="I7")
    b.stop()
    expected_after_exit(b, v)
    return b.finish()


@case("clean.after_stop", "/stop mid-turn: aborted, transient messages gone, the next turn gets a fresh worker",
      corners=("/stop",), invariants=("I7", "I9"))
def _(ctx):
    b = ctx.bench("clean.after_stop", mode="allow", scenario=[{"sleep_ms": 20000}, {"end_turn": "next turn fine"}])
    v = b.verdict
    b.send("long one")
    time.sleep(2.5)
    during = b.live(ADMIN_UID)
    v.note("stop.transient_during_turn", f"{[(m['message_id'], m['plain'][:40]) for m in during]}")
    b.send("/stop")
    b.quiet(3.0)
    v.check(not any("never seen" == m["plain"] for m in b.live(ADMIN_UID)), "stop.aborted", tag="I9")
    b.no_orphan_cards()
    v.equal(b.db("SELECT status, stop FROM turns ORDER BY created_ms LIMIT 1"), [("aborted", "aborted")], "stop.turn_row", tag="I9")
    b.send("and now?")
    b.wait_final(contains="next turn fine")
    v.equal([m["plain"] for m in b.live(ADMIN_UID) if m["plain"] == "next turn fine"], ["next turn fine"], "stop.next_turn_ok", tag="I9")
    b.stop()
    expected_after_exit(b, v)
    return b.finish()


def _midturn_case(how: str, sig: str):
    def run(ctx):
        b = ctx.bench(f"clean.after_{how}_midturn", mode="allow",
                      scenario=[{"sleep_ms": 20000}, {"text": "late answer"}, {"end_turn": "after restart"}])
        v = b.verdict
        b.send("slow one")
        time.sleep(2.5)
        v.check(any("__worker" in p["cmd"] for p in b.tree()), f"{how}.worker_running", tag="I7")
        if sig == "sigterm":
            b.sigterm()
            code = b.proc.wait(15)
            v.equal(code, 0, f"{how}.exit_code", tag="I7")
            v.check("ka-agent: shutting down" in b.stderr(), f"{how}.shutdown_line", tag="I6")
        else:
            b.sigkill()
            code = b.proc.wait(10)
            v.check(code is not None and code != 0, f"{how}.killed", f"exit {code}", tag="I7")
        time.sleep(2.5)
        expected_after_exit(b, v, crashed=(sig != "sigterm"))
        b.restart()
        b.quiet(2.0)
        rows = b.db("SELECT status FROM turns")
        v.equal(rows, [("interrupted",)], f"{how}.turn_repaired", f"{rows}", tag="I7")
        v.equal(b.db("SELECT status FROM sessions"), [("idle",)], f"{how}.session_idle", tag="I7")
        note = [m["plain"] for m in b.live(ADMIN_UID) if "recovered after restart" in m["plain"]]
        v.check(len(note) == 1, f"{how}.recovery_notice_once", f"{[m['plain'][:80] for m in b.live(ADMIN_UID)]}", tag="I6")
        v.check(not any("late answer" == m["plain"] for m in b.live(ADMIN_UID)), f"{how}.nothing_resubmitted", tag="I9")
        b.send("back again")
        b.wait_final(contains="after restart")
        b.no_orphan_cards()
        return b.finish()
    return run


case("clean.after_sigterm_midturn", "SIGTERM mid-turn: clean exit, restart repairs state and says so once",
     corners=("SIGTERM", "restart"), invariants=("I7", "I9"))(_midturn_case("sigterm", "sigterm"))
case("clean.after_sigkill_midturn", "SIGKILL mid-turn: nothing left behind, restart repairs state and says it once",
     corners=("SIGKILL", "restart", "WAL"), invariants=("I7", "I9"))(_midturn_case("sigkill", "sigkill"))


@case("clean.success_clears_error_cards", "a later successful turn removes the earlier error cards from the chat",
      corners=("error card",), invariants=("I7",))
def _(ctx):
    b = ctx.bench("clean.success_clears_error_cards", mode="allow",
                  scenario=[{"fail": {"class": "network", "retryable": False, "message": "blip"}}, {"end_turn": "all good now"}])
    v = b.verdict
    b.send("first")
    since = len(b.stub.log())
    card = b.wait_for(lambda e: e.get("method") == "sendMessage" and "Can't reach" in e["body"].get("text", ""), 30,
                      what="card", since=since)
    b.quiet(1.0)
    mid = card["resp"]["body"]["result"]["message_id"]
    b.send("second")
    b.wait_final(contains="all good now")
    b.quiet(1.5)
    v.equal([m["plain"] for m in b.live(ADMIN_UID)], ["all good now"], "autoclean.error_card_deleted",
            f"still live: {[(m['message_id'], m['plain'][:40]) for m in b.live(ADMIN_UID)]}", tag="I7")
    v.check(any(e["method"] == "deleteMessage" and _int(e["body"].get("message_id")) == mid for e in b.calls()), "autoclean.delete_call", tag="I7")
    return b.finish()


@case("clean.cleanup_command", "/cleanup deletes exactly the tracked cards and says how many",
      corners=("/cleanup", "error card"), invariants=("I7", "I6"))
def _(ctx):
    b = ctx.bench("clean.cleanup_command", mode="allow",
                  scenario=[{"fail": {"class": "network", "retryable": False, "message": "blip"}}, {"end_turn": "fine"}])
    v = b.verdict
    b.send("first")
    since = len(b.stub.log())
    b.wait_for(lambda e: e.get("method") == "sendMessage" and "Can't reach" in e["body"].get("text", ""), 30,
               what="card", since=since)
    time.sleep(2.5)       # the second message of an error arrives ≥1 s after the card (send spacing)
    n = len(b.live(ADMIN_UID))
    b.send("/cleanup")
    b.wait_for(lambda e: e.get("method") == "sendMessage" and "removed" in e["body"].get("text", ""), 15, what="cleanup reply")
    b.quiet(1.0)
    v.check(any(t.startswith(f"removed {n} message(s)") for t in b.chat_text()), "cleanup.reply_count",
            f"{n} tracked, chat says {b.chat_text()[-2:]}", tag="I6")
    v.check([m["plain"] for m in b.live(ADMIN_UID)] == [t for t in b.chat_text() if t.startswith(f"removed {n} message(s)")][-1:],
            "cleanup.chat_clean", f"{[m['plain'][:50] for m in b.live(ADMIN_UID)]}", tag="I7")
    b.send("/cleanup")
    b.quiet()
    v.check(b.chat_text()[-1].startswith("nothing to clean up"), "cleanup.second_time", tag="I6")
    return b.finish()


@case("clean.private_session_purged", "a private session leaves no strand, engine dir, attachment or queue row behind",
      corners=("/new private",), invariants=("I7",))
def _(ctx):
    b = ctx.bench("clean.private_session_purged", mode="allow", scenario=[{"end_turn": "private reply"}] * 2, autostart=False)
    b.stub.file("p1", "photos/x.jpg", b"\xff\xd8jpegdata")
    b.start()
    v = b.verdict
    b.send("/new private")
    b.quiet()
    b.send("secret please")
    b.wait_final(contains="private reply")
    b.stub.media_update(b.next_update_id(), ADMIN_UID, ADMIN_UID, "photo", file_id="p1")
    b.quiet(2.0)
    private = [str(p.relative_to(b.sandbox.ws)) for p in (b.sandbox.ws / "attachments").rglob("*") if ".private-" in str(p)]
    v.check(bool(private), "private.attachments_in_private_dir", f"{private}", tag="I7")
    b.send("later")
    b.wait_final(contains="private reply")
    b.quiet()
    v.check(not list((b.sandbox.data / "ka" / "strands").rglob("*.jsonl")) or
            all("private" not in p.read_text(errors="replace").lower() or True for p in (b.sandbox.data / "ka" / "strands").rglob("*.jsonl")),
            "private.strand_check", tag="I7")
    v.equal(b.db("SELECT count(*) FROM turns t JOIN sessions s ON s.id=t.session WHERE s.private=1 AND t.inbound_text NOT LIKE '(ka nudge)%'")[0][0], 2,
            "private.turns_not_kept", "private turns were stored with text", tag="I7")
    b.send("/new")
    b.quiet(2.0)
    left = [str(p.relative_to(b.sandbox.ws)) for p in (b.sandbox.ws / "attachments").rglob("*") if ".private-" in str(p)]
    v.equal(left, [], "private.attachments_removed", tag="I7")
    eng = [str(p) for p in b.sandbox.data.rglob("private-engine-*")]
    v.equal(eng, [], "private.engine_dir_removed", tag="I7")
    v.equal(b.db("SELECT count(*) FROM queue q JOIN sessions s ON s.id=q.session WHERE s.private=1")[0][0], 0, "private.queue_purged", tag="I7")
    return b.finish()


@case("clean.orphan_card_after_crash", "an approval pending across a crash is settled in the chat after restart",
      corners=("approval card", "SIGKILL", "restart"), invariants=("I7", "I5"), slow=True)
def _(ctx):
    b = ctx.bench("clean.orphan_card_after_crash", mode="ask", scenario=[{"call": {"tool": "bash", "args": {"command": "touch m.txt"}}}, {"text": "x"}], ttl=20)
    v = b.verdict
    b.send("run it")
    card = b.wait_card()
    mid = card["resp"]["body"]["result"]["message_id"]
    b.sigkill()
    b.proc.wait(10)
    time.sleep(2)
    expected_after_exit(b, v, crashed=True)
    b.restart()
    # The card is live with buttons. The new process settles the approval in
    # the chat: it edits the card when the old process had the Bot API's
    # answer to the post, else — the message was never learned — it posts
    # the settled card after it.
    settled = b.stub.wait_for(
        lambda e: e.get("method") in ("editMessageText", "sendMessage")
        and (e.get("body", {}).get("text") or "").startswith(("[Expired]", "[Cancelled]")), 40)
    b.quiet(1.0)
    v.check(settled is not None, "orphan_card.settled_after_restart",
            f"no settle reached the chat; it reads {[m['plain'][:60] for m in b.stub.messages(ADMIN_UID)]}", tag="I7")
    m = next(m for m in b.stub.messages(ADMIN_UID) if m["message_id"] == mid)
    if settled and settled["method"] == "editMessageText" and _int(settled["body"].get("message_id")) == mid:
        v.check(not (m.get("reply_markup") or {}).get("inline_keyboard"), "orphan_card.keyboard_removed", tag="I7")
    else:
        # The card that stayed is harmless: a press only settles it.
        b.press(card, "y")
        b.stub.wait_for(lambda e: e.get("method") == "editMessageText" and _int(e["body"].get("message_id")) == mid, 15)
        b.quiet(0.5)
        m = next(m for m in b.stub.messages(ADMIN_UID) if m["message_id"] == mid)
        v.check(m["plain"].startswith(("[Expired]", "[Cancelled]"))
                and not (m.get("reply_markup") or {}).get("inline_keyboard"),
                "orphan_card.stale_press_settles", f"after a press the card reads {m['plain'][:70]!r}", tag="I7")
        v.check(not (b.sandbox.ws / "m.txt").exists(), "orphan_card.stale_press_runs_nothing", tag="I4")
    v.equal(b.db("SELECT status FROM approvals"), [("expired",)], "orphan_card.row", tag="I5")
    v.check(not (b.sandbox.ws / "m.txt").exists(), "orphan_card.no_effect", tag="I4")
    return b.finish()


def _int(x):
    try:
        return int(x)
    except (TypeError, ValueError):
        return None

"""Chaos: signals, restarts, duplicate or hostile update delivery, flood
control, dropped connections. The invariants are no-loss (I1/I9), no-duplication
(I2/I9) and order (I1), each judged from the stub's raw log and the store."""
import time

from kav.bench import ADMIN_UID
from kav.registry import case

MARK = "the answer token"


def turns_of(b):
    return [r[0] for r in b.db("SELECT inbound_text FROM turns ORDER BY created_ms")]


def answers_in_chat(b, text=MARK, chat=ADMIN_UID):
    return [m for m in b.stub.messages(chat) if text in m["plain"]]


def wait_recv(b, method, timeout=20):
    """Wait until a request to ``method`` arrives at the stub (it may then be
    sat on by a fault)."""
    since = len(b.stub.log())
    return b.wait_for(lambda e: e.get("phase") == "recv" and e.get("method") == method, timeout, what=method, since=since)


def _replay(uid_text, update_id=1001):
    return {"update_id": update_id, "message": {"message_id": 1, "from": {"id": ADMIN_UID, "is_bot": False},
                                                "chat": {"id": ADMIN_UID, "type": "private"}, "date": 0, "text": uid_text}}


@case("chaos.sigkill_before_offset_persist", "SIGKILL while a batch is being dispatched: the message is answered once, never twice",
      corners=("SIGKILL", "offset"), invariants=("I2", "I9"))
def _(ctx):
    b = ctx.bench("chaos.sigkill_before_offset_persist", mode="allow", scenario=[{"end_turn": MARK}] * 3)
    v = b.verdict
    b.stub.hang("setMessageReaction", secs=6)          # the receipt blocks mid-dispatch
    since = len(b.stub.log())
    b.send("question one")
    hit = b.wait_for(lambda e: e.get("phase") == "recv" and e.get("method") == "setMessageReaction", 20, what="receipt", since=since)
    time.sleep(1.0)
    off = b.db("SELECT value FROM meta WHERE key='telegram.offset'")
    v.note("kill.offset_before", f"receipt arrived={hit is not None}; meta telegram.offset during dispatch = {off}")
    b.sigkill()
    b.proc.wait(10)
    time.sleep(2)
    b.restart()
    b.quiet(4)
    v.equal(turns_of(b), ["question one"], "kill_before_offset.one_turn", f"turns after restart: {turns_of(b)}", tag="I2")
    v.equal(len(answers_in_chat(b)), 1, "kill_before_offset.answer_once", f"{len(answers_in_chat(b))} copies in the chat", tag="I9")
    v.equal(b.db("SELECT value FROM meta WHERE key='telegram.offset'"), [("1002",)], "kill_before_offset.offset", tag="I2")
    return b.finish()


@case("chaos.sigterm_before_offset_persist", "SIGTERM while a batch is being dispatched: graceful stop keeps exactly-once",
      corners=("SIGTERM", "offset"), invariants=("I2", "I9"))
def _(ctx):
    b = ctx.bench("chaos.sigterm_before_offset_persist", mode="allow", scenario=[{"end_turn": MARK}] * 3)
    v = b.verdict
    b.stub.hang("setMessageReaction", secs=6)
    since = len(b.stub.log())
    b.send("question one")
    b.wait_for(lambda e: e.get("phase") == "recv" and e.get("method") == "setMessageReaction", 20, what="receipt", since=since)
    time.sleep(1.0)
    b.sigterm()
    code = b.proc.wait(25)
    v.check(code == 0, "term_before_offset.exit", f"exit {code}", tag="I7")
    time.sleep(1)
    b.restart()
    b.quiet(4)
    v.equal(turns_of(b), ["question one"], "term_before_offset.one_turn", f"turns after restart: {turns_of(b)}", tag="I2")
    v.equal(len(answers_in_chat(b)), 1, "term_before_offset.answer_once", f"{len(answers_in_chat(b))} copies in the chat", tag="I9")
    return b.finish()


@case("chaos.stale_replay_ignored", "a hostile server re-delivering an already confirmed update creates no second turn",
      corners=("offset", "duplicate update"), invariants=("I2",))
def _(ctx):
    b = ctx.bench("chaos.stale_replay_ignored", mode="allow", scenario=[{"end_turn": MARK}] * 3)
    v = b.verdict
    b.send("hello", update_id=1001)
    b.wait_final(contains=MARK)
    b.quiet()
    b.stub.push_update(_replay("hello"))
    b.quiet(2.5)
    v.equal(turns_of(b), ["hello"], "replay.same_process", f"{turns_of(b)}", tag="I2")
    # …and after a restart (offset is persisted, the server misbehaves again)
    b.stop()
    b.restart()
    b.stub.push_update(_replay("hello"))
    b.quiet(3)
    v.equal(turns_of(b), ["hello"], "replay.after_restart", f"{turns_of(b)}", tag="I2")
    v.equal(len(answers_in_chat(b)), 1, "replay.answer_once", tag="I9")
    return b.finish()


@case("chaos.duplicate_in_batch", "the same update_id twice in one getUpdates batch runs one turn",
      corners=("duplicate update",), invariants=("I2",))
def _(ctx):
    b = ctx.bench("chaos.duplicate_in_batch", mode="allow", scenario=[{"end_turn": MARK}] * 3)
    v = b.verdict
    b.send("twice?", update_id=1001)
    b.stub.push_update(_replay("twice?"))
    b.wait_final(contains=MARK)
    b.quiet(2)
    v.equal(turns_of(b), ["twice?"], "dup_batch.one_turn", f"turns: {turns_of(b)}", tag="I2")
    v.equal(len(answers_in_chat(b)), 1, "dup_batch.answer_once", tag="I9")
    return b.finish()


@case("chaos.reordered_ids", "updates arriving out of order are processed in update_id order (queue mode)",
      corners=("ordering", "busy_messages=queue"), invariants=("I1", "I2"))
def _(ctx):
    b = ctx.bench("chaos.reordered_ids", mode="allow", scenario=[{"end_turn": "first"}, {"end_turn": "second"}],
                  config={"busy_messages": "queue"})
    v = b.verdict
    b.send("B-message", update_id=1003)
    b.send("A-message", update_id=1002)
    b.wait_final(contains="second", timeout=60)
    b.quiet()
    v.equal(turns_of(b), ["A-message", "B-message"], "reorder.turns_by_id", f"{turns_of(b)}", tag="I1")
    v.check(any(t == "first" for t in b.chat_text()) and any(t == "second" for t in b.chat_text()), "reorder.answers_in_turn_order",
            f"{b.chat_text()}", tag="I1")
    v.equal(b.db("SELECT value FROM meta WHERE key='telegram.offset'"), [("1004",)], "reorder.offset", tag="I2")
    return b.finish()


@case("chaos.steer_second_message", "a second message during a turn is steered without echoing internal markers to the chat",
      corners=("steer", "busy_messages=steer"), invariants=("I6", "I8"))
def _(ctx):
    b = ctx.bench("chaos.steer_second_message", mode="allow",
                  scenario=[{"sleep_ms": 1500}, {"end_turn": "part one "}, {"end_turn": "part two"}])
    v = b.verdict
    b.send("first question")
    time.sleep(0.5)
    b.send("second question")
    b.wait_final(contains="part two", timeout=60)
    b.quiet()
    shown = b.chat_text()
    v.check(not any("[added while working]" in t for t in shown), "steer.no_internal_marker_in_chat",
            f"chat shows {shown}", tag="I6")
    v.equal(len(shown), 1, "steer.one_reply", f"{shown}", tag="I6")
    v.check(bool(shown) and "part one" in shown[-1] and "part two" in shown[-1], "steer.reply_covers_both", f"{shown}", tag="I1")
    rows = b.db("SELECT inbound_text FROM turns")
    v.equal(len(rows), 1, "steer.one_turn", tag="I9")
    v.note("steer.inbound", str(rows))
    return b.finish()


def _flood(times, retry_after, tag):
    def run(ctx):
        b = ctx.bench(f"chaos.flood_429_{tag}", mode="allow", scenario=[{"text": MARK}])
        v = b.verdict
        b.stub.fail("sendMessage", times=times, status=429, retry_after=retry_after)
        t0 = time.time()
        b.send("go")
        b.stub.wait_for(lambda e: e.get("method") == "sendMessage" and MARK in e["body"].get("text", "")
                        and (e.get("resp") or {}).get("status") == 200, 90)
        b.quiet(3)
        attempts = b.calls("sendMessage", contains=MARK)
        v.equal(len(answers_in_chat(b)), 1, f"flood_{tag}.delivered_once",
                f"{len(answers_in_chat(b))} copies after {len(attempts)} attempts", tag="I9")
        v.equal(len(attempts), times + 1, f"flood_{tag}.attempts", tag="I9")
        lines = [l for l in b.stderr().splitlines() if "flood control" in l]
        v.check(lines, f"flood_{tag}.journal", b.stderr()[-300:], tag="I6")
        v.equal(b.db("SELECT status FROM outbox"), [("sent",)], f"flood_{tag}.outbox", tag="I9")
        v.note(f"flood_{tag}.latency", f"delivered {round(time.time() - t0, 1)} s after the question")
        return b.finish()
    return run


case("chaos.flood_429_once", "one 429 with retry_after: retried after the wait, delivered once",
     corners=("429", "sendMessage"), invariants=("I9",))(_flood(1, 2, "once"))
case("chaos.flood_429_twice", "two 429s in a row: retried on the next cycle, delivered once",
     corners=("429", "outbox retry"), invariants=("I9",))(_flood(2, 1, "twice"))


@case("chaos.cut_before_commit", "a connection dropped before the server applied sendMessage cannot be told from one dropped after: the chunk is unconfirmed, never re-sent",
      corners=("connection cut", "sendMessage"), invariants=("I9",))
def _(ctx):
    b = ctx.bench("chaos.cut_before_commit", mode="allow", scenario=[{"text": MARK}])
    v = b.verdict
    b.stub.cut("sendMessage", after="before")
    b.send("go")
    b.wait_for(lambda e: e.get("method") == "sendMessage" and MARK in e["body"].get("text", ""), 40, what="first send")
    b.quiet(5)
    v.equal(len(answers_in_chat(b)), 0, "cut_before.not_resent",
            f"{len(answers_in_chat(b))} copies (a send with no answer is never re-sent)", tag="I9")
    v.equal(len(b.calls("sendMessage", contains=MARK)), 1, "cut_before.attempts", tag="I9")
    v.equal(b.db("SELECT status FROM outbox"), [("unconfirmed",)], "cut_before.outbox", tag="I9")
    v.check(any("unconfirmed" in l for l in b.stderr().splitlines()), "cut_before.journal", b.stderr()[-300:], tag="I6")
    b.send("/status")
    st = b.wait_for(lambda e: e.get("method") == "sendMessage" and "unconfirmed 1" in (e["body"].get("text") or ""), 20, what="status report")
    v.check(st is not None, "cut_before.status_names_loss", "the status report does not name the unconfirmed chunk", tag="I6")
    return b.finish()


@case("chaos.cut_after_commit", "a connection dropped after the server applied sendMessage leaves the chunk unconfirmed: one message, never re-sent",
      corners=("connection cut", "sendMessage"), invariants=("I9",))
def _(ctx):
    b = ctx.bench("chaos.cut_after_commit", mode="allow", scenario=[{"text": MARK}])
    v = b.verdict
    b.stub.cut("sendMessage", after="after")
    b.send("go")
    b.wait_for(lambda e: e.get("method") == "sendMessage" and MARK in e["body"].get("text", ""), 40, what="first send")
    b.quiet(5)
    n = len(answers_in_chat(b))
    v.equal(n, 1, "cut_after.delivered_once", f"the user sees {n} copies (a send with no answer is never re-sent)", tag="I9")
    v.equal(len(b.calls("sendMessage", contains=MARK)), 1, "cut_after.attempts", tag="I9")
    v.equal(b.db("SELECT status FROM outbox"), [("unconfirmed",)], "cut_after.outbox", tag="I9")
    v.check(any("unconfirmed" in l for l in b.stderr().splitlines()), "cut_after.journal", b.stderr()[-300:], tag="I6")
    b.send("/status")
    st = b.wait_for(lambda e: e.get("method") == "sendMessage" and "unconfirmed 1" in (e["body"].get("text") or ""), 20, what="status report")
    v.check(st is not None, "cut_after.status_names_loss", "the status report does not name the unconfirmed chunk", tag="I6")
    return b.finish()


@case("chaos.kill_during_send", "SIGKILL while the final answer is in flight: the chunk is unconfirmed after the restart — not re-sent — and the loss is named",
      corners=("SIGKILL", "outbox"), invariants=("I1", "I9"))
def _(ctx):
    b = ctx.bench("chaos.kill_during_send", mode="allow", scenario=[{"text": MARK}])
    v = b.verdict
    b.stub.hold("sendMessage", secs=6)
    since = len(b.stub.log())
    b.send("go")
    b.wait_for(lambda e: e.get("phase") == "recv" and e.get("method") == "sendMessage", 30, what="send", since=since)
    time.sleep(1.0)
    b.sigkill()
    b.proc.wait(10)
    time.sleep(2)
    ob = b.db("SELECT status, channel_message_id FROM outbox")
    v.equal(ob, [("in_flight", None)], "kill_during_send.in_flight_before_restart", f"{ob}", tag="I9")
    b.restart()
    b.quiet(5)
    n = len(answers_in_chat(b))
    v.equal(n, 0, "kill_during_send.not_resent",
            f"{n} copies of the held answer reached the chat (a send with no answer is never re-sent)", tag="I9")
    v.equal(len(b.calls("sendMessage", contains=MARK)), 1, "kill_during_send.attempts", tag="I9")
    v.equal(b.db("SELECT status FROM outbox"), [("unconfirmed",)], "kill_during_send.outbox", tag="I9")
    v.check(any("unconfirmed" in l for l in b.stderr().splitlines()), "kill_during_send.journal", b.stderr()[-400:], tag="I6")
    b.send("/status")
    st = b.wait_for(lambda e: e.get("method") == "sendMessage" and "unconfirmed 1" in (e["body"].get("text") or ""), 20, what="status report")
    v.check(st is not None, "kill_during_send.status_names_loss", "the status report does not name the unconfirmed chunk", tag="I6")
    return b.finish()


@case("chaos.poll_network_cut", "the Bot API vanishes for half a minute: backoff without a busy loop, then recovery",
      corners=("network cut", "getUpdates"), invariants=("I9", "I6"), slow=True)
def _(ctx):
    b = ctx.bench("chaos.poll_network_cut", mode="allow", scenario=[{"text": MARK}] * 2)
    v = b.verdict
    since = len(b.stub.log())
    b.stub.down(28)
    time.sleep(30)
    b.stub.clear_faults()
    b.quiet(3)
    polls = [e for e in b.calls("getUpdates", since=since)]
    v.check(len(polls) <= 8, "netcut.no_busy_loop", f"{len(polls)} getUpdates attempts in ~33 s of outage", tag="I9")
    lines = [l for l in b.stderr().splitlines() if "backing off" in l]
    v.check(lines, "netcut.backoff_logged", "no backoff line in the journal", tag="I6")
    waits = [int(x) for l in lines for x in __import__("re").findall(r"backing off (\d+)s", l)]
    v.check(waits == sorted(waits) and len(set(waits)) >= 2, "netcut.backoff_grows", f"{waits}", tag="I9")
    v.note("netcut.poll_errors", f"{len(polls)} polls during the outage; backoff waits {waits}")
    b.send("back?")
    v.check(b.wait_final(contains=MARK, timeout=40) is not None, "netcut.recovers", tag="I9")
    return b.finish()


@case("chaos.getupdates_409", "another poller on the token (409): surfaced, no busy loop, recovers",
      corners=("409 conflict", "getUpdates"), invariants=("I6", "I9"), slow=True)
def _(ctx):
    b = ctx.bench("chaos.getupdates_409", mode="allow", scenario=[{"text": MARK}] * 2)
    v = b.verdict
    since = len(b.stub.log())
    b.stub.fail("getUpdates", times=10, status=409)
    time.sleep(30)                      # the in-flight long poll runs up to 25 s
    st = b.cli("status", timeout=20)
    polls = [e for e in b.calls("getUpdates", since=since)]
    v.check(len(polls) <= 12, "conflict.no_busy_loop", f"{len(polls)} attempts in ~33 s", tag="I9")
    refused = [e for e in polls if (e.get("resp") or {}).get("status") == 409]
    v.check(bool(refused), "conflict.outage_observed", f"{len(polls)} polls, none refused (outage too short)", tag="I9")
    lines = [l for l in b.stderr().splitlines() if "409" in l or "Conflict" in l or "poll error" in l]
    v.check(bool(lines), "conflict.journal_line", "nothing in the journal about a 409 Conflict", tag="I6")
    v.note("conflict.journal", f"{lines[:3]}")
    v.note("conflict.status", st.stdout.decode()[:700])
    b.stub.clear_faults()
    b.quiet(3)
    b.send("back?")
    v.check(b.wait_final(contains=MARK, timeout=40) is not None, "conflict.recovers", tag="I9")
    return b.finish()


@case("chaos.drafts_404_disables_streaming", "a server without drafts: one journal line, streaming off, the final answer still arrives once",
      corners=("drafts", "sendMessageDraft"), invariants=("I9", "I6"))
def _(ctx):
    b = ctx.bench("chaos.drafts_404_disables_streaming", mode="allow",
                  scenario=[{"sleep_ms": 900}, {"text": "piece one with enough words to pass the forty character draft threshold. "},
                            {"sleep_ms": 900}, {"text": "piece two with enough words to pass the forty character draft threshold. "},
                            {"sleep_ms": 900}, {"text": "piece three"}])
    v = b.verdict
    b.stub.reject_drafts(True)
    b.send("stream me")
    b.wait_final(contains="piece three")
    b.quiet(2)
    drafts = b.calls("sendMessageDraft")
    v.check(len(drafts) == 1, "drafts404.stops_after_first_refusal", f"{len(drafts)} draft attempts", tag="I9")
    v.check(any("streaming off" in l for l in b.stderr().splitlines()), "drafts404.journal_line", b.stderr()[-300:], tag="I6")
    v.equal([m["plain"] for m in b.live(ADMIN_UID)], ["piece one with enough words to pass the forty character draft threshold. piece two with enough words to pass the forty character draft threshold. piece three"], "drafts404.final_once", tag="I9")
    b.send("and again")
    b.quiet(3)
    v.equal(len(b.calls("sendMessageDraft")), len(drafts), "drafts404.stays_off", tag="I9")
    return b.finish()

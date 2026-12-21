"""Errors: what the user sees (≤1 brief actionable message), what the journal
gets (one correlated line per turn, no stack trace), what never leaks
(secrets) — and that nothing is sent twice."""
import re

from kav.bench import ADMIN_UID, STRANGER_UID
from kav.registry import case

M = "provider said no <b>bold?</b> & co"
CLASSES = {
    # class: (scripted steps that end in the terminal card, title, hint)
    "rate_limit": ([{"fail": {"class": "rate_limit", "retryable": False, "message": M}}], "⏳ Rate limited", "tap ↻ Retry in a minute"),
    "network": ([{"fail": {"class": "network", "retryable": False, "message": M}}], "📡 Can't reach the provider", "↻ Retry once you're back online"),
    # `overflow` is not in this table: a scripted overflow never surfaces as
    # an error (the engine recovers on its own; see err.class_overflow_note)
    "auth": ([{"fail": {"class": "auth", "retryable": False, "message": M}}], "🔑 Provider rejected the key", "/resume"),
    "protocol": ([{"fail": {"class": "protocol", "retryable": False, "message": M}}], "🔌 Engine protocol error", "see /status"),
    "unsupported": ([{"fail": {"class": "unsupported", "retryable": False, "message": M}}], "🚫 Unsupported request", ""),
    "internal": ([{"fail": {"class": "internal", "retryable": False, "message": M}}], "⚙️ Internal error", "see /status"),
}
STACK = re.compile(r"panicked at|backtrace|RUST_BACKTRACE|\.rs:\d+|unwrap\(\)|called `Option::unwrap|thread '\w+' panicked", re.I)


def _class_case(cls):
    fails, title, hint = CLASSES[cls]

    def run(ctx):
        b = ctx.bench(f"err.class.{cls}", mode="allow",
                      scenario=fails + [{"end_turn": "recovered answer"}])
        v = b.verdict
        b.send("break please")
        b.wait_for(lambda e: e.get("method") == "sendMessage", 30, what="error card")
        b.quiet(1.5)
        msgs = b.live(ADMIN_UID)
        cards = [m for m in msgs if title in m["plain"]]
        v.equal(len(cards), 1, f"{cls}.one_card", f"{[m['plain'][:60] for m in msgs]}", tag="I6")
        card = cards[0] if cards else None
        if card:
            v.check(len(card["text"]) <= 500, f"{cls}.card_brief", f"{len(card['text'])} chars", tag="I6")
            v.check(hint in card["plain"], f"{cls}.card_actionable", f"hint {hint!r} not in {card['plain']!r}", tag="I6")
            v.check(card["plain"].count("\n") <= 5, f"{cls}.card_lines", f"{card['plain'].count(chr(10))} newlines", tag="I6")
            v.check("<b>bold?</b>" not in card["text"] and "&lt;b&gt;bold?&lt;/b&gt;" in card["text"], f"{cls}.detail_escaped",
                    card["text"][-120:], tag="I8")
        if cls == "auth":
            v.check(any("provider rejected the key" in m["plain"] and title not in m["plain"] for m in msgs),
                    "auth.notice_with_remedy", f"{[m['plain'][:80] for m in msgs]}", tag="I6")
            v.check(len(msgs) <= 2, "auth.card_plus_one_notice", f"{len(msgs)} messages: {[m['plain'][:70] for m in msgs]}", tag="I6")
        else:
            v.check(len(msgs) == 1, f"{cls}.one_message_no_noise", f"{len(msgs)} messages: {[m['plain'][:70] for m in msgs]}", tag="I6")
        # journal: exactly one `! [class]` line, no stack trace, no token
        journal = b.stderr()
        lines = [l for l in journal.splitlines() if l.startswith(f"! [{cls}]")]
        v.equal(len(lines), 1, f"{cls}.journal_one_line", f"{lines}", tag="I6")
        v.check(not STACK.search(journal + b.stdout()), f"{cls}.no_stack_trace",
                (STACK.search(journal + b.stdout()) or [""])[0] if STACK.search(journal + b.stdout()) else "", tag="I6")
        rows = b.db("SELECT status, stop FROM turns")
        v.equal(rows, [("error", "error")], f"{cls}.turn_recorded", f"{rows}", tag="I6")
        # correlation: does the journal's error line name the turn it belongs to?
        turn_ids = {r[0] for r in b.db("SELECT id FROM turns")}
        v.check(any(tid in l for l in lines for tid in turn_ids), f"{cls}.journal_line_names_turn",
                f"error line carries no turn id: {lines}", tag="I6")
        b.html_ok()
        # the user can act on it: /retry re-sends and the script recovers
        b.send("/retry")
        b.wait_final(contains="recovered answer")
        v.check(any(t.startswith("↻ re-sending") for t in b.chat_text()), f"{cls}.retry_command", tag="I6")
        v.equal([r[0] for r in b.db("SELECT source FROM turn_origins ORDER BY created_ms")][-1], "retry", f"{cls}.retry_source", tag="I6")
        return b.finish()
    return run


for _c in CLASSES:
    case(f"err.class.{_c}", f"{_c} error: one brief card, one journal line, recoverable with /retry",
         corners=("error card", "/retry"), invariants=("I6", "I8"))(_class_case(_c))


@case("err.detail_cap", "a 10k-char provider message is capped to 300 chars in the card and stays under 500",
      corners=("error card",), invariants=("I6", "I8"))
def _(ctx):
    big = "E" * 10000 + " <b>&"
    b = ctx.bench("err.detail_cap", mode="allow", scenario=[{"fail": {"class": "internal", "retryable": False, "message": big}}])
    v = b.verdict
    b.send("go")
    b.wait_for(lambda e: e.get("method") == "sendMessage", 30, what="card")
    b.quiet()
    m = b.live(ADMIN_UID)[0]
    v.check(len(m["text"]) <= 500, "detail.card_under_500", f"{len(m['text'])} chars", tag="I6")
    v.check(len(m["plain"]) <= 420, "detail.plain_brief", f"{len(m['plain'])} chars", tag="I6")
    v.check("<b>" not in m["plain"] and "E" * 300 in m["plain"], "detail.escaped_and_capped", tag="I8")
    v.check("E" * 10000 in b.stderr(), "detail.full_message_in_journal", "journal truncated the detail", tag="I6")
    return b.finish()


@case("err.retry_button", "a provider failure ends in a card; ↻ Retry (button or /retry) re-sends exactly once",
      corners=("error card", "retry button", "/retry"), invariants=("I6", "I9"), slow=True)
def _(ctx):
    b = ctx.bench("err.retry_button", mode="allow",
                  scenario=[{"fail": {"class": "network", "retryable": True, "message": "blip"}}] * 12)
    v = b.verdict
    b.send("flaky question")
    card = b.stub.wait_for(lambda e: e.get("phase") == "done" and e.get("method") == "sendMessage"
                           and "Can't reach" in e["body"].get("text", ""), 180)
    if card is None:
        v.check(False, "retry.card_present", f"no card within 180 s; chat: {[m['plain'][:60] for m in b.live(ADMIN_UID)]}; journal: {b.stderr()[-400:]}", tag="I6")
        return b.finish()
    b.quiet(1.5)
    kb = (card["body"].get("reply_markup") or {}).get("inline_keyboard") or []
    has_btn = any(x.get("callback_data") == "retry:last" for r in kb for x in r)
    v.check(has_btn, "retry.button_on_retryable_error",
            f"the card for a retryable network error carries no ↻ Retry button (contract: retryable → button); journal: {[l for l in b.stderr().splitlines() if 'retry' in l.lower()][:3]}", tag="I6")
    v.equal(len(b.db("SELECT 1 FROM turns")), 1, "retry.no_automatic_resubmit", tag="I9")
    # a fresh script so the re-sent question can succeed
    b.stop()
    b.restart(scenario=[{"end_turn": "second time works"}] * 3)
    mid = card["resp"]["body"]["result"]["message_id"]
    upd = b.next_update_id()
    b.stub.callback_update(upd, ADMIN_UID, ADMIN_UID, "retry:last", message_id=mid, cq_id=f"cq{upd}")
    toast = b.wait_for(lambda e: e.get("method") == "answerCallbackQuery"
                       and e["body"].get("callback_query_id") == f"cq{upd}", 20, what="toast")
    v.check(toast is not None, "retry.stale_button_is_answered",
            "after a restart the ↻ Retry press on the old card is delivered but never answered (no toast, no journal line)", tag="I6")
    if toast is not None:
        v.check(str(toast["body"].get("text", "")).startswith("↻ re-sending"), "retry.toast", f"{toast['body']}", tag="I6")
        b.wait_final(contains="second time works", timeout=60)
        rows = b.db("SELECT inbound_text FROM turns ORDER BY created_ms")
        v.equal(rows, [("flaky question",), ("flaky question",)], "retry.same_question_once", f"{rows}", tag="I9")
        v.equal(len(b.calls("sendMessage", contains="second time works")), 1, "retry.answer_once", tag="I9")
    else:
        n = len(b.chat_text())
        b.send("/retry")
        hit = b.wait_final(contains="second time works", timeout=60)
        v.check(hit is not None and any(t.startswith("↻ re-sending") for t in b.chat_text()[n:]), "retry.command",
                f"{b.chat_text()[n:]}", tag="I6")
        rows = b.db("SELECT inbound_text FROM turns ORDER BY created_ms")
        v.equal(rows, [("flaky question",), ("flaky question",)], "retry.same_question_once", f"{rows}", tag="I9")
        v.equal(len(b.calls("sendMessage", contains="second time works")), 1, "retry.answer_once", tag="I9")
    v.equal(b.db("SELECT source FROM turn_origins ORDER BY created_ms DESC LIMIT 1"), [("retry",)], "retry.source", tag="I6")
    b.send("/retry")
    b.quiet(1.5)
    v.check(any("nothing to retry" in t for t in b.chat_text()[-1:]), "retry.nothing_left", f"{b.chat_text()[-1:]}", tag="I6")
    return b.finish()


@case("err.bad_token_restart", "a rejected token on restart: one clear line in the journal, no restart loop",
      corners=("auth", "restart"), invariants=("I6", "I7"))
def _(ctx):
    b = ctx.bench("err.bad_token_restart", mode="allow", scenario=[{"text": "ok"}])
    v = b.verdict
    b.send("hi")
    b.wait_final(contains="ok")
    b.stop()
    b.stub.fail("getMe", times=5, status=401)
    b.restart(wait_ready=False)
    import time
    code = None
    for _ in range(40):
        time.sleep(0.5)
        code = b.proc.poll()
        if code is not None:
            break
    v.check(code is not None, "badtoken.daemon_stops", "daemon kept running with a rejected token", tag="I7")
    v.check("telegram: auth failure" in b.stderr(), "badtoken.journal_line", b.stderr()[-300:], tag="I6")
    v.check(not STACK.search(b.stderr()), "badtoken.no_stack", tag="I6")
    msgs = b.chat_text(ADMIN_UID)
    v.check(sum(1 for t in msgs if t.startswith("! [auth]")) <= 1, "badtoken.one_auth_notice", f"{msgs[-2:]}", tag="I6")
    return b.finish(stop="sigkill" if code is None else "sigterm", expect_zero=False)


@case("err.network_cut_token_leak", "a Bot API network cut never puts the token in the journal, /status or a bundle",
      corners=("network", "secrets"), invariants=("I6",), slow=True)
def _(ctx):
    b = ctx.bench("err.network_cut_token_leak", mode="allow", scenario=[{"text": "ok"}])
    v = b.verdict
    b.stub.down(28)
    import time
    time.sleep(30)
    b.stub.clear_faults()
    b.quiet(2)
    poll_errs = [l for l in b.stderr().splitlines() if "poll error" in l or "getUpdates" in l]
    v.check(poll_errs, "netcut.poll_error_logged", "no poll error line in the journal", tag="I6")
    st = b.cli("status", timeout=20)
    doc = b.cli("doctor", "--bundle", str(b.sandbox.tmp / "bundle.json"), timeout=60)
    bundle = (b.sandbox.tmp / "bundle.json")
    blob = (st.stdout + st.stderr).decode(errors="replace") + (bundle.read_text() if bundle.exists() else "")
    v.check(b.token not in b.stderr() and b.token not in st.stdout.decode() and b.token not in blob,
            "netcut.token_never_logged", "the bot token appears in journal/status/bundle output", tag="I6")
    # it recovers by itself
    b.send("still there?")
    hit = b.wait_final(contains="ok", timeout=40)
    v.check(hit is not None, "netcut.recovers_without_restart", tag="I9")
    return b.finish()


@case("err.send_500_retried_once", "a 500 on sendMessage is retried until delivered, and delivered once",
      corners=("send failure", "outbox"), invariants=("I9", "I6"))
def _(ctx):
    b = ctx.bench("err.send_500_retried_once", mode="allow", scenario=[{"text": "the answer"}])
    v = b.verdict
    b.stub.fail("sendMessage", times=1, status=500)
    b.send("go")
    b.stub.wait_for(lambda e: e.get("method") == "sendMessage" and (e.get("resp") or {}).get("status") == 200
                    and "the answer" in e["body"].get("text", ""), 40)
    b.quiet(2.5)
    attempts = b.calls("sendMessage", contains="the answer")
    v.equal(len(attempts), 2, "send500.attempts", f"{len(attempts)}", tag="I9")
    v.equal(b.chat_text(), ["the answer"], "send500.delivered_once", tag="I9")
    lines = [l for l in b.stderr().splitlines() if l.startswith("telegram:")]
    v.check(lines, "send500.journal_line", "no telegram: line for a failed send", tag="I6")
    v.check(not any("HTML refused" in l and "Server Error" in l for l in lines), "send500.journal_not_misleading",
            f"a 5xx is logged as an HTML refusal: {lines}", tag="I6")
    v.equal(b.db("SELECT status FROM outbox"), [("sent",)], "send500.outbox", tag="I9")
    return b.finish()


@case("err.worker_killed_midturn", "the engine worker dies mid-answer: one honest notice, a clean retry, no backtrace",
      corners=("worker crash", "/retry"), invariants=("I6", "I7"))
def _(ctx):
    b = ctx.bench("err.worker_killed_midturn", mode="allow", scenario=[{"sleep_ms": 8000}, {"text": "late answer"},
                                                                     {"end_turn": "fresh worker answer"}])
    v = b.verdict
    b.send("slow one")
    import time
    time.sleep(2.5)
    workers = [p for p in b.tree() if "__worker" in p["cmd"]]
    v.check(workers, "crash.worker_present", tag="I7")
    for w in workers:
        try:
            import os
            os.kill(w["pid"], 9)
        except ProcessLookupError:
            pass
    b.stub.wait_for(lambda e: e.get("method") == "sendMessage" and "interrupted" in e["body"].get("text", ""), 30)
    b.quiet(2)
    msgs = b.chat_text()
    v.equal(len(msgs), 1, "crash.one_notice", f"{msgs}", tag="I6")
    v.check(any("engine closed" in m and "/retry re-sends" in m for m in msgs), "crash.notice_text", f"{msgs}", tag="I6")
    v.check(not STACK.search(b.stderr() + b.stdout()), "crash.no_backtrace_in_journal",
            (STACK.search(b.stderr() + b.stdout()) or " ")[0] if STACK.search(b.stderr() + b.stdout()) else "", tag="I6")
    v.equal(b.db("SELECT status FROM turns"), [("interrupted",)], "crash.turn_interrupted", tag="I6")
    b.send("/retry")
    b.wait_final(contains="fresh worker answer")
    v.equal(len([p for p in b.tree() if "__worker" in p["cmd"]]), 1, "crash.one_worker_after_retry",
            f"{[p['cmd'][:40] for p in b.tree()]}", tag="I7")
    return b.finish()


@case("err.unauthorized_silence", "unlinked senders get no reply and no information; one rate-limited journal line",
      corners=("auth", "unlinked"), invariants=("I10", "I6"))
def _(ctx):
    b = ctx.bench("err.unauthorized_silence", mode="allow", scenario=[{"text": "LEAK"}])
    v = b.verdict
    for i in range(3):
        b.send(f"let me in {i}", uid=STRANGER_UID)
    b.callback("a:000000000000:y", uid=STRANGER_UID)
    b.callback("x", uid=STRANGER_UID)
    b.quiet(2.0)
    v.equal(b.chat_text(STRANGER_UID), [], "unauth.no_reply", tag="I10")
    v.equal(len(b.calls("sendMessage", contains="LEAK")), 0, "unauth.no_turn", tag="I10")
    v.equal(b.db("SELECT count(*) FROM audit WHERE action='telegram.unauthorized'")[0][0], 5, "unauth.audit_every_update", tag="I10")
    notes = [l for l in b.stderr().splitlines() if "unauthorized user" in l]
    v.equal(len(notes), 1, "unauth.journal_rate_limited", f"{notes}", tag="I6")
    answers = b.calls("answerCallbackQuery")
    v.equal(len(answers), 2, "unauth.callbacks_answered_once", tag="I10")
    v.check(all(not a["body"].get("text") for a in answers), "unauth.empty_answers", tag="I10")
    return b.finish()


@case("err.audit_chain_unverified", "a tampered audit row is detected by the operator tooling",
      corners=("audit", "doctor"), invariants=("I6",), slow=True)
def _(ctx):
    b = ctx.bench("err.audit_chain_unverified", mode="ask", scenario=[{"call": {"tool": "bash", "args": {"command": "touch m.txt"}}}, {"text": "ok"}])
    v = b.verdict
    b.send("go")
    card = b.wait_card()
    b.press(card, "n")
    b.wait_final(contains="ok")
    b.stop()
    import sqlite3
    conn = sqlite3.connect(str(b.sandbox.data / "state.db"))
    conn.execute("UPDATE audit SET detail='Allow' WHERE action='approval.decide'")
    conn.commit()
    conn.close()
    r = b.cli("doctor", "--json", timeout=60)
    s = b.cli("status", "--json", timeout=20)
    blob = r.stdout.decode() + s.stdout.decode()
    text = "".join(c if c.isalnum() else " " for c in blob.lower())   # no paths, no json escapes
    text = " ".join(text.replace("audit chain unverified", "").split())
    text = " ".join(w for w in text.split() if w not in ("ka", "verify", "kav"))
    words = [w for w in ("tamper", "chain", "broken", "hash mismatch", "verify", "audit") if w in text]
    v.check(bool(words), "audit.tamper_detected", f"doctor/status are silent on a rewritten audit row (no chain verification): {words}", tag="I6")
    return b.finish()

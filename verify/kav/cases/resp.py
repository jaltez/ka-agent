import json
"""Responses: correct against the scripted speaker, deterministic, and the
same answer on every surface (Telegram, attached terminal, web)."""
import re

from kav.bench import ADMIN_UID, OTHER_UID
from kav.registry import case

MD = ("**bold** and `code` and [a link](https://example.com/x).\n\n"
      "- first item\n- second item\n\n"
      "```rust\nfn main() { println!(\"hi <>&\"); }\n```\n\n"
      "Literal <b>not bold</b> & \"quotes\" 'single'. tail")


def sends_of(b):
    return [(e["method"], e["body"].get("text")) for e in b.calls("sendMessage")]


@case("resp.deterministic", "the same script yields byte-identical Telegram messages in two fresh worlds",
      corners=("turn", "markdown"), invariants=("I1", "I8"))
def _(ctx):
    outs = []
    for i in (1, 2):
        b = ctx.bench(f"resp.deterministic.{i}", mode="allow", scenario=[{"text": MD}])
        b.send("show me formatting")
        b.wait_final(contains="bold")
        b.quiet()
        outs.append((sends_of(b), b.chat_text(), b.verdict))
        b.html_ok()
        b.finish()
    v = outs[0][2]
    v.equal(outs[0][0], outs[1][0], "resp.deterministic.identical_bodies")
    v.equal(outs[0][1], outs[1][1], "resp.deterministic.identical_plain")
    text = outs[0][0][0][1]
    v.check("<b>bold</b>" in text and "<code>code</code>" in text and '<a href="https://example.com/x">a link</a>' in text,
            "resp.markdown_entities", text[:200], tag="I8")
    v.check("&lt;b&gt;not bold&lt;/b&gt;" in text and "&amp;" in text, "resp.literal_html_escaped", tag="I8")
    v.check('<pre><code class="language-rust">fn main() { println!("hi &lt;&gt;&amp;"); }</code></pre>' in text,
            "resp.code_block", text[200:520], tag="I8")
    plain = outs[0][1][0]
    v.check(plain.startswith("bold and code and a link.") and "fn main() { println!(\"hi <>&\"); }" in plain
            and "Literal <b>not bold</b> & \"quotes\" 'single'. tail" in plain, "resp.plain_text",
            repr(plain), tag="I8")
    return v


@case("resp.multi_turn", "two turns in one session: each answer goes with its own question, in order",
      corners=("turn", "session"), invariants=("I1", "I3"))
def _(ctx):
    b = ctx.bench("resp.multi_turn", mode="allow", scenario=[{"end_turn": "first answer"}, {"end_turn": "second answer"}])
    v = b.verdict
    b.send("question one")
    b.wait_final(contains="first answer")
    b.send("question two")
    b.wait_final(contains="second answer")
    b.quiet()
    v.equal(b.chat_text(), ["first answer", "second answer"], "resp.multi_turn.chat", tag="I1")
    rows = b.db("SELECT inbound_text, status, stop FROM turns ORDER BY created_ms")
    v.equal(rows, [("question one", "done", "done"), ("question two", "done", "done")], "resp.multi_turn.turns", tag="I1")
    ob = b.db("SELECT turn, chunk_index, status FROM outbox ORDER BY created_ms")
    v.equal(len(ob), 2, "resp.multi_turn.outbox", tag="I1")
    v.equal(len({r[0] for r in ob}), 2, "resp.multi_turn.one_chunk_each", tag="I1")
    return b.finish()


@case("resp.commands_never_reach_engine", "every menu command is answered by the router and never runs the engine",
      corners=("commands",), invariants=("I1", "I8"), timeout=300)
def _(ctx):
    b = ctx.bench("resp.commands_never_reach_engine", mode="allow",
                  scenario=[{"text": "ENGINE-LEAK-MARKER"}], ttl=60)
    v = b.verdict
    reg = b.calls("setMyCommands")[0]["body"]["commands"]
    names = [c["command"] for c in reg]
    v.note("commands.registered", f"{len(names)}: {' '.join(names)}")
    # `/help` text: every menu command should be documented there
    b.send("/help")
    b.wait_for(lambda e: e.get("method") == "sendMessage" and "/help" in (e["body"].get("text") or ""), 15, what="help")
    b.quiet(1.0)
    help_text = "\n".join(t for t in b.chat_text() if "/help [command]" in t)
    missing = [n for n in names if not re.search(rf"(^|\n)/{re.escape(n)}( |\[|—)", help_text)]
    v.equal(missing, [], "commands.help_documents_menu", tag="I8")
    dup = [n for n in names if names.count(n) > 1]
    v.equal(dup, [], "commands.no_duplicates_in_menu")
    counts, leaks, silent, per_command = {}, [], [], {}
    for n in names:
        cmd = "/update check" if n == "update" else f"/{n}"   # bare /update would install
        since = len(b.stub.log())
        before = b.live_ids()
        b.send(cmd)
        hit = b.wait_for(lambda e: e.get("method") in ("sendMessage", "sendDocument", "sendPhoto", "sendVoice")
                         and _int(e["body"].get("chat_id")) == ADMIN_UID, 15, what=cmd, since=since)
        b.quiet(1.0)
        replies = [m["plain"] for m in b.new_live(before)]
        counts[n] = len(replies)
        per_command[n] = [r[:70].replace("\n", " ⏎ ") for r in replies]
        if hit is None or not replies:
            silent.append(n)
        if any("ENGINE-LEAK-MARKER" in t for t in b.chat_text()):
            leaks.append(n)
            break
    v.note("commands.replies", json.dumps(per_command, ensure_ascii=False))
    v.equal(leaks, [], "commands.never_reach_engine", "a slash command was submitted to the model", tag="I1")
    v.equal(silent, [], "commands.all_answered", f"no reply within 15 s for {silent}", tag="I1")
    v.equal(b.db("SELECT count(*) FROM turns")[0][0], 0, "commands.no_turn_rows", tag="I1")
    noisy = {n: c for n, c in counts.items() if c > 1}
    v.note("commands.reply_counts", f"{noisy or 'every command answered with exactly one message'}")
    b.html_ok()
    return b.finish()


def _int(x):
    try:
        return int(x)
    except (TypeError, ValueError):
        return None


@case("resp.unknown_command", "an unknown command gets the did-you-mean form and no turn",
      corners=("commands",), invariants=("I1", "I6"))
def _(ctx):
    b = ctx.bench("resp.unknown_command", mode="allow", scenario=[{"text": "LEAK"}])
    v = b.verdict
    b.send("/statuz")
    b.quiet()
    t = b.chat_text()[-1] if b.chat_text() else ""
    v.check(t.startswith("unknown command /statuz") and "did you mean /status" in t and "/help" in t, "unknown.text", repr(t), tag="I6")
    v.check(len(t) < 200 and "\n" not in t, "unknown.brief", repr(t), tag="I6")
    v.equal(b.db("SELECT count(*) FROM turns")[0][0], 0, "unknown.no_turn", tag="I1")
    return b.finish()


@case("resp.coherence_terminal", "the same turn reads the same on Telegram and in an attached terminal (both directions)",
      corners=("terminal", "attached chat"), invariants=("I3", "I8"))
def _(ctx):
    b = ctx.bench("resp.coherence_terminal", mode="allow",
                  scenario=[{"end_turn": "Answer ONE: **bold** <b>x</b> & more"}, {"end_turn": "Answer TWO from terminal"}])
    v = b.verdict
    term = b.chat()
    v.check(term.wait(r"(?i)(ka|session| awake|idle|model)", 20) is not None, "terminal.banner", term.text()[-300:], tag="I3")
    # phone → terminal
    b.send("from the phone")
    b.wait_final(contains="Answer ONE")
    v.check(term.wait(r"Answer ONE: bold <b>x</b> & more", 20) is not None, "terminal.shows_phone_turn",
            repr(term.text()[-500:]), tag="I3")
    v.equal(b.chat_text(), ["Answer ONE: bold <b>x</b> & more"], "telegram.plain_matches_script", tag="I8")
    # terminal → phone
    n = len(b.chat_text())
    term.send("from the terminal\r")
    hit = b.wait_for(lambda e, n=n: e.get("method") == "sendMessage" and _int(e["body"].get("chat_id")) == ADMIN_UID
                     and "Answer TWO" in (e["body"].get("text") or ""), 30, what="terminal turn on phone")
    v.check(hit is not None, "phone.shows_terminal_turn", tag="I3")
    v.check(term.wait(r"Answer TWO from terminal", 20) is not None, "terminal.shows_own_turn", tag="I3")
    term.send("/quit\r")
    v.equal(term.exit_code(15), 0, "terminal.quit_exit", tag="I7")
    return b.finish()


@case("resp.coherence_web", "a turn started from the web panel shows the scripted answer on the web (and where else?)",
      corners=("web",), invariants=("I3", "I8"))
def _(ctx):
    b = ctx.bench("resp.coherence_web", mode="allow", web=True, scenario=[{"text": "WEB answer **plain** here"}])
    v = b.verdict
    w = b.web_login()
    if w is None:
        return b.finish()
    w.listen()
    import time as _t
    _t.sleep(0.5)
    st, reply = w.op({"op": "say", "text": "hello from the web"})
    v.check(st == 200 and not (isinstance(reply, dict) and reply.get("error")), "web.say_accepted", f"{st} {reply}", tag="I3")
    env = w.wait_event(lambda e: "final_chunk" in json.dumps(e) or "FinalChunk" in json.dumps(e), 40)
    seen = [_ev(e) for e in w.events][:14]
    v.check(env is not None, "web.final_chunk_event", f"events seen: {seen}", tag="I3")
    text = _final_text(env) if env else None
    v.equal(text, "WEB answer **plain** here", "web.chunk_is_source_markdown", tag="I3")
    st, _, html, _ = w.request("GET", "/history")
    v.check(st == 200 and b"WEB answer" in html, "web.history_has_turn", f"status {st}", tag="I3")
    _t.sleep(1.5)
    on_phone = [m["plain"] for m in b.live(ADMIN_UID) if "WEB answer" in m["plain"]]
    v.note("web.turn_on_phone", f"web-started turn delivered to the admin's Telegram chat: {on_phone or 'no'}")
    return b.finish()


def _ev(e) -> str:
    return e.get("ev") if isinstance(e, dict) else str(e)


def _final_text(env) -> str | None:
    return env.get("text") if isinstance(env, dict) and env.get("ev") == "final_chunk" else None


@case("resp.two_chats_routing", "two linked operators: every reply, card and draft lands only in its own chat",
      corners=("multi-user",), invariants=("I1", "I10"))
def _(ctx):
    b = ctx.bench("resp.two_chats_routing", mode="allow", scenario=[{"sleep_ms": 1500}, {"end_turn": "for whoever asked"}],
                  config={"telegram": {"allow_user_ids": [ADMIN_UID, OTHER_UID]}})
    v = b.verdict
    b.send("ask from 43", uid=OTHER_UID)
    b.send("/status", uid=ADMIN_UID)                 # simultaneous router traffic in the other chat
    b.wait_final(contains="for whoever asked", chat=OTHER_UID)
    b.quiet()
    v.equal(b.chat_text(OTHER_UID), ["for whoever asked"], "routing.chat43", tag="I1")
    t42 = b.chat_text(ADMIN_UID)
    v.check(all("for whoever asked" not in t for t in t42) and any(t.startswith("☥") for t in t42), "routing.chat42",
            f"{[t[:40] for t in t42]}", tag="I1")
    drafts = {}
    for e in b.calls("sendMessageDraft"):
        drafts.setdefault(_int(e["body"].get("chat_id")), []).append(e["body"].get("text"))
    v.check(set(drafts) <= {OTHER_UID, ADMIN_UID}, "routing.draft_chats", f"{drafts}", tag="I1")
    v.check(all("for whoever asked" not in d for ds in drafts.values() for d in ds), "routing.draft_text_stays_in_chat", tag="I1")
    rows = b.db("SELECT inbound_text, session FROM turns")
    v.equal([r[0] for r in rows], ["ask from 43"], "routing.only_one_turn", tag="I1")
    return b.finish()

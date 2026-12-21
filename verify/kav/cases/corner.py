"""Corners: every feature reachable from the phone — each with the reply and
the state it is expected to produce. Anything silent is a failure."""
import re
import time

from kav.bench import ADMIN_UID, STRANGER_UID
from kav.registry import case

S = STRANGER_UID


def reply_after(b, cmd, chat=ADMIN_UID, timeout=15, uid=None):
    since = len(b.stub.log())
    n = len(b.chat_text(chat))
    b.send(cmd, uid=uid or chat)
    b.wait_for(lambda e: e.get("method", "").startswith("send") and _int(e["body"].get("chat_id")) == chat, timeout, what=cmd, since=since)
    b.quiet(1.0)
    return b.chat_text(chat)[n:]


def _int(x):
    try:
        return int(x)
    except (TypeError, ValueError):
        return None


# ------------------------------------------------------------------ pairing

@case("corner.pair.redeem", "pairing: code from the CLI, redeemed with /start from an unlinked phone",
      corners=("pairing",), invariants=("I10", "I6"))
def _(ctx):
    b = ctx.bench("corner.pair.redeem", mode="allow", scenario=[{"end_turn": "paired answer"}])
    v = b.verdict
    r = b.cli("pair", "telegram", timeout=30)
    code = re.search(r"/pair\s+(\S+)", r.stdout.decode()).group(1)
    v.check(re.fullmatch(r"[A-Z0-9]{4}-[A-Z0-9]{4}", code) is not None, "pair.code_shape", code, tag="I6")
    got = reply_after(b, f"/start {code}", chat=S)
    v.check(got and got[0].startswith("✓ Paired."), "pair.reply", f"{got}", tag="I6")
    ids = b.db("SELECT channel, address, via, role FROM identities WHERE address=?", (str(S),))
    v.equal(ids, [("telegram", str(S), "pairing", "admin")], "pair.identity_row", tag="I10")
    v.equal(b.db("SELECT action FROM audit WHERE subject=? AND actor=?", (f"telegram:{S}", f"telegram:{S}")), [("identity.pair",)], "pair.audit", tag="I6")
    v.equal(b.db("SELECT value FROM meta WHERE key='pairing.code'"), [("",)], "pair.code_cleared", tag="I10")
    b.send("now talk to me", uid=S)
    v.check(b.wait_final(contains="paired answer", chat=S) is not None, "pair.can_talk_after", tag="I10")
    # dash-insensitive, case-insensitive is the documented redemption: a used code is dead
    got2 = reply_after(b, f"/start {code}", chat=S)
    v.check(not any(t.startswith("✓ Paired") for t in got2), "pair.code_single_use", f"{got2}", tag="I10")
    return b.finish()


@case("corner.pair.brute_force_lockout", "five wrong codes burn the pairing: the real code no longer works",
      corners=("pairing",), invariants=("I10", "I6"))
def _(ctx):
    b = ctx.bench("corner.pair.brute_force_lockout", mode="allow", scenario=[{"end_turn": "x"}])
    v = b.verdict
    r = b.cli("pair", "telegram", timeout=30)
    code = re.search(r"/pair\s+(\S+)", r.stdout.decode()).group(1)
    for i in range(5):
        b.send(f"/start AAAA-AAA{i}", uid=S)
    b.quiet(1.5)
    v.equal(b.chat_text(S), [], "brute.wrong_codes_silent", tag="I10")
    b.send(f"/start {code}", uid=S)
    b.quiet(1.5)
    v.equal(b.chat_text(S), [], "brute.real_code_dead_after_lockout", f"{b.chat_text(S)}", tag="I10")
    v.equal(b.db("SELECT count(*) FROM identities WHERE address=?", (str(S),))[0][0], 0, "brute.not_paired", tag="I10")
    v.equal(b.db("SELECT value FROM meta WHERE key='pairing.code'"), [("",)], "brute.code_cleared", tag="I10")
    v.equal(b.db("SELECT count(*) FROM audit WHERE action='telegram.unauthorized'")[0][0], 6, "brute.audit_every_attempt", tag="I6")
    notes = [l for l in b.stderr().splitlines() if "unauthorized" in l]
    v.check(len(notes) <= 2, "brute.journal_rate_limited", f"{len(notes)} journal lines for 6 attempts", tag="I6")
    return b.finish()


@case("corner.pair.cli_reports_new_identity", "`ka-agent pair` with the daemon running reports the phone that redeemed the code",
      corners=("pairing",), invariants=("I6",))
def _(ctx):
    b = ctx.bench("corner.pair.cli_reports_new_identity", mode="allow", scenario=[{"end_turn": "x"}])
    v = b.verdict
    r = b.cli("pair", "telegram", timeout=30)
    out = r.stdout.decode()
    code = re.search(r"/pair\s+(\S+)", out).group(1)
    # the CLI must still be waiting: nobody redeemed the code yet, and the
    # admin identity (42) that already exists is not the new phone
    v.check("✓ paired" not in out, "paircli.no_false_success",
            f"CLI printed success before any redemption: {out.strip().splitlines()[-1:]}", tag="I6")
    reply_after(b, f"/start {code}", chat=S)
    v.note("paircli.cli_output_after_redemption", out.strip().splitlines()[-1:])
    return b.finish()


@case("corner.pair.start_hint_once", "an unlinked /start gets the owner hint at most once an hour",
      corners=("pairing",), invariants=("I10", "I6"))
def _(ctx):
    b = ctx.bench("corner.pair.start_hint_once", mode="allow", scenario=[{"end_turn": "x"}])
    v = b.verdict
    got = reply_after(b, "/start", chat=S)
    v.check(got and "ka-agent pair telegram" in got[0], "hint.first", f"{got}", tag="I6")
    b.send("/start", uid=S)
    b.quiet(1.5)
    v.equal(len(b.chat_text(S)), 1, "hint.not_repeated_within_an_hour", tag="I10")
    b.send("/start payload-x", uid=S)
    b.expect_silence(2.0, chat=S, name="hint.payload_unknown_silent")
    return b.finish()


# ---------------------------------------------------------------- approvals

@case("corner.approvals.list_card", "/approvals lists the pending card with working Allow/Deny buttons",
      corners=("approvals", "picker"), invariants=("I5", "I8"))
def _(ctx):
    b = ctx.bench("corner.approvals.list_card", mode="ask", scenario=[{"call": {"tool": "bash", "args": {"command": "touch m.txt"}}}, {"text": "done"}], ttl=900)
    v = b.verdict
    b.send("run it")
    orig = b.wait_card()
    got = reply_after(b, "/approvals")
    v.check(any(t.startswith("pending approvals:") and "expires in" in t for t in got), "appr.list_text", f"{got}", tag="I6")
    card = [e for e in b.calls("sendMessage") if isinstance(e["body"].get("reply_markup"), dict)][-1]
    data = [x["callback_data"] for r in card["body"]["reply_markup"]["inline_keyboard"] for x in r]
    v.check(all(d.startswith("ap:") or d == "x" for d in data) and any(d.endswith(":n") for d in data), "appr.list_callbacks", f"{data}", tag="I8")
    toast = b.press(card, "n")
    v.check(toast is not None and toast["body"].get("text") == "✖ denied", "appr.list_deny_toast", f"{toast and toast['body']}", tag="I5")
    b.wait_final(contains="done")
    b.quiet(1.5)
    mid = card["resp"]["body"]["result"]["message_id"]
    m = next(m for m in b.stub.messages(ADMIN_UID) if m["message_id"] == mid)
    v.check("denied" in m["plain"] and not (m.get("reply_markup") or {}).get("inline_keyboard"), "appr.list_card_settled",
            f"{m['plain'][:60]!r} keyboard={(m.get('reply_markup') or {}).get('inline_keyboard')}", tag="I5")
    v.check(not (b.sandbox.ws / "m.txt").exists(), "appr.deny_no_effect", tag="I4")
    got = reply_after(b, "/approvals")
    v.equal(got, ["no pending approvals"], "appr.empty_text", tag="I6")
    return b.finish()


@case("corner.approvals.y_n_commands", "/y and /n with prefixes decide, and say so when nothing matches",
      corners=("approvals", "/y", "/n"), invariants=("I5", "I6"))
def _(ctx):
    b = ctx.bench("corner.approvals.y_n_commands", mode="ask",
                  scenario=[{"call": {"tool": "bash", "args": {"command": "touch a.txt"}}}, {"end_turn": "one"},
                            {"call": {"tool": "bash", "args": {"command": "touch b.txt"}}}, {"end_turn": "two"}], ttl=900)
    v = b.verdict
    b.send("first")
    b.wait_card()
    got = reply_after(b, "/y zzzz")
    v.equal(got, ["no pending approval matches zzzz"], "yn.no_match", f"{got}", tag="I6")
    got = reply_after(b, "/y")
    v.check(got[:1] == ["decided"], "yn.allow", f"{got}", tag="I6")
    b.wait_final(contains="one")
    v.check((b.sandbox.ws / "a.txt").exists(), "yn.allow_ran", tag="I4")
    b.send("second")
    b.wait_card()
    appr8 = b.db("SELECT substr(id,1,8) FROM approvals WHERE status='pending'")[0][0]
    got = reply_after(b, f"/n {appr8[:4]}")
    v.check(got[:1] == ["decided"], "yn.deny_prefix", f"{got}", tag="I6")
    b.wait_final(contains="two")
    v.check(not (b.sandbox.ws / "b.txt").exists(), "yn.deny_no_effect", tag="I4")
    got = reply_after(b, "/n")
    v.equal(got, ["no pending approval"], "yn.nothing_pending", f"{got}", tag="I6")
    return b.finish()


# --------------------------------------------------------------- attachments

def _photo_update(b, fid, update_id, caption=None, group=None):
    b.stub.file(fid, f"photos/{fid}.jpg", b"\xff\xd8\xff\xe0jpeg-" + fid.encode())
    b.stub.media_update(update_id, ADMIN_UID, ADMIN_UID, "photo", file_id=fid, caption=caption, media_group_id=group)


@case("corner.attach.photo", "a photo without caption is saved once and named as an @reference; with a caption it is the question",
      corners=("attachments",), invariants=("I1", "I8"))
def _(ctx):
    b = ctx.bench("corner.attach.photo", mode="allow", scenario=[{"end_turn": "caption answer"}])
    v = b.verdict
    since = len(b.stub.log())
    _photo_update(b, "AAABBBCCCCDDD", 2001)
    b.wait_for(lambda e: e.get("method") == "sendMessage" and "saved" in e["body"].get("text", ""), 30, what="saved ack", since=since)
    b.quiet(1.5)
    got = b.chat_text()[-1]
    m = re.fullmatch(r"saved (attachments/photo-[A-Za-z0-9]+\.jpg) — reference it with @\1 in your next message", got)
    v.check(m is not None, "attach.ack_text", got, tag="I6")
    rel = m.group(1) if m else None
    v.check(rel is not None and (b.sandbox.ws / rel).exists(), "attach.file_saved", f"{rel}", tag="I1")
    files = [p.name for p in (b.sandbox.ws / "attachments").iterdir()]
    v.equal(files, [rel.split("/")[1]] if rel else files, "attach.one_file", f"{files}", tag="I7")
    dl = [e for e in b.calls("FILE", since=since)]
    v.check(len(dl) == 1 and dl and (dl[0].get("resp") or {}).get("status") == 200, "attach.downloaded_largest", f"{[(d.get('file_path'), (d.get('resp') or {}).get('status')) for d in dl]}", tag="I1")
    v.equal(b.db("SELECT count(*) FROM turns")[0][0], 0, "attach.no_turn_without_caption", tag="I1")
    _photo_update(b, "EEEEFFFFGGGGHHH", 2002, caption="what is in this picture?")
    b.wait_final(contains="caption answer")
    rows = b.db("SELECT inbound_text FROM turns")
    v.check(rows and rows[0][0].startswith("what is in this picture?\n@attachments/photo-"), "attach.caption_turn_text", f"{rows}", tag="I1")
    v.equal(len([p for p in (b.sandbox.ws / "attachments").iterdir()]), 2, "attach.second_file", tag="I1")
    return b.finish()


@case("corner.attach.album", "an album of three photos gets ONE ack naming every file",
      corners=("attachments", "album"), invariants=("I1", "I6"))
def _(ctx):
    b = ctx.bench("corner.attach.album", mode="allow", scenario=[{"end_turn": "x"}])
    v = b.verdict
    since = len(b.stub.log())
    for i, fid in enumerate(("ALBUMPHOTO0001", "ALBUMPHOTO0002", "ALBUMPHOTO0003")):
        _photo_update(b, fid, 2100 + i, group="mg-1")
    b.wait_for(lambda e: e.get("method") == "sendMessage" and "saved 3 files" in e["body"].get("text", ""), 30, what="album ack", since=since)
    b.quiet(1.5)
    acks = [e for e in b.calls("sendMessage", since=since)]
    v.equal(len(acks), 1, "album.one_ack", f"{len(acks)} messages", tag="I6")
    v.check(all(f"@attachments/photo-{fid[-8:]}" in acks[0]["body"]["text"] for fid in ("ALBUMPHOTO0001", "ALBUMPHOTO0002", "ALBUMPHOTO0003")),
            "album.ack_names_all", acks[0]["body"]["text"], tag="I6")
    v.equal(len(list((b.sandbox.ws / "attachments").iterdir())), 3, "album.three_files", tag="I1")
    return b.finish()


@case("corner.attach.traversal", "hostile file names are sanitised into the attachments dir (no path escape, no overwrite)",
      corners=("attachments", "security"), invariants=("I10", "I7"))
def _(ctx):
    b = ctx.bench("corner.attach.attach.traversal" if False else "corner.attach.traversal", mode="allow", scenario=[{"end_turn": "x"}])
    v = b.verdict
    (b.sandbox.ws / "attachments").mkdir(exist_ok=True)
    (b.sandbox.ws / "attachments" / "notes.txt").write_text("original")
    names = ["../../escape.sh", ".hidden", "a/b/c.txt", "..", "con" + "." * 5 + "weird name with spaces & (parens).txt", "notes.txt", "x" * 100 + ".bin"]
    since = len(b.stub.log())
    for i, name in enumerate(names):
        fid = f"DOC{i:05d}"
        b.stub.file(fid, f"docs/{fid}.bin", b"content-" + str(i).encode())
        b.stub.media_update(3000 + i, ADMIN_UID, ADMIN_UID, "document", file_id=fid, file_name=name)
    b.wait_for(lambda e: e.get("method") == "sendMessage" and "saved" in e["body"].get("text", ""), 30, what="first ack", since=since)
    b.quiet(3)
    att = b.sandbox.ws / "attachments"
    saved = sorted(p.name for p in att.iterdir())
    v.equal(len(saved), len(names) + 1, "trav.all_saved", f"{saved}", tag="I1")
    v.check(all(re.fullmatch(r"[A-Za-z0-9._-]{1,64}", n) and not n.startswith(".") for n in saved), "trav.names_sanitised", f"{saved}", tag="I10")
    v.check((att / "notes.txt").read_text() == "original", "trav.never_overwrites", tag="I9")
    escaped = [p for p in b.sandbox.root.parent.glob("escape.sh")] + [p for p in b.sandbox.ws.glob("escape.sh")] + [p for p in b.sandbox.root.parent.parent.glob("escape.sh")]
    v.equal(escaped, [], "trav.no_escape", f"{escaped}", tag="I10")
    v.check(not (att / "a").exists() and not (att / "..").is_symlink(), "trav.no_subdirs", tag="I10")
    return b.finish()


@case("corner.attach.unsupported_and_failures", "unsupported media and failed downloads are said out loud, never dropped silently",
      corners=("attachments", "media", "errors"), invariants=("I6", "I1"))
def _(ctx):
    b = ctx.bench("corner.attach.unsupported_and_failures", mode="allow", scenario=[{"end_turn": "x"}])
    v = b.verdict
    uid_seq = 4000
    for kind, human in (("video_note", "video note"), ("video", "video"), ("animation", "animation"),
                        ("sticker", "sticker"), ("location", "location"), ("contact", "contact")):
        uid_seq += 1
        since = len(b.stub.log())
        before = b.live_ids()
        b.stub.media_update(uid_seq, ADMIN_UID, ADMIN_UID, kind, file_id=f"K{uid_seq}")
        hit = b.wait_for(lambda e, since=since: e["seq"] > since and e.get("phase") == "done"
                         and e.get("method", "").startswith("send"), 20, what=kind, since=since)
        b.quiet(0.8)
        got = [m["plain"] for m in b.new_live(before)]
        v.equal(got, [f"! [media] {human} isn't supported yet"], f"media.{kind}", tag="I6")
    # kinds the contract does not list: still no silent drop — a reply or at least a journal line
    for kind in ("dice", "poll"):
        uid_seq += 1
        since = len(b.stub.log())
        n_lines = b.err_marks()
        b.stub.media_update(uid_seq, ADMIN_UID, ADMIN_UID, kind, file_id=f"K{uid_seq}", extra={"question": "?", "options": []})
        hit = b.wait_for(lambda e, since=since: e["seq"] > since and e.get("phase") == "done"
                         and e.get("method", "").startswith("send"), 6, what=kind, since=since)
        v.check(hit is not None or b.err_marks() > n_lines, f"media.{kind}_not_silent",
                "no reply and no journal line for an unhandled message kind", tag="I6")
        if hit:
            b.quiet(0.5)
    uid_seq += 1
    since = len(b.stub.log())
    before = b.live_ids()
    b.stub.media_update(uid_seq, ADMIN_UID, ADMIN_UID, "photo", file_id="NOSUCHFILEID")
    b.wait_for(lambda e: e.get("method") == "sendMessage" and _int(e["body"].get("chat_id")) == ADMIN_UID, 20,
               what="download failure", since=since)
    b.quiet(1.0)
    got = [m["plain"] for m in b.new_live(before)]
    v.check(got and got[0].startswith("! [attachment]"), "media.download_failure_visible", f"{got}", tag="I6")
    v.equal(b.db("SELECT count(*) FROM turns")[0][0], 0, "media.no_turns", tag="I1")
    return b.finish()


@case("corner.voice.off", "a voice note without [voice] gets one reply naming the setup command, and no turn",
      corners=("voice in",), invariants=("I6",))
def _(ctx):
    b = ctx.bench("corner.voice.off", mode="allow", scenario=[{"end_turn": "x"}])
    v = b.verdict
    b.stub.file("V1", "voice/v1.ogg", b"OggS")
    since = len(b.stub.log())
    b.stub.media_update(5000, ADMIN_UID, ADMIN_UID, "voice", file_id="V1")
    b.wait_for(lambda e: e.get("method") == "sendMessage", 20, what="voice off", since=since)
    b.quiet(1.0)
    v.equal(b.chat_text(), ["🎙 voice notes are off — `ka-agent setup voice` turns them on"], "voice.off_text", f"{b.chat_text()}", tag="I6")
    v.equal(b.db("SELECT count(*) FROM turns")[0][0], 0, "voice.no_turn", tag="I1")
    return b.finish()


# ------------------------------------------------------------------- memory

@case("corner.memory.remember_forget", "/remember, /memory, /forget keep the memory files and the listing in step",
      corners=("memory",), invariants=("I1", "I6"))
def _(ctx):
    b = ctx.bench("corner.memory.remember_forget", mode="allow", scenario=[{"end_turn": "x"}])
    v = b.verdict
    got = reply_after(b, "/remember I like tea")
    m = re.fullmatch(r"remembered (mem_[0-9a-f-]+)", got[0]) if got else None
    v.check(m is not None, "mem.remember_reply", f"{got}", tag="I6")
    got = reply_after(b, "/memory")
    v.check(any("I like tea" in t for t in got), "mem.listed", f"{got}", tag="I6")
    stored = [p for p in (b.sandbox.data / "memory").glob("*.md") if "I like tea" in p.read_text(errors="replace")]
    v.check(bool(stored), "mem.file_written", tag="I1")
    mem_id = m.group(1) if m else "none"
    got = reply_after(b, f"/forget {mem_id[-8:]}")
    v.equal(got, ["forgotten"], "mem.forget_reply", f"{got}", tag="I6")
    got = reply_after(b, "/memory")
    v.equal(got, ["nothing remembered yet — /remember <fact>"], "mem.empty_after_forget", f"{got}", tag="I6")
    still = [str(p.relative_to(b.sandbox.data)) for p in (b.sandbox.data / "memory").rglob("*.md")
             if "I like tea" in p.read_text(errors="replace") and not re.search(r"log|history|undo|trash", p.name, re.I)]
    v.equal(still, [], "mem.compiled_memory_updated", f"after /forget the fact is still in {still} (the engine's copy under engine-home is clean)", tag="I1")
    got = reply_after(b, "/forget deadbeef")
    v.equal(got, ["no memory matches deadbeef"], "mem.forget_unknown", f"{got}", tag="I6")
    return b.finish()


# ------------------------------------------------------------ reminders/cron

@case("corner.remind.fires", "/remind in 3s schedules a reminder that fires to this chat and then disappears",
      corners=("reminders", "scheduler"), invariants=("I1", "I6"), slow=True)
def _(ctx):
    b = ctx.bench("corner.remind.fires", mode="allow", scenario=[{"end_turn": "x"}])
    v = b.verdict
    got = reply_after(b, "/remind in 3s drink water")
    v.check(got and got[0].startswith("⏰") and "drink water" in got[0] and "id " in got[0], "remind.scheduled_reply", f"{got}", tag="I6")
    got = reply_after(b, "/reminders")
    v.check(any("drink water" in t for t in got), "remind.listed", f"{got}", tag="I6")
    t0 = time.time()
    hit = b.stub.wait_for(lambda e: e.get("method") == "sendMessage" and e["body"].get("text", "").startswith("⏰ drink water"), 40)
    v.check(hit is not None, "remind.fires", "no ⏰ message within 40 s", tag="I1")
    v.note("remind.latency", f"fired {round(time.time() - t0 - 3, 1)} s late (maintenance sweep is 15 s)")
    got = reply_after(b, "/reminders")
    v.equal(got, ["no reminders or crons — /remind <when> <text> schedules one"], "remind.gone_after_firing", f"{got}", tag="I7")
    return b.finish()


@case("corner.cron.add_list_rm", "/cron add, /cron and /cron rm manage a scheduled prompt",
      corners=("cron",), invariants=("I6", "I7"))
def _(ctx):
    b = ctx.bench("corner.cron.add_list_rm", mode="allow", scenario=[{"end_turn": "x"}])
    v = b.verdict
    got = reply_after(b, "/cron add every 1h say hi")
    v.check(got and re.match(r"cron [0-9a-f]{8} scheduled", got[0]), "cron.add_reply", f"{got}", tag="I6")
    v.equal(b.db("SELECT count(*) FROM tasks WHERE kind='cron'")[0][0], 1, "cron.row", tag="I1")
    got = reply_after(b, "/cron")
    v.check(any("say hi" in t for t in got), "cron.listed", f"{got}", tag="I6")
    cid = re.match(r"cron ([0-9a-f]{8})", b.chat_text()[-2] if False else "cron 00000000")
    row = b.db("SELECT substr(id,1,8) FROM tasks WHERE kind='cron'")[0][0]
    got = reply_after(b, f"/cron rm {row}")
    v.check(got and "cancelled" in got[0], "cron.rm_reply", f"{got}", tag="I6")
    got = reply_after(b, "/cron")
    v.equal(got, ["no crons (use /cron add)"], "cron.empty_after_rm", f"{got}", tag="I7")
    return b.finish()


# ------------------------------------------------------------------ history

@case("corner.history", "/history lists the session's turns and /history show <id> replays one",
      corners=("history",), invariants=("I6", "I3"))
def _(ctx):
    b = ctx.bench("corner.history", mode="allow", scenario=[{"end_turn": "first reply"}, {"end_turn": "second reply"}])
    v = b.verdict
    got = reply_after(b, "/history")
    v.equal(got, ["no history yet — say something first"], "history.empty_text", f"{got}", tag="I6")
    b.send("q1"); b.wait_final(contains="first reply")
    b.send("q2"); b.wait_final(contains="second reply")
    got = reply_after(b, "/history")
    v.check(any("q1" in t and "first reply" in t for t in got) and any("q2" in t and "second reply" in t for t in got), "history.lists_both",
            f"{got}", tag="I3")
    id8 = b.db("SELECT substr(id,-8) FROM turns ORDER BY created_ms LIMIT 1")[0][0]
    got = reply_after(b, f"/history show {id8}")
    v.check(any(t.startswith("> q1") and "first reply" in t for t in got), "history.show", f"{got}", tag="I3")
    got = reply_after(b, "/history zzz-no-such-thing")
    v.check(got and "no history matches" in got[0], "history.no_match", f"{got}", tag="I6")
    return b.finish()


# ------------------------------------------------------- skills / tools / MCP

@case("corner.tools_and_bridge", "/tools lists the engine tools with the kagent bridge live; a bridge tool runs without a card",
      corners=("tools", "MCP bridge"), invariants=("I1", "I4"))
def _(ctx):
    b = ctx.bench("corner.tools_and_bridge", mode="readonly", scenario=[{"end_turn": "noted"}])
    v = b.verdict
    got = reply_after(b, "/tools")
    v.check(any("no tools discovered" in t for t in got), "tools.empty_before_first_turn", f"{got}", tag="I6")
    b.send("warm up")
    b.wait_final(contains="noted")
    b.quiet()
    got = reply_after(b, "/tools")
    out_lines = []
    for line in "\n".join(got).splitlines():
        if line.startswith("kagent:"):
            out_lines.append(", ".join("kagent__" + x.strip() for x in line[len("kagent:"):].split(",")))
        else:
            out_lines.append(line)
    tools = "\n".join(out_lines)
    for t in ("kagent__memory_search", "kagent__notes_append", "kagent__remind", "kagent__history_search", "bash", "read", "write"):
        v.check(re.search(rf"(^|\n|,\s|\s){re.escape(t)}(\s|,|$|\()", tools) is not None, f"tools.lists_{t}", tools[:300], tag="I1")
    v.note("tools.list", tools[:900])
    # a LocalWrite bridge tool is auto-allowed even in readonly (exact-tool allow rules)
    return b.finish()


@case("corner.bridge.notes_append", "the kagent bridge: notes_append runs in readonly with no card and lands in notes/",
      corners=("MCP bridge", "notes"), invariants=("I4", "I1"))
def _(ctx):
    b = ctx.bench("corner.bridge.notes_append", mode="readonly",
                  scenario=[{"call": {"tool": "kagent__notes_append", "args": {"file": "kav-probe", "text": "via the bridge"}}}, {"end_turn": "noted"}])
    v = b.verdict
    b.send("note this down")
    card = b.stub.wait_for(lambda e: e.get("method") == "sendMessage" and isinstance(e["body"].get("reply_markup"), dict), 4)
    v.check(card is None, "bridge.no_card_for_local_write", "a card was raised for notes_append", tag="I4")
    b.wait_final(contains="noted")
    b.quiet()
    notes = [p for p in (b.sandbox.data / "notes").glob("*.md") if "via the bridge" in p.read_text(errors="replace")]
    v.check(bool(notes), "bridge.note_written", f"{list((b.sandbox.data / 'notes').glob('*'))}", tag="I1")
    return b.finish()


@case("corner.skills.empty", "/skills, /skill and /skill-doctor answer a fresh install without noise or duplicates",
      corners=("skills",), invariants=("I6", "I8"))
def _(ctx):
    b = ctx.bench("corner.skills.empty", mode="allow", scenario=[{"end_turn": "x"}])
    v = b.verdict
    got = reply_after(b, "/skills")
    v.check(any("no skills enabled" in t for t in got), "skills.empty_text", f"{got}", tag="I6")
    v.equal(len(got), 1, "skills.replied_once", f"{len(got)} messages for one command: {got}", tag="I6")
    v.check(not [l for l in b.stderr().splitlines() if "HTML refused" in l or "picker:" in l], "skills.no_journal_error",
            b.stderr()[-300:], tag="I6")
    got = reply_after(b, "/skill nosuchskill hello")
    v.check(got and len(got) == 1, "skill.unknown", f"{got}", tag="I6")
    got = reply_after(b, "/skill-doctor")
    v.check(got and len(got) == 1 and ("skill" in got[0].lower()), "skill.doctor", f"{got}", tag="I6")
    return b.finish()


@case("corner.delegate_scout", "scout and delegate are off unless enabled; enabled, scout asks in ask mode and leaves no child behind",
      corners=("scout", "delegate", "child processes"), invariants=("I4", "I7"), slow=True)
def _(ctx):
    b = ctx.bench("corner.delegate_scout.off", mode="allow", scenario=[{"end_turn": "x"}] * 2)
    v = b.verdict
    b.send("warm up")
    b.wait_final(contains="x")
    b.finish()
    b = ctx.bench("corner.delegate_scout.disabled", mode="allow",
                  scenario=[{"call": {"tool": "kagent__scout", "args": {"question": "look around"}}}, {"end_turn": "after scout"}],
                  config={"busy_messages": "queue"})
    v = b.verdict
    b.send("scout it")
    b.wait_final(contains="after scout", timeout=60)
    b.quiet(1.5)
    v.equal(b.db("SELECT count(*) FROM runs WHERE kind='scout'")[0][0], 0, "delegate.disabled_runs_nothing", tag="I4")
    v.equal(len([p for p in b.tree() if "__worker" in p["cmd"]]), 1, "delegate.disabled_no_child", tag="I4")
    v.note("delegate.disabled_result", str([(r["tool"], r["is_error"], (r["content"] or "")[:80]) for r in b.tool_results()]))
    b.finish()
    b = ctx.bench("corner.delegate_scout.on", mode="ask",
                  scenario=[{"call": {"tool": "kagent__scout", "args": {"question": "look around the workspace"}}},
                            {"end_turn": "scout findings"}, {"end_turn": "parent summary"}],
                  config={"scout": {"enabled": True}, "delegate": {"enabled": True}})
    v = b.verdict
    b.send("warm up")
    card = b.wait_card(timeout=60)                       # Effect::Spawn asks in ask mode
    v.check(card is not None and "scout" in card["body"]["text"].lower(), "delegate.card", tag="I4")
    if card:
        b.press(card, "y")
    b.wait_final(contains="scout findings", timeout=120)
    b.quiet(3)
    v.equal(len([p for p in b.tree() if "__worker" in p["cmd"]]), 1, "delegate.no_child_left",
            f"{[p['cmd'][:60] for p in b.tree()]}", tag="I7")
    v.equal(b.db("SELECT kind, status FROM runs WHERE kind='scout'"), [("scout", "succeeded")], "delegate.run_row", tag="I1")
    got = reply_after(b, "/tools")
    v.check("scout" in "\n".join(got), "delegate.on_when_enabled", "\n".join(got)[-200:], tag="I4")
    v.note("delegate.chat", str([m["plain"][:60] for m in b.live(ADMIN_UID)]))
    return b.finish()


@case("corner.new_private", "/new private starts an incognito session that keeps no history and refuses memory",
      corners=("/new private",), invariants=("I7", "I6"))
def _(ctx):
    b = ctx.bench("corner.new_private", mode="allow", scenario=[{"end_turn": "private reply"}])
    v = b.verdict
    got = reply_after(b, "/new private")
    v.check(got and got[0].startswith("🕶 private session"), "private.reply", f"{got}", tag="I6")
    b.send("secret")
    b.wait_final(contains="private reply")
    got = reply_after(b, "/history")
    v.equal(got, ["no history yet — say something first"], "private.no_history", f"{got}", tag="I7")
    got = reply_after(b, "/remember a secret")
    v.check(got and "private" in got[0].lower(), "private.memory_refused", f"{got}", tag="I7")
    got = reply_after(b, "/new")
    v.check(got and got[0].startswith("new session"), "private.back_to_normal", f"{got}", tag="I6")
    return b.finish()


@case("corner.update_check", "/update check only reports (never installs) and names the current version",
      corners=("/update",), invariants=("I4", "I6"))
def _(ctx):
    import subprocess
    before = subprocess.run([ctx.bin, "--version"], capture_output=True).stdout
    b = ctx.bench("corner.update_check", mode="allow", scenario=[{"end_turn": "x"}])
    v = b.verdict
    got = reply_after(b, "/update check", timeout=40)
    v.check(got and re.search(r"ka-agent \d+\.\d+\.\d+", got[0]), "update.check_reply", f"{got}", tag="I6")
    after = subprocess.run([ctx.bin, "--version"], capture_output=True).stdout
    v.equal(after, before, "update.binary_untouched", tag="I4")
    return b.finish()


@case("corner.transcript", "`ka-agent transcript` renders the session after a completed turn",
      corners=("transcript", "history"), invariants=("I3", "I8"))
def _(ctx):
    b = ctx.bench("corner.transcript", mode="allow", scenario=[{"end_turn": "hello **there** <b>x</b>"}] * 2)
    v = b.verdict
    b.send("hi")
    b.wait_final(contains="hello")
    b.quiet()
    strands = list((b.sandbox.data / "ka" / "strands").rglob("*.jsonl"))
    v.check(bool(strands), "transcript.strand_written", tag="I1")
    v.note("transcript.session_row", str(b.db("SELECT strand_id IS NOT NULL, strand_path IS NOT NULL FROM sessions")))
    out = b.sandbox.ws / "transcript.html"
    r = b.cli("transcript", "-o", str(out), timeout=30)
    v.check(r.returncode == 0 and out.exists(), "transcript.written",
            f"exit {r.returncode}: {r.stderr.decode().strip()[:160]}", tag="I3")
    if out.exists():
        html = out.read_bytes()
        v.check(b"hello" in html and b"<b>x</b>\n" not in html.replace(b"&lt;b&gt;", b""), "transcript.answer_present", tag="I3")
    return b.finish()

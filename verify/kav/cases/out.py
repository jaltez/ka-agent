"""Output: legibility, escaping, chunking and entities on every surface.
The stub parses Telegram HTML exactly like the server does, so ``plain`` is
what the phone renders and any ``findings`` are markup Telegram would refuse."""
import json
import re
import time

from kav.bench import ADMIN_UID, u16
from kav.registry import case

PARAS = [f"P{i:03d} " + ("lorem ipsum dolor sit amet consectetur " * 6).strip() for i in range(1, 41)]
LONG = "\n\n".join(PARAS)


@case("out.long_answer_chunks", "a 12k-char answer arrives as ordered, lossless, paragraph-aligned chunks",
      corners=("chunking",), invariants=("I1", "I8"))
def _(ctx):
    b = ctx.bench("out.long_answer_chunks", mode="allow", scenario=[{"text": LONG}])
    v = b.verdict
    b.send("long one")
    b.wait_final(contains="P040")
    b.quiet()
    sends = [e for e in b.calls("sendMessage")]
    texts = [e["body"]["text"] for e in sends]
    v.check(len(texts) >= 3, "chunks.count", f"{len(texts)} messages for {len(LONG)} chars", tag="I8")
    v.check(all(len(t) <= 3800 for t in texts[:-1]) and all(u16(t) <= 4096 for t in texts), "chunks.caps",
            f"{[len(t) for t in texts]}", tag="I8")
    joined = "".join(texts)
    v.equal(joined.replace("\n\n", ""), LONG.replace("\n\n", ""), "chunks.lossless", tag="I1")
    # every cut falls on a paragraph boundary: each chunk starts with a Pnnn id
    v.check(all(re.match(r"^P\d{3} ", t) for t in texts), "chunks.paragraph_aligned", f"{[t[:12] for t in texts]}", tag="I8")
    ts = [e["t"] for e in sends]
    gaps = [round(ts[i + 1] - ts[i], 2) for i in range(len(ts) - 1)]
    v.check(all(g >= 0.9 for g in gaps), "chunks.spaced_1s", f"gaps={gaps}", tag="I8")
    ob = b.db("SELECT chunk_index, status, length(text) FROM outbox ORDER BY chunk_index")
    v.equal([int(r[0]) for r in ob], list(range(len(texts))), "chunks.outbox_indexes", tag="I1")
    v.check(all(r[1] == "sent" for r in ob), "chunks.outbox_sent", f"{ob}", tag="I1")
    v.equal(b.chat_text(), [re.sub(r"<[^>]+>", "", t) for t in texts], "chunks.plain_matches_html", tag="I8")
    b.html_ok()
    return b.finish()


@case("out.unbalanced_fence", "an unterminated ``` fence is closed in the delivered message",
      corners=("chunking", "code"), invariants=("I8",))
def _(ctx):
    b = ctx.bench("out.unbalanced_fence", mode="allow", scenario=[{"text": "before\n\n```python\nprint(1)\n"}])
    v = b.verdict
    b.send("go")
    b.wait_final(contains="before")
    b.quiet()
    text = b.calls("sendMessage")[0]["body"]["text"]
    v.check("<pre>" in text and text.count("<pre>") == text.count("</pre>"), "fence.balanced", text, tag="I8")
    # the prose stays prose and the code stays code: `before` outside, `print(1)` inside
    ok = "before" in text and "print(1)" in text and "<pre" in text \
        and text.index("before") < text.index("<pre") < text.index("print(1)")
    v.check(ok, "fence.code_inside_block", f"sent: {text!r}", tag="I8")
    # nothing added to what the model wrote: the prose, then the code, and no
    # fence line of the surface's own (the renderer's block replaces the marker)
    v.equal([m["plain"] for m in b.live()], ["before\n\nprint(1)\n"], "fence.no_stray_fence_line",
            f"chat shows {b.chat_text()}", tag="I8")
    b.html_ok()
    return b.finish()


@case("out.unicode", "emoji, CJK, RTL and combining marks survive as valid, lossless entities",
      corners=("unicode",), invariants=("I8",))
def _(ctx):
    src = ("👨‍👩‍👧‍👦 family · 中文测试 · مرحبا بالعالم · café naïve · áé · 🇪🇸🇯🇵 · "
           "**bold 中文** and `código` · tab\there · line1\nline2")
    b = ctx.bench("out.unicode", mode="allow", scenario=[{"text": src}])
    v = b.verdict
    b.send("unicode")
    b.wait_final(contains="family")
    b.quiet()
    plain = b.chat_text()[0]
    want = src.replace("**", "").replace("`", "")
    v.equal(plain, want, "unicode.plain_lossless", tag="I8")
    ents = b.live()[0]["entities"]
    bold = [e for e in ents if e["type"] == "bold"]
    v.check(len(bold) == 1 and bold[0]["length"] == u16("bold 中文"), "unicode.entity_offsets_utf16",
            f"{bold} / {ents}", tag="I8")
    b.html_ok()
    return b.finish()


@case("out.html_injection", "raw HTML in an answer is shown literally on Telegram (never markup)",
      corners=("escaping",), invariants=("I8", "I10"))
def _(ctx):
    src = '<script>alert(1)</script> <img src=x onerror=alert(2)> <b>bold?</b> &lt;entity&gt; & "q" <a href="javascript:x">z</a>'
    b = ctx.bench("out.html_injection", mode="allow", scenario=[{"text": src}])
    v = b.verdict
    b.send("html")
    b.wait_final(contains="alert")
    b.quiet()
    text = b.calls("sendMessage")[0]["body"]["text"]
    v.check("<script>" not in text and "<img" not in text, "escape.no_live_tags", text, tag="I8")
    v.equal(b.chat_text()[0], src, "escape.literal_plain", tag="I8")
    ents = b.live()[0]["entities"]
    v.check(not any(e["type"] in ("bold", "text_link") for e in ents), "escape.no_smuggled_entities", f"{ents}", tag="I8")
    b.html_ok()
    return b.finish()


@case("out.html_injection_web_terminal", "raw HTML in an answer is inert in the web panel, the transcript and the terminal",
      corners=("escaping", "web", "terminal", "transcript"), invariants=("I8", "I10"))
def _(ctx):
    src = '<script>alert(1)</script> <img src=x onerror=alert(2)> **md**'
    b = ctx.bench("out.html_injection_web_terminal", mode="allow", web=True, scenario=[{"text": src}])
    v = b.verdict
    term = b.chat()
    term.wait(r"(?i)(awake|idle|session)", 20)
    b.send("html")
    b.wait_final(contains="alert")
    v.check(term.wait(r"<script>alert\(1\)</script>", 20) is not None, "escape.terminal_literal",
            repr(term.text()[-300:]), tag="I8")
    term.send("/quit\r")
    w = b.web_login()
    if w:
        for path in ("/", "/history", "/status"):
            st, _, html, _ = w.request("GET", path)
            v.check(st == 200 and b"<script>alert(1)</script>" not in html and b"<img src=x onerror" not in html,
                    f"escape.web_{path.strip('/')}", f"status {st}, raw tag present", tag="I8")
            if path == "/history":
                v.check(b"alert(1)" in html, "escape.web_history_keeps_text", "answer missing from /history", tag="I3")
    out = b.sandbox.ws / "transcript.html"
    r = b.cli("transcript", "-o", str(out), timeout=30)
    v.check(r.returncode == 0 and out.exists(), "escape.transcript_written", r.stderr.decode()[-200:], tag="I8")
    if out.exists():
        html = out.read_bytes()
        v.check(b"<script>alert(1)</script>" not in html and b"alert(1)" in html, "escape.transcript_inert", tag="I8")
    return b.finish()


@case("out.pickers_keyboard_limits", "every inline keyboard the phone can show respects Telegram's button limits",
      corners=("pickers", "approval card"), invariants=("I8",))
def _(ctx):
    b = ctx.bench("out.pickers_keyboard_limits", mode="allow", scenario=[{"end_turn": "ok"}] * 6, ttl=900)
    v = b.verdict
    b.send("/remember I like tea")
    b.quiet()
    for cmd in ("/mode", "/effort", "/model", "/approvals", "/queue", "/forget", "/skills", "/history"):
        n = len(b.stub.log())
        b.send(cmd)
        b.quiet(1.0)
        cards = [e for e in b.calls("sendMessage", since=n) if isinstance(e["body"].get("reply_markup"), dict)]
        if not cards:
            v.note("pickers.no_card", f"{cmd} answered in plain text: {[e['body'].get('text', '')[:60] for e in b.calls('sendMessage', since=n)]}")
            continue
        for c in cards:
            kb = c["body"]["reply_markup"].get("inline_keyboard") or []
            flat = [x for row in kb for x in row]
            v.check(all(1 <= len(x.get("text", "")) <= 64 for x in flat), f"pickers.{cmd[1:]}.button_text", tag="I8")
            v.check(all(1 <= len(x.get("callback_data", "").encode()) <= 64 and x["callback_data"].isascii()
                        for x in flat if "callback_data" in x), f"pickers.{cmd[1:]}.callback_data",
                    f"{[x.get('callback_data') for x in flat]}", tag="I8")
            v.check(all(len(row) <= 8 for row in kb), f"pickers.{cmd[1:]}.row_width", tag="I8")
            v.check(u16(c["body"]["text"]) <= 4096, f"pickers.{cmd[1:]}.card_length", tag="I8")
    b.html_ok()
    return b.finish()


@case("out.draft_streaming", "drafts are throttled, capped, and always a prefix of the final answer",
      corners=("streaming", "drafts"), invariants=("I1", "I8"))
def _(ctx):
    steps = []
    for i in range(6):
        steps += [{"sleep_ms": 700}, {"text": f"Part {i} of the streamed answer with enough words to pass the draft threshold. "}]
    b = ctx.bench("out.draft_streaming", mode="allow", scenario=steps)
    v = b.verdict
    b.send("stream")
    b.wait_final(contains="Part 5")
    b.quiet()
    drafts = [e for e in b.calls("sendMessageDraft")]
    finals = [e["body"]["text"] for e in b.calls("sendMessage")]
    v.equal(len(finals), 1, "drafts.one_final", tag="I1")
    ts = [e["t"] for e in drafts]
    gaps = [round(ts[i + 1] - ts[i], 2) for i in range(len(ts) - 1)]
    v.check(all(g >= 0.9 for g in gaps), "drafts.throttled_1ps", f"gaps={gaps}", tag="I8")
    v.check(all(len(e["body"]["text"]) <= 4095 for e in drafts), "drafts.cap", tag="I8")
    v.check(all(finals[0].startswith(e["body"]["text"]) for e in drafts), "drafts.prefix_of_final", tag="I1")
    v.equal(len({e["body"]["draft_id"] for e in drafts}), 1, "drafts.stable_draft_id", tag="I1")
    b.verdict.note("drafts.count", f"{len(drafts)} drafts, first text {drafts[0]['body']['text'][:50]!r}" if drafts else "no drafts")
    return b.finish()


@case("out.voice_out", "a single-chunk answer is spoken: TTS input is Markdown-stripped, sent as one voice note",
      corners=("voice out",), invariants=("I8", "I1"))
def _(ctx):
    b = ctx.bench("out.voice_out", mode="allow", scenario=[{"text": "# Title\n\n- bullet one\n- **bold** item\n\nsee [ka](https://example.com).\n\n```js\nconsole.log(1)\n```"}],
                  autostart=False, config={"voice": {"provider": "local", "base_url": "{STUB}", "model": "whisper-1",
                                                     "out": True, "out_model": "tts-1", "out_voice": "alloy"}})
    b.sandbox.config_path.write_text(b.sandbox.config_path.read_text().replace("{STUB}", b.stub.base))
    b.start()
    v = b.verdict
    b.send("speak")
    b.stub.wait_for(lambda e: e.get("method") == "sendVoice", 40)
    b.quiet(2.5)
    tts = [e for e in b.calls("VOICE_TTS")]
    v.check(len(tts) == 1, "voice.one_tts_request", f"{len(tts)}", tag="I1")
    if tts:
        body = tts[0]["body"]
        v.equal(body.get("model"), "tts-1", "voice.model", tag="I8")
        v.equal(body.get("response_format"), "opus", "voice.format", tag="I8")
        v.equal(body.get("input"), "Title\nbullet one\nbold item\n\nsee ka.\nconsole.log(1)", "voice.speech_text_stripped", tag="I8")
    voices = [e for e in b.calls("sendVoice")]
    texts = [e for e in b.calls("sendMessage")]
    v.check(len(voices) == 1 and not texts, "voice.sent_as_voice_not_text", f"sendVoice={len(voices)} sendMessage={len(texts)} {[x['body'].get('text') for x in texts]}", tag="I1")
    if voices:
        files = voices[0].get("files") or []
        v.check(len(files) == 1 and files[0]["name"] == "voice" and files[0]["filename"] == "reply.ogg"
                and files[0]["content_type"] == "audio/ogg", "voice.multipart_shape", f"{files}", tag="I8")
        v.check(not voices[0]["body"].get("caption"), "voice.no_caption", tag="I8")
    return b.finish()


@case("out.voice_in", "a voice note is transcribed, echoed, and handled as typed text",
      corners=("voice in",), invariants=("I1", "I8"))
def _(ctx):
    b = ctx.bench("out.voice_in", mode="allow", scenario=[{"end_turn": "heard you"}] * 2, autostart=False,
                  config={"voice": {"provider": "local", "base_url": "{STUB}", "model": "whisper-1"}})
    b.sandbox.config_path.write_text(b.sandbox.config_path.read_text().replace("{STUB}", b.stub.base))
    b.start()
    v = b.verdict
    b.stub.file("f1", "voice/file_1.ogg", b"OggS" + bytes(100))
    b.stub.media_update(b.next_update_id(), ADMIN_UID, ADMIN_UID, "voice", file_id="f1")
    b.wait_final(contains="heard you")
    b.quiet()
    texts = b.chat_text()
    v.check(any(t.startswith("🎙 “transcribed words from the stub”") for t in texts), "voice.echo", f"{texts}", tag="I8")
    v.equal(b.db("SELECT inbound_text FROM turns"), [("transcribed words from the stub",)], "voice.turn_text", tag="I1")
    stt = [e for e in b.calls("VOICE_STT")]
    v.check(len(stt) == 1 and (stt[0].get("fields") or {}).get("model") == "whisper-1", "voice.stt_request", f"{stt}", tag="I1")
    return b.finish()

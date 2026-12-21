"""Smoke: the harness itself — a clean daemon answers one scripted turn."""
from kav.bench import ADMIN_UID

from kav.registry import case


@case("resp.smoke", "one scripted turn over the stub Bot API", props=("responses",),
      corners=("turn",), invariants=("I1",))
def _(ctx):
    b = ctx.bench("resp.smoke", mode="allow", scenario=[{"text": "Hello from the scripted speaker."}])
    b.send("hi")
    b.wait_final(contains="Hello from the scripted speaker")
    b.quiet()
    v = b.verdict
    texts = b.chat_text()
    v.check(len(texts) == 1 and texts[0] == "Hello from the scripted speaker.", "resp.exact_once",
            f"chat shows {texts}")
    offs = b.db("SELECT value FROM meta WHERE key='telegram.offset'")
    v.check(offs and int(offs[0][0]) == 1002, "resp.offset_persisted", f"telegram.offset={offs} want 1002")
    turns = b.db("SELECT status, stop FROM turns")
    v.check(turns == [("done", "done")], "resp.turn_done", f"turns={turns}")
    v.check(b.stdout().count("migrated 1 telegram.allow_user_ids") == 1, "resp.identity_migrated",
            f"stdout: {b.stdout()[:200]!r}")
    return b.finish()

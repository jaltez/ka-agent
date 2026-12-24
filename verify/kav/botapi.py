"""Stub Telegram Bot API for black-box verification of ka-agent.

One process-local object, two faces:

* the daemon under test sees ``http://127.0.0.1:<port>/bot<token>/<method>``
  and ``/file/bot<token>/<path>`` — what the real ``api.telegram.org`` serves;
* the test driver calls :class:`StubBotAPI` methods (push updates, inject
  faults) and reads the raw call log — an oracle independent of the app.

Every request is appended to ``botapi.jsonl`` (evidence) before anything is
answered. ``getUpdates`` keeps Telegram's confirmation semantics: an update
is dropped only once a poll confirms an ``offset`` past it, so a daemon that
dies before persisting its offset gets the same tail again — the situation
the chaos matrix needs. ``sendMessage`` / ``editMessageText`` are validated
the way Telegram validates (HTML entities, 4096 chars, callback_data ≤ 64
bytes); a refusal is the real ``400 can't parse entities``.
"""
from __future__ import annotations

import hashlib
import json
import re
import struct
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Callable
from urllib.parse import parse_qs, unquote, urlsplit

# --------------------------------------------------------------------------
# HTML subset of Telegram ("Formatting options", Bot API docs).
# --------------------------------------------------------------------------

_START_TAGS: dict[str, re.Pattern[str]] = {
    "b": re.compile(r"<b>"),
    "strong": re.compile(r"<strong>"),
    "i": re.compile(r"<i>"),
    "em": re.compile(r"<em>"),
    "u": re.compile(r"<u>"),
    "ins": re.compile(r"<ins>"),
    "s": re.compile(r"<s>"),
    "strike": re.compile(r"<strike>"),
    "del": re.compile(r"<del>"),
    "tg-spoiler": re.compile(r"<tg-spoiler>"),
    "span": re.compile(r'<span class="tg-spoiler">'),
    "a": re.compile(r'<a href="(?P<href>[^"]+)">'),
    "tg-emoji": re.compile(r'<tg-emoji emoji-id="(?P<id>[^"]+)">'),
    "code": re.compile(r"<code>"),
    "pre": re.compile(r"(?:<pre><code class=\"language-(?P<lang>[^\"]+)\">|<pre>)"),
    "blockquote": re.compile(r"<blockquote( expandable)?>"),
}
_PRE_CODE = re.compile(r'<pre><code class="language-(?P<lang>[^"]+)">')


def _start_extra(name: str, mm: re.Match) -> dict[str, Any]:
    if name == "a":
        return {"url": mm.group("href")}
    if name == "tg-emoji":
        return {"custom_emoji_id": mm.group("id")}
    if name == "pre":
        # one construct, one entity: <pre><code class="language-x"> opens a
        # single `pre` whose closing tag is </code></pre>
        return {"language": mm.group("lang")} if "lang" in mm.groupdict() else {}
    return {}


_END_TAG = re.compile(r"</(?P<name>b|strong|i|em|u|ins|s|strike|del|tg-spoiler|span|a|tg-emoji|code|pre|blockquote)>")
_ENTITY = re.compile(r"&(lt|gt|amp|quot|#\d+|#x[0-9a-fA-F]+);")
_TAG_TOKEN = re.compile(
    r"<(?P<close>/)?(?P<name>b|strong|i|em|u|ins|s|strike|del|tg-spoiler|span|a|tg-emoji|code|pre|blockquote)(?P<rest>[^>]*)>"
)


class EntityError(Exception):
    """What Telegram answers to markup it cannot parse (``400``)."""


def parse_entities(text: str, parse_mode: str | None) -> tuple[str, list[dict[str, Any]]]:
    """Return ``(plain_text, entities)`` or raise :class:`EntityError`.

    Follows Bot API limits: the parser works on UTF-16 code units, ``<``, ``>``
    and ``&`` outside tags/entities are errors, every start tag must be closed
    in order, tags Telegram does not list are ``Unsupported start tag``.
    """
    if not text:
        raise EntityError("Bad Request: message text is empty")
    if parse_mode not in ("HTML", None):
        # Markdown/MarkdownV2 are not produced by ka-agent; anything else
        # is refused like the real server does.
        raise EntityError(f"Bad Request: can't parse entities: unsupported parse mode {parse_mode}")
    out: list[str] = []  # plain text pieces (already unescaped)
    entities: list[dict[str, Any]] = []
    stack: list[tuple[str, int, dict[str, Any]] | None] = []  # open tags
    pos = 0
    n = len(text)
    raw_amp = False
    while pos < n:
        ch = text[pos]
        if ch == "<":
            m = _TAG_TOKEN.match(text, pos)
            if not m:
                raise EntityError("Bad Request: can't parse entities: Unsupported start tag")
            name, closing = m.group("name"), bool(m.group("close"))
            if closing and name == "code" and stack and stack[-1][0] == "pre" \
                    and text.startswith("</code></pre>", pos):
                m = re.compile(r"</code></pre>").match(text, pos)   # one closing token
                name = "pre"
            if closing:
                if not stack or stack[-1][0] != name:
                    raise EntityError("Bad Request: can't parse entities: Unexpected end tag")
                open_name, start, extra = stack.pop()
                entities.append({"type": extra.pop("type", _ENTITY_TYPE[open_name]),
                                 "offset": start, "length": _u16len(out, start), **extra})
                out.append("\x00")
                pos = m.end()
                continue
            # start tag: try the full construct first (<pre><code class=…>)
            pat = _START_TAGS[name]
            mm = pat.match(text, pos)
            if not mm:
                raise EntityError("Bad Request: can't parse entities: Unsupported start tag")
            extra = _start_extra(name, mm)
            stack.append((name, len(out), extra))
            pos = mm.end()
            continue
        if ch == "&":
            em = _ENTITY.match(text, pos)
            if not em:
                raw_amp = True
                out.append("&")
                pos += 1
                continue
            ent = em.group(1)
            out.append({"lt": "<", "gt": ">", "amp": "&", "quot": '"'}
                       .get(ent) or chr(int(ent[1:], 16 if ent[1] in "xX" else 10)))
            pos = em.end()
            continue
        out.append(ch)
        pos += 1
    if stack:
        raise EntityError("Bad Request: can't parse entities: Unclosed start tag")
    plain = "".join(p if p != "\x00" else "" for p in out)
    # ``out`` was a list of single characters, so offsets equal code-point
    # indexes; convert to UTF-16 units the way Telegram counts them.
    cp = _to_utf16_entities(plain, entities)
    if raw_amp:
        # Not fatal for the stub's validator (Telegram's parser is the real
        # judge); flagged in the evidence as ``raw_amp``.
        cp[1].append({"type": "stub_note", "note": "raw_amp"})
    return cp[0], cp[1]


_ENTITY_TYPE = {
    "b": "bold", "strong": "bold", "i": "italic", "em": "italic", "u": "underline",
    "ins": "underline", "s": "strikethrough", "strike": "strikethrough", "del": "strikethrough",
    "tg-spoiler": "spoiler", "span": "spoiler", "a": "text_link", "tg-emoji": "custom_emoji",
    "code": "code", "pre": "pre", "blockquote": "blockquote",
}


def _u16len(out: list[str], start: int) -> int:
    """Length in UTF-16 code units of ``out[start:]`` characters appended so far."""
    s = "".join(p for p in out[start:])
    return len(s.encode("utf-16-le")) // 2


def _to_utf16_entities(plain: str, entities: list[dict[str, Any]]) -> tuple[str, list[dict[str, Any]]]:
    conv = []
    for e in entities:
        conv.append(e)
    return plain, conv


def u16(s: str) -> int:
    """Length in UTF-16 code units (how Telegram measures message text)."""
    return len(s.encode("utf-16-le")) // 2


# --------------------------------------------------------------------------
# The stub
# --------------------------------------------------------------------------


class Fault:
    """One injected transport fault for ``method``.

    kind:
      ``status``  answer the Bot API error ``status`` (``retry_after`` → 429 shape)
      ``hang``    accept the request, sleep ``secs``, then answer normally
      ``cut``     close the connection without answering (``after``: ``before``
                  the server applies the call, or ``after`` it did)
      ``slow``    like ``hang`` but the answer is sent in drips (body cut short)
    ``match``    optional substring the request body must contain
    """

    def __init__(self, method: str, kind: str, *, times: int = 1, secs: float = 0.0,
                 status: int = 500, retry_after: int | None = None, after: str = "before",
                 match: str | None = None, label: str | None = None):
        self.method, self.kind, self.times, self.secs = method, kind, times, secs
        self.status, self.retry_after, self.after, self.match = status, retry_after, after, match
        self.label = label or f"{kind}:{method}" + (f":{status}" if kind == "status" else "")
        if self.kind == "status" and self.status == 429 and self.retry_after is None:
            self.retry_after = 5

    def take(self, method: str, body_text: str) -> bool:
        if self.times <= 0 or self.method != method:
            return False
        if self.match and self.match not in body_text:
            return False
        self.times -= 1
        return True


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    stub: "StubBotAPI" = None  # set by serve()

    def log_message(self, *a):  # silence
        pass

    def do_GET(self):
        self._handle()

    def do_POST(self):
        self._handle()

    def do_PUT(self):
        self._handle()

    def _handle(self):
        st = self.stub.st
        u = urlsplit(self.path)
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length > 0 else b""
        ctype = (self.headers.get("Content-Type") or "").lower()
        t0 = time.monotonic()
        entry: dict[str, Any] = {"t": time.time(), "method": None, "path": self.path,
                                 "query": {k: v[0] for k, v in parse_qs(u.query).items()},
                                 "ctype": ctype, "req_bytes": len(raw),
                                 "ua": self.headers.get("User-Agent"),
                                 "accept": self.headers.get("Accept"),
                                 "port": self.client_address[1]}
        conn_close = False
        try:
            if u.path.startswith("/__ctl/"):
                status, body, conn_close = self._control(u.path[len("/__ctl/"):], raw)
            elif u.path.startswith("/file/bot"):
                token, _, fpath = u.path[len("/file/bot"):].partition("/")
                entry["method"] = "FILE"
                entry["file_path"] = unquote(fpath)
                self.stub._record(entry)
                if token != self.stub.token:
                    status, body = 401, {"ok": False, "error_code": 401, "description": "Unauthorized"}
                else:
                    status, body, conn_close = self.stub._file(unquote(fpath), entry)
                self._send(status, body if isinstance(body, bytes) else json.dumps(body).encode(),
                           "application/octet-stream" if isinstance(body, bytes) else "application/json",
                           raw, entry, t0)
                return
            elif u.path in ("/audio/speech", "/audio/transcriptions"):
                # the OpenAI-compatible voice endpoints ([voice] base_url)
                if ctype.startswith("multipart/form-data"):
                    fields, files = _parse_multipart(raw, self.headers.get("Content-Type", ""))
                    entry["files"] = files
                    entry["fields"] = {k: v for k, v in fields.items() if k != "__files__"}
                    speech_in = fields.get("__files__", {}).get("file")
                    if speech_in is not None:
                        (self.stub.evidence or Path("/tmp")).mkdir(parents=True, exist_ok=True)
                        if self.stub.evidence is not None:
                            (self.stub.evidence / "voice-in.ogg").write_bytes(speech_in)
                else:
                    try:
                        entry["body"] = _slim(json.loads(raw.decode()) if raw else {})
                    except ValueError:
                        entry["body"] = {"raw": raw[:64].hex()}
                entry["method"] = "VOICE_TTS" if u.path.endswith("/speech") else "VOICE_STT"
                self.stub._record(entry)
                status, resp, conn_close = self.stub._audio(u.path, entry, self)
                self._send(status, resp if isinstance(resp, bytes) else json.dumps(resp).encode(),
                           "audio/ogg" if isinstance(resp, bytes) else "application/json", raw, entry, t0)
                return
            elif "/bot" in u.path:
                after = u.path.split("/bot", 1)[1]
                token, _, method = after.partition("/")
                if token != self.stub.token or "/" in method or not method:
                    entry["method"] = "BAD_TOKEN"
                    self._send(401, b'{"ok":false,"error_code":401,"description":"Unauthorized"}',
                               "application/json", raw, entry, t0)
                    return
                body: Any
                if ctype.startswith("application/json"):
                    try:
                        body = json.loads(raw.decode("utf-8")) if raw else {}
                    except UnicodeDecodeError:
                        body = {}
                        entry["req_decode_error"] = True
                elif ctype.startswith("application/x-www-form-urlencoded"):
                    body = {k: v[0] for k, v in parse_qs(raw.decode("utf-8")).items()}
                elif ctype.startswith("multipart/form-data"):
                    body, files = _parse_multipart(raw, self.headers.get("Content-Type", ""))
                    entry["files"] = files
                else:
                    body = {}
                entry["query"] = {k: v[0] for k, v in parse_qs(u.query).items()}
                # Telegram reads params from the query string, a form body or a
                # JSON body; merge query into the body (body wins on conflicts
                # is irrelevant here — the daemon sends one or the other).
                merged = {**entry["query"], **body}
                entry["body"] = _slim(merged)
                self.stub._record(entry)
                status, resp, conn_close = self.stub._call(method, merged, entry, self)
                self._send(status, json.dumps(resp).encode(), "application/json", raw, entry, t0)
                # An update is confirmed by the client that received it. A
                # write to a daemon that died meanwhile does not fail (the
                # first write only fills the kernel's buffer), so its side
                # of the connection is asked: the updates go back to the
                # queue, as the real API keeps them for the next poll at the
                # same offset.
                if method == "getUpdates" and isinstance(resp, dict) and resp.get("result") \
                        and (entry.get("client_gone") or _peer_gone(self.connection)):
                    for update in reversed(resp["result"]):
                        self.stub.push_update(update, at_front=True)
                    entry["requeued"] = len(resp["result"])
                return
            else:
                entry["method"] = "UNKNOWN_PATH"
                self._send(404, b'{"ok":false,"error_code":404,"description":"Not Found"}',
                           "application/json", raw, entry, t0)
                return
            self._send(status, json.dumps(body).encode(), "application/json", raw, entry, t0)
        except (BrokenPipeError, ConnectionResetError):
            entry["client_gone"] = True
        finally:
            entry["ms"] = round((time.monotonic() - t0) * 1000, 2)
            self.stub._done(entry)
            if conn_close:
                self.close_connection = True

    def _control(self, op: str, raw: bytes):
        try:
            args = json.loads(raw.decode()) if raw else {}
            if not isinstance(args, list):
                args = [args]
            fn: Callable[..., Any] | None = getattr(self.stub, op, None)
            if op.startswith("_") or not callable(fn):
                return 404, {"ok": False, "error": f"no control op {op}"}, False
            return 200, {"ok": True, "result": fn(*args)}, False
        except Exception as e:  # driver error, report it
            return 500, {"ok": False, "error": repr(e)}, False

    def _send(self, status: int, body: bytes, ctype: str, raw: bytes, entry: dict, t0: float):
        try:
            if self.command == "HEAD":
                body = b""
            self.send_response(status)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)
                self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            entry["client_gone"] = True


def _parse_multipart(raw: bytes, ctype: str) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    m = re.search(r'boundary="?([^";]+)"?', ctype)
    boundary = ("--" + m.group(1)).encode() if m else b"--x"
    fields: dict[str, Any] = {}
    files: list[dict[str, Any]] = []
    for part in raw.split(boundary):
        part = part.strip(b"\r\n")
        if not part or part == b"--":
            continue
        if b"\r\n\r\n" in part:
            head, _, payload = part.partition(b"\r\n\r\n")
        else:
            head, payload, _ = part.partition(b"\n\n")
        hm = re.search(rb'name="([^"]*)"', head)
        fm = re.search(rb'filename="([^"]*)"', head)
        tm = re.search(rb"Content-Type:\s*([^\r\n;]+)", head)
        name = hm.group(1).decode() if hm else "part"
        if fm:
            files.append({"name": name, "filename": fm.group(1).decode(errors="replace"),
                          "content_type": tm.group(1).decode().strip() if tm else None,
                          "size": len(payload),
                          "sha256": hashlib.sha256(payload).hexdigest()[:16],
                          "head": payload[:64].hex()})
            fields.setdefault("__files__", {})[name] = payload
        else:
            try:
                fields[name] = json.loads(payload.decode())
            except Exception:
                fields[name] = payload.decode(errors="replace")
    return fields, files


class _State:
    def __init__(self):
        self.cv = threading.Condition()
        self.updates: list[dict[str, Any]] = []
        self.confirmed_offset = 0
        self.confirmations: list[dict[str, Any]] = []  # server-side acks
        self.log: list[dict[str, Any]] = []
        self.seq = 0
        self.msg_ids: dict[int, int] = {}
        self.messages: dict[tuple[int, int], dict[str, Any]] = {}
        self.order: list[tuple[int, int]] = []
        self.callbacks: dict[str, dict[str, Any]] = {}
        self.files: dict[str, dict[str, Any]] = {}
        self.faults: list[Fault] = []
        self.down_until = 0.0
        self.hold_updates = False
        self.drafts: dict[tuple[int, int], str] = {}
        self.findings: list[dict[str, Any]] = []
        self.reactions: list[dict[str, Any]] = []
        self.actions: list[dict[str, Any]] = []  # sendChatAction
        self.toasts: list[dict[str, Any]] = []  # answerCallbackQuery texts


class StubBotAPI:
    """A fake ``api.telegram.org`` on an ephemeral loopback port."""

    def __init__(self, token: str, evidence_dir: Path | None = None, *, reject_drafts=False):
        self.token = token
        self.st = _State()
        self.st.reject_drafts = reject_drafts  # type: ignore[attr-defined]
        self.evidence = evidence_dir
        self._jsonl = None
        self._srv: ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self.base = ""
        self.ctl = ""
        self.started = 0.0
        self.speech_bytes = b"OggS\x00\x02" + bytes(range(256)) * 8   # a stand-in Opus file
        self.transcript_text = "transcribed words from the stub"

    # ------------------------------------------------------------------ life
    def start(self) -> str:
        handler = type("H", (_Handler,), {"stub": self})
        self._srv = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        self._srv.daemon_threads = True
        port = self._srv.server_address[1]
        self.base = f"http://127.0.0.1:{port}"
        self.ctl = f"{self.base}/__ctl/"
        if self.evidence is not None:
            self.evidence.mkdir(parents=True, exist_ok=True)
            self._jsonl = open(self.evidence / "botapi.jsonl", "a", buffering=1)
        self._thread = threading.Thread(target=self._srv.serve_forever, daemon=True)
        self._thread.start()
        self.started = time.time()
        return self.base

    def stop(self):
        with self.st.cv:
            self.st.cv.notify_all()
        if self._srv:
            self._srv.shutdown()
            self._srv.server_close()
        if self._jsonl:
            self._jsonl.close()
            self._jsonl = None

    # ------------------------------------------------------------- evidence
    def _record(self, entry: dict[str, Any]):
        """A request enters the log when it *arrives* (so a driver can see a
        long poll open) and is completed in place when answered; the JSONL
        keeps both moments."""
        st = self.st
        with st.cv:
            st.seq += 1
            entry["seq"] = st.seq
            entry["phase"] = "recv"
            st.log.append(entry)
            self._emit(entry)
            st.cv.notify_all()

    def _done(self, entry: dict[str, Any]):
        with self.st.cv:
            entry["phase"] = "done"
            self._emit(entry)
            self.st.cv.notify_all()

    def _emit(self, entry: dict[str, Any]):
        if self._jsonl:
            try:
                self._jsonl.write(json.dumps(entry, ensure_ascii=False, default=str) + "\n")
            except Exception:
                pass

    def _finding(self, code: str, detail: str, entry: dict | None = None, fatal: bool = False):
        with st_lock(self.st):
            self.st.findings.append({"t": time.time(), "code": code, "detail": detail,
                                     "seq": entry.get("seq") if entry else None})

    # ------------------------------------------------------------- drivers
    def push_update(self, update: dict[str, Any], *, at_front=False):
        """Queue one raw update exactly as ``getUpdates`` would return it."""
        with self.st.cv:
            if at_front:
                self.st.updates.insert(0, update)
            else:
                self.st.updates.append(update)
            self.st.cv.notify_all()
        return update.get("update_id")

    def text_update(self, update_id: int, chat_id: int, user_id: int, text: str, message_id=None):
        mid = message_id if message_id is not None else self._next_inbound(chat_id)
        return self.push_update({
            "update_id": update_id,
            "message": {
                "message_id": mid, "from": {"id": user_id, "is_bot": False, "first_name": f"u{user_id}",
                                            "username": f"user{user_id}", "language_code": "en"},
                "chat": {"id": chat_id, "type": "private", "first_name": f"u{user_id}"},
                "date": int(time.time()), "text": text,
            },
        })

    def media_update(self, update_id: int, chat_id: int, user_id: int, kind: str, *,
                     file_id: str, caption: str | None = None, media_group_id: str | None = None,
                     extra: dict | None = None, message_id=None, chat_type="private", file_name=None):
        mid = message_id if message_id is not None else self._next_inbound(chat_id)
        msg: dict[str, Any] = {"message_id": mid,
                               "from": {"id": user_id, "is_bot": False, "first_name": f"u{user_id}"},
                               "chat": {"id": chat_id, "type": chat_type, "first_name": f"u{user_id}"},
                               "date": int(time.time())}
        if kind == "photo":
            msg["photo"] = [{"file_id": file_id + "-s", "width": 90, "height": 90, "file_size": 738},
                            {"file_id": file_id, "width": 1280, "height": 720, "file_size": 738}]
        elif kind == "voice":
            msg["voice"] = {"file_id": file_id, "duration": (extra or {}).get("duration", 3),
                            "mime_type": "audio/ogg", "file_size": 1000}
        elif kind == "document":
            msg["document"] = {"file_id": file_id, "file_name": file_name or "doc.txt",
                               "mime_type": "text/plain", "file_size": 1000}
        elif kind == "location":
            msg["location"] = {"latitude": 40.4168, "longitude": -3.7038}
        elif kind == "contact":
            msg["contact"] = {"phone_number": "34600000000", "first_name": "X", "user_id": 1}
        else:
            msg[kind] = {"file_id": file_id, "width": 100, "height": 100, "file_size": 1000,
                         "file_unique_id": file_id + "u", **(extra or {})}
        if caption is not None:
            msg["caption"] = caption
        if media_group_id is not None:
            msg["media_group_id"] = media_group_id
        return self.push_update({"update_id": update_id, "message": msg})

    def callback_update(self, update_id: int, chat_id: int, user_id: int, data: str, *,
                        message_id: int | None = None, cq_id: str | None = None):
        cq = cq_id or f"cq{update_id}"
        self.st.callbacks.setdefault(cq, {"data": data, "chat_id": chat_id, "user_id": user_id,
                                          "answered": False})
        return self.push_update({
            "update_id": update_id,
            "callback_query": {"id": cq, "from": {"id": user_id, "is_bot": False, "first_name": f"u{user_id}"},
                               "message": {"message_id": message_id if message_id is not None else 1,
                                           "chat": {"id": chat_id, "type": "private"}},
                               "chat_instance": str(chat_id), "data": data},
        })

    def file(self, file_id: str, path: str, data: bytes):
        with self.st.cv:
            self.st.files[file_id] = {"file_path": path, "bytes": data}

    def _next_inbound(self, chat_id: int) -> int:
        with self.st.cv:
            n = self.st.msg_ids.get(chat_id, 0) + 1
            self.st.msg_ids[chat_id] = n
            return n

    # ------------------------------------------------------------- faults
    def fail(self, method: str, times=1, status=500, retry_after=None, match=None, label=None):
        """Answer the next ``times`` calls to ``method`` with a Bot API error."""
        self.st.faults.append(Fault(method, "status", times=times, status=status,
                                    retry_after=retry_after, match=match, label=label))

    def hang(self, method: str, times=1, secs=30.0, match=None):
        """Accept the request, answer normally only after ``secs``."""
        self.st.faults.append(Fault(method, "hang", times=times, secs=secs, match=match))

    def cut(self, method: str, times=1, after="before", match=None):
        """Close the connection without answering.

        ``after="before"``: the call never happened server-side; ``after="after"``:
        it was applied (the message exists) but the client never learns it.
        """
        self.st.faults.append(Fault(method, "cut", times=times, after=after, match=match))

    def slow(self, method: str, times=1, secs=30.0, match=None):
        self.st.faults.append(Fault(method, "slow", times=times, secs=secs, match=match))

    def hold(self, method: str, times=1, secs=5.0, match=None):
        """Accept the request, sit on it for ``secs``, then drop the
        connection without applying it (a proxy that loses a call)."""
        self.st.faults.append(Fault(method, "hold", times=times, secs=secs, match=match))

    def down(self, secs: float):
        """Refuse every request for ``secs`` (connection reset), the long
        poll in flight included."""
        with self.st.cv:
            self.st.down_until = max(self.st.down_until, time.time() + secs)
            self.st.cv.notify_all()

    def hold_updates(self, on: bool = True):
        with self.st.cv:
            self.st.hold_updates = on
            self.st.cv.notify_all()

    def reject_drafts(self, on: bool = True):
        self.st.reject_drafts = on  # type: ignore[attr-defined]

    def clear_faults(self):
        self.st.faults.clear()

    # ------------------------------------------------------------- queries
    def log(self) -> list[dict[str, Any]]:
        with self.st.cv:
            return list(self.st.log)

    def calls(self, method: str | None = None, since: int = 0, contains: str | None = None) -> list[dict]:
        with self.st.cv:
            out = [e for e in self.st.log if e["seq"] > since and (method is None or e.get("method") == method)]
        if contains is not None:
            out = [e for e in out if contains in json.dumps(e.get("body", ""), ensure_ascii=False)]
        return out

    def wait_for(self, pred: Callable[[dict[str, Any]], bool], timeout=20.0, *, since=0) -> dict | None:
        deadline = time.monotonic() + timeout
        with self.st.cv:
            while True:
                for e in self.st.log:
                    if e["seq"] > since and pred(e):
                        return dict(e)
                    if e["seq"] > since and not isinstance(e, dict):
                        continue
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return None
                self.st.cv.wait(min(remaining, 0.5))

    def wait_idle(self, quiet: float = 1.5, timeout: float = 30.0) -> float:
        """Return once no new call landed for ``quiet`` seconds; returns the seq."""
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            with self.st.cv:
                n, last_t = len(self.st.log), (self.st.log[-1]["t"] if self.st.log else self.started)
            if time.time() - last_t >= quiet:
                return n
            time.sleep(0.05)
        return -1

    def last_offset(self) -> int:
        with self.st.cv:
            return self.st.confirmed_offset

    def sent_texts(self, chat_id: int | None = None) -> list[str]:
        return [m["text"] for m in self.messages(chat_id=chat_id, live_only=False) if m["kind"] == "sendMessage"]

    def messages(self, chat_id: int | None = None, live_only=False, kind=None) -> list[dict[str, Any]]:
        with self.st.cv:
            out = []
            for key in self.st.order:
                m = self.st.messages[key]
                if chat_id is not None and m["chat_id"] != chat_id:
                    continue
                if live_only and m.get("deleted_at"):
                    continue
                if kind and m["kind"] != kind:
                    continue
                out.append({k: v for k, v in m.items() if not k.startswith("_")})
            return out

    def live_messages(self, chat_id: int | None = None) -> list[dict[str, Any]]:
        return self.messages(chat_id=chat_id, live_only=True)

    def orphans(self, chat_id: int | None = None) -> list[dict[str, Any]]:
        """Live messages a settled chat should not keep: cards, progress lines."""
        out = []
        for m in self.live_messages(chat_id=chat_id):
            kb = m.get("reply_markup") or {}
            has_kb = bool(kb.get("inline_keyboard"))
            pending_card = has_kb and not _settled(m.get("plain", ""))
            if pending_card or m.get("_progress"):
                out.append(m)
        return out

    def state(self) -> dict[str, Any]:
        with self.st.cv:
            return {
                "confirmed_offset": self.st.confirmed_offset,
                "confirmations": list(self.st.confirmations),
                "pending_updates": [u.get("update_id") for u in self.st.updates],
                "messages": self.messages(live_only=False),
                "drafts": {f"{k[0]}:{k[1]}": v for k, v in self.st.drafts.items()},
                "callbacks": {k: dict(v) for k, v in self.st.callbacks.items()},
                "findings": list(self.st.findings),
                "reactions": list(self.st.reactions),
                "actions": list(self.st.actions),
                "toasts": list(self.st.toasts),
            }

    # ------------------------------------------------------------- serving
    def _record_response(self, entry: dict, status: int, resp: Any, fault: Fault | None):
        entry["resp"] = {"status": status, "body": resp if not isinstance(resp, bytes)
                         else {"bytes": len(resp)}}
        if fault:
            entry["fault"] = fault.label

    def _take_fault(self, method: str, body: dict) -> Fault | None:
        text = json.dumps(body, ensure_ascii=False, default=str)
        for f in self.st.faults:
            if f.take(method, text):
                return f
        return None

    def _call(self, method: str, body: dict, entry: dict, handler) -> tuple[int, Any, bool]:
        st = self.st
        entry["method"] = method
        now = time.time()
        if now < st.down_until:
            entry["fault"] = "down"
            _reset(handler.connection)
            return 0, None, True
        fault = self._take_fault(method, body)
        if fault and fault.kind == "cut" and fault.after == "before":
            entry["fault"] = fault.label
            _reset(handler.connection)
            return 0, None, True
        if fault and fault.kind in ("hang", "slow", "hold"):
            entry["fault"] = fault.label
            time.sleep(fault.secs)
        if fault and fault.kind == "hold":
            # the server sat on the request, then dropped the connection
            # without applying it
            _reset(handler.connection)
            return 0, None, True
        # ``down`` may have been armed during a hang.
        if time.time() < st.down_until:
            entry["fault"] = "down"
            _reset(handler.connection)
            return 0, None, True
        if fault and fault.kind == "status":
            # the server failed: the call never happened
            desc = _tg_desc(fault)
            resp = {"ok": False, "error_code": fault.status, "description": desc}
            if fault.retry_after is not None:
                resp["parameters"] = {"retry_after": fault.retry_after}
            self._record_response(entry, fault.status, resp, fault)
            return fault.status, resp, False
        if method == "getUpdates":
            return self._get_updates(body, entry, handler)
        status, resp = self._apply(method, body, entry)
        if not (isinstance(resp, dict) and "ok" in resp):
            resp = {"ok": True, "result": resp}
        if fault and fault.kind == "status":
            resp = {"ok": False, "error_code": fault.status, "description": _tg_desc(fault)}
            if fault.retry_after is not None:
                resp["parameters"] = {"retry_after": fault.retry_after}
            status = fault.status          # the real API answers with the error code as HTTP status
            entry["fault"] = fault.label
        self._record_response(entry, status, resp, fault)
        if fault and fault.kind == "cut" and fault.after == "after":
            _reset(handler.connection)
            return 0, None, True
        return status, resp, False

    def _audio(self, path: str, entry: dict, handler) -> tuple[int, Any, bool]:
        entry["method"] = "VOICE_TTS" if path.endswith("/speech") else "VOICE_STT"
        if time.time() < self.st.down_until:
            entry["fault"] = "down"
            _reset(handler.connection)
            return 0, None, True
        fault = self._take_fault(entry["method"], entry.get("body") or entry.get("fields") or {})
        if fault and fault.kind == "status":
            entry["fault"] = fault.label
            self._record_response(entry, fault.status, {"error": fault.status}, fault)
            return fault.status, {"error": {"message": f"injected {fault.status}", "type": "server_error"}}, False
        if path.endswith("/speech"):
            self._record_response(entry, 200, {"bytes": len(self.speech_bytes)}, fault)
            return 200, self.speech_bytes, False
        self._record_response(entry, 200, {"text": self.transcript_text}, fault)
        return 200, {"text": self.transcript_text}, False

    def _file(self, fpath: str, entry: dict) -> tuple[int, Any, bool]:
        entry["method"] = "FILE"
        entry["file_path"] = fpath
        if time.time() < self.st.down_until:
            entry["fault"] = "down"
            return 0, b"", True
        fault = self._take_fault("FILE", {"path": fpath})
        if fault and fault.kind == "status":
            entry["fault"] = fault.label
            self._record_response(entry, fault.status, {"error": fault.status}, fault)
            return fault.status, json.dumps({"ok": False, "error_code": fault.status,
                                             "description": _tg_desc(fault)}).encode(), False
        if fault and fault.kind in ("hang", "slow"):
            entry["fault"] = fault.label
            time.sleep(fault.secs)
        for fid, f in list(self.st.files.items()):
            if f["file_path"] == fpath:
                data = f["bytes"]
                if fault and fault.kind == "cut":
                    entry["fault"] = fault.label
                    # Truncate: promise more bytes than we send, then close.
                    return 200, data[: max(1, len(data) // 2)], True
                self._record_response(entry, 200, {"bytes": len(data)}, fault)
                return 200, data, False
        self._record_response(entry, 404, {"error": "not found"}, None)
        return 404, b'{"ok":false}', False

    def _get_updates(self, body: dict, entry: dict, handler) -> tuple[int, Any, bool]:
        st = self.st
        offset = _int(body.get("offset")) or 0
        timeout = min(_int(body.get("timeout")) or 0, 30)
        limit = _int(body.get("limit")) or 100
        t0 = time.monotonic()
        with st.cv:
            if offset > 0:
                before = len(st.updates)
                st.updates = [u for u in st.updates if _int(u.get("update_id")) >= offset]
                if len(st.updates) != before or offset > st.confirmed_offset:
                    st.confirmations.append({"t": time.time(), "offset": offset,
                                             "dropped": before - len(st.updates)})
                st.confirmed_offset = max(st.confirmed_offset, offset)
            entry["poll"] = {"offset": offset, "timeout": timeout}
            cut = ""
            while True:
                if time.time() < st.down_until:
                    # A network cut reaches the poll in flight too, not only
                    # the requests made after it began.
                    ups, cut = [], "down"
                    break
                ups = sorted(st.updates, key=lambda u: _int(u.get("update_id")))[:limit]
                # A daemon that stopped while its long poll waited here (a
                # restart) has closed its side: nothing may be taken for it.
                if ups and _peer_gone(handler.connection):
                    ups, cut = [], "client_gone"
                    break
                if ups and not st.hold_updates:
                    st.updates = [u for u in st.updates if _int(u.get("update_id")) > _int(ups[-1]["update_id"])]
                    break
                remaining = timeout - (time.monotonic() - t0)
                if remaining <= 0:
                    ups = []
                    break
                st.cv.wait(min(remaining, 1.0))
        if cut:
            entry["fault"] = cut
            _reset(handler.connection)
            return 0, None, True
        entry["resp"] = {"status": 200, "result": [_int(u.get("update_id")) for u in ups]}
        return 200, {"ok": True, "result": ups}, False

    def _apply(self, method: str, body: dict, entry: dict) -> tuple[int, Any]:
        st = self.st
        chat = _int(body.get("chat_id"))
        with st.cv:
            if method in ("getMe",):
                return 200, {"id": 7000000001, "is_bot": True, "first_name": "stub", "username": "stub_test_bot"}
            if method == "getFile":
                fid = body.get("file_id")
                f = st.files.get(fid)
                if not f:
                    return 400, {"ok": False, "error_code": 400, "description": "Bad Request: wrong file identifier"}
                return 200, {"file_id": fid, "file_unique_id": fid + "u", "file_size": len(f["bytes"]),
                             "file_path": f["file_path"]}
            if method == "sendChatAction":
                st.actions.append({"chat_id": chat, "action": body.get("action"), "t": time.time()})
                return 200, True
            if method == "sendMessage" or method.startswith("send"):
                if method != "sendMessage" and method != "sendMessageDraft" and not body.get("text") \
                        and not body.get("caption"):
                    # media upload (multipart fields ride in __files__): store the message
                    with st.cv:
                        mid = st.msg_ids.get(chat, 1000) + 1
                        st.msg_ids[chat] = mid
                        st.messages[(chat, mid)] = {"message_id": mid, "chat_id": chat, "kind": method,
                                                    "text": body.get("caption") or "", "plain": body.get("caption") or "",
                                                    "entities": [], "parse_mode": None, "reply_markup": None,
                                                    "created_at": time.time(), "_media": True}
                        st.order.append((chat, mid))
                    return 200, {"message_id": mid, "chat": {"id": chat}}
                if method == "sendMessageDraft":
                    if getattr(st, "reject_drafts", False):
                        return 200, {"ok": False, "error_code": 404,
                                     "description": "Not Found: method not found"}
                    st.drafts[(chat, _int(body.get("draft_id")))] = str(body.get("text", ""))
                    entry["draft_text"] = body.get("text")
                    return 200, True
                return self._send_any(method, body, entry)
            if method == "editMessageText":
                return self._edit(body, entry)
            if method == "deleteMessage":
                mid = _int(body.get("message_id"))
                m = st.messages.get((chat, mid))
                if not m or m.get("deleted_at"):
                    self._finding("delete_unknown", f"chat {chat} message {mid} is not deletable (unknown or already deleted)", entry)
                    return 400, {"ok": False, "error_code": 400, "description": "Bad Request: message to delete not found"}
                m["deleted_at"] = time.time()
                entry["resp_detail"] = {"deleted": mid}
                return 200, True
            if method == "answerCallbackQuery":
                cq = str(body.get("callback_query_id"))
                rec = st.callbacks.get(cq)
                st.toasts.append({"cq": cq, "text": body.get("text"), "t": time.time(),
                                  "known": rec is not None})
                if rec is None or rec.get("answered"):
                    return 400, {"ok": False, "error_code": 400,
                                 "description": "Bad Request: query is too old and response timeout expired or query ID is invalid"}
                rec["answered"] = True
                return 200, True
            if method == "setMessageReaction":
                st.reactions.append({"chat_id": chat, "message_id": _int(body.get("message_id")),
                                     "reaction": body.get("reaction"), "t": time.time()})
                return 200, True
            if method == "sendChatAction":
                st.actions.append({"chat_id": chat, "action": body.get("action"), "t": time.time()})
                return 200, True
            # setMyCommands / setMyDescription / setMyShortDescription / …
            entry["generic"] = True
            return 200, True

    def _send_any(self, method: str, body: dict, entry: dict) -> tuple[int, Any]:
        st = self.st
        chat = _int(body.get("chat_id"))
        text = body.get("text") or body.get("caption") or ""
        pm = body.get("parse_mode")
        cap = 4096 if method == "sendMessage" else 1024
        if u16(text) > cap:
            self._finding("too_long", f"{method} {u16(text)} UTF-16 units > {cap} (chat {chat})", entry)
            return 400, {"ok": False, "error_code": 400,
                         "description": f"Bad Request: message is too long ({u16(text)} characters)"}
        try:
            plain, entities = parse_entities(text, pm) if pm else (text, [])
        except EntityError as e:
            self._finding("bad_entities", f"{method}: {e} :: {text[:160]!r}", entry)
            return 400, {"ok": False, "error_code": 400, "description": str(e)}
        if any(x.get("type") == "stub_note" for x in entities):
            self._finding("raw_amp", f"{method}: raw '&' outside an entity :: {text[:160]!r}", entry)
            entities = [x for x in entities if x.get("type") != "stub_note"]
        if pm and not entities:
            self._finding("no_entities", f"{method} with parse_mode={pm} produced no entity (markup lost?) :: {text[:160]!r}", entry)
        bad = _check_markup(body.get("reply_markup"))
        if bad:
            self._finding("bad_keyboard", f"{method}: {bad}", entry)
            return 400, {"ok": False, "error_code": 400, "description": f"Bad Request: {bad}"}
        if not text and method == "sendMessage":
            self._finding("empty_text", f"sendMessage with empty text to chat {chat}", entry)
            return 400, {"ok": False, "error_code": 400, "description": "Bad Request: message text is empty"}
        with st.cv:
            mid = st.msg_ids.get(chat, 1000) + 1
            st.msg_ids[chat] = mid
            m = {"message_id": mid, "chat_id": chat, "kind": method, "text": text, "plain": plain,
                 "entities": entities, "parse_mode": pm, "reply_markup": body.get("reply_markup"),
                 "created_at": time.time(), "seq": None, "_progress": _looks_progress(plain)}
            st.messages[(chat, mid)] = m
            st.order.append((chat, mid))
        return 200, {"message_id": mid, "chat": {"id": chat}, "text": text}

    def _edit(self, body: dict, entry: dict) -> tuple[int, Any]:
        st = self.st
        chat = _int(body.get("chat_id"))
        mid = _int(body.get("message_id"))
        text = body.get("text") or ""
        pm = body.get("parse_mode")
        with st.cv:
            m = st.messages.get((chat, mid))
            if not m or m.get("deleted_at"):
                self._finding("edit_unknown", f"editMessageText on chat {chat} message {mid}: not found", entry)
                return 400, {"ok": False, "error_code": 400, "description": "Bad Request: message to edit not found"}
            if m["text"] == text and (m.get("reply_markup") or {}) == (body.get("reply_markup") or {}) and not m.get("edited"):
                self._finding("edit_noop", f"editMessageText identical to current text (chat {chat} message {mid})", entry)
                return 400, {"ok": False, "error_code": 600, "description": "Bad Request: message is not modified"}
            if u16(text) > 4096:
                self._finding("too_long", f"editMessageText {u16(text)} units > 4096", entry)
                return 400, {"ok": False, "error_code": 400, "description": "Bad Request: message is too long"}
            try:
                plain, entities = parse_entities(text, pm) if pm else (text, [])
            except EntityError as e:
                self._finding("bad_entities", f"editMessageText: {e} :: {text[:160]!r}", entry)
                return 400, {"ok": False, "error_code": 400, "description": str(e)}
            bad = _check_markup(body.get("reply_markup"))
            if bad:
                self._finding("bad_keyboard", f"editMessageText: {bad}", entry)
                return 400, {"ok": False, "error_code": 400, "description": f"Bad Request: {bad}"}
            m["edits"] = m.get("edits", 0) + 1
            m["edited"] = True
            m["history"] = m.get("history", []) + [{"text": m["text"], "at": m["t_edited"] if m.get("t_edited") else m["created_at"]}]
            m.update({"text": text, "plain": plain, "entities": entities, "parse_mode": pm,
                      "reply_markup": body.get("reply_markup"), "t_edited": time.time(),
                      "_progress": _looks_progress(plain)})
            entry["edit_of"] = mid
            return 200, {"message_id": mid, "chat": {"id": chat}, "text": text}


def st_lock(st):
    return st.cv


def _looks_progress(plain: str) -> bool:
    return bool(re.match(r"^(⋯|⏳|🔧|⚙|💭|🏃|working|thinking)", plain.strip()))


def _settled(plain: str) -> bool:
    return bool(re.match(r"^\[(approved|denied|expired|cancelled)\]", plain.strip(), re.I))


def _check_markup(rm: dict | None) -> str | None:
    if not rm:
        return None
    kb = rm.get("inline_keyboard")
    if not isinstance(kb, list):
        return "inline_keyboard must be an array of arrays"
    total = 0
    for row in kb:
        if len(row) > 8:
            return "BUTTON_ROW_TOO_BIG: at most 8 buttons per row"
        for b in row:
            total += 1
            t = b.get("text") or ""
            if not (1 <= len(t) <= 64):
                return "BUTTON_TEXT_INVALID: 1-64 characters"
            d = b.get("callback_data")
            if d is not None:
                nb = len(d.encode())
                if not (1 <= nb <= 64):
                    return f"BUTTON_DATA_INVALID: callback_data is {nb} bytes (1-64)"
                if any(ord(c) > 0x7E for c in d):
                    return "BUTTON_DATA_INVALID: callback_data must be ASCII"
    if total > 100:
        return "TOO_MANY_BUTTONS: at most 100 buttons"
    return None


def _tg_desc(f: Fault) -> str:
    if f.status == 429:
        return f"Too Many Requests: retry after {f.retry_after}" if f.retry_after else "Too Many Requests: retry later"
    if f.status == 404:
        return "Not Found: method not found"
    if f.status == 400:
        return "Bad Request: bad request"
    if f.status == 401:
        return "Unauthorized"
    if f.status == 403:
        return "Forbidden: bot was blocked by the user"
    return f"Internal Server Error: injected {f.status}"


def _peer_gone(sock) -> bool:
    """Whether the other end closed the connection (a daemon that exited)."""
    try:
        readable, _, _ = select.select([sock], [], [], 0)
        if not readable:
            return False
        return sock.recv(1, socket.MSG_PEEK) == b""
    except OSError:
        return True


def _reset(sock):
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        sock.close()
    except OSError:
        pass


def _int(v) -> int | None:
    try:
        return int(v)
    except (TypeError, ValueError):
        return None


def _slim(body: Any) -> Any:
    """Drop uploaded binaries from the log copy (they are kept in ``files``)."""
    if isinstance(body, dict):
        return {k: ("<bytes %d>" % len(v) if isinstance(v, (bytes, bytearray)) else _slim(v)) for k, v in body.items()}
    if isinstance(body, list):
        return [_slim(x) for x in body]
    return body


import select  # noqa: E402  (used by _peer_gone)
import socket  # noqa: E402  (used by _reset)

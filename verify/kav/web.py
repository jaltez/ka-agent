"""The web panel as a client: login through the one-time auth URL the CLI
prints, then `POST /op` and the `/events` SSE stream (what chat.js does)."""
from __future__ import annotations

import http.client
import json
import re
import socket
import threading
import time
from urllib.parse import urlsplit


def free_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


class Web:
    def __init__(self, url: str):
        u = urlsplit(url)
        self.host, self.port = u.hostname, u.port or 80
        self.cookie: str | None = None
        self.events: list[dict] = []
        self.lock = threading.Condition()
        self._stop = threading.Event()
        self._threads: list[threading.Thread] = []

    def _conn(self):
        return http.client.HTTPConnection(self.host, self.port, timeout=30)

    def login(self, auth_url: str):
        u = urlsplit(auth_url)
        c = self._conn()
        c.request("GET", f"{u.path}?{u.query}", headers={"Accept": "text/html"})
        r = c.getresponse()
        body = r.read()
        sc = r.getheader("Set-Cookie")
        c.close()
        if sc:
            self.cookie = sc.split(";", 1)[0]
        return r.status, body

    def request(self, method: str, path: str, body: dict | None = None, headers: dict | None = None):
        h = {"Accept": "application/json", "X-Ka-Agent": "1"}
        if self.cookie:
            h["Cookie"] = self.cookie
        if body is not None:
            h["Content-Type"] = "application/json"
        h.update(headers or {})
        c = self._conn()
        c.request(method, path, body=json.dumps(body).encode() if body is not None else None, headers=h)
        r = c.getresponse()
        data = r.read()
        c.close()
        try:
            parsed = json.loads(data.decode())
        except Exception:
            parsed = None
        return r.status, dict(r.getheaders()), data, parsed

    def op(self, body: dict):
        st, _, data, parsed = self.request("POST", "/op", body)
        return st, (parsed if parsed is not None else data.decode(errors="replace"))

    def listen(self):
        def run():
            while not self._stop.is_set():
                try:
                    c = self._conn()
                    c.request("GET", "/events", headers={"Accept": "text/event-stream", "Cookie": self.cookie or ""})
                    r = c.getresponse()
                    if r.status != 200:
                        time.sleep(0.5)
                        continue
                    buf = b""
                    while not self._stop.is_set():
                        try:
                            chunk = r.read1(65536) if hasattr(r, "read1") else r.read(1)
                        except (TimeoutError, socket.timeout, OSError):
                            continue            # an idle stream: keep waiting
                        if not chunk:
                            break
                        buf += chunk
                        while b"\n\n" in buf:
                            frame, buf = buf.split(b"\n\n", 1)
                            for line in frame.decode(errors="replace").splitlines():
                                if line.startswith("data:"):
                                    try:
                                        env = json.loads(line[5:].strip())
                                    except Exception:
                                        continue
                                    with self.lock:
                                        self.events.append(env)
                                        self.lock.notify_all()
                    c.close()
                except Exception:
                    time.sleep(0.5)
        t = threading.Thread(target=run, daemon=True)
        t.start()
        self._threads.append(t)
        return self

    def wait_event(self, pred, timeout=30.0) -> dict | None:
        deadline = time.monotonic() + timeout
        with self.lock:
            while True:
                for e in self.events:
                    if pred(e):
                        return e
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return None
                self.lock.wait(min(remaining, 0.3))

    def close(self):
        self._stop.set()

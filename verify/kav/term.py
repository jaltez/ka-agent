"""A PTY-driven terminal: `ka-agent chat` / `ka-agent tui` as a user sees it."""
from __future__ import annotations

import fcntl
import os
import pty
import re
import signal
import struct
import subprocess
import threading
import time
from typing import Callable

_ANSI = re.compile(rb"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[()][AB012]|\x1b[=>78]|\r")


class Pty:
    def __init__(self, args: list[str], env: dict, cwd, *, cols=110, rows=40, term="xterm-256color"):
        self.master, slave = pty.openpty()
        import termios
        fcntl.ioctl(slave, termios.TIOCSWINSZ, termios_winsz(cols, rows))
        env = {**env, "TERM": term, "COLUMNS": str(cols), "LINES": str(rows)}
        self.proc = subprocess.Popen(args, stdin=slave, stdout=slave, stderr=slave, env=env, cwd=cwd,
                                     start_new_session=True)
        os.close(slave)
        self.buf = b""
        self.lock = threading.Condition()
        self.t0 = time.time()
        self.events: list[tuple[float, str]] = []
        self.dead = False
        self._t = threading.Thread(target=self._read, daemon=True)
        self._t.start()

    def _read(self):
        while True:
            try:
                data = os.read(self.master, 65536)
            except OSError:
                break
            if not data:
                break
            with self.lock:
                self.buf += data
                self.events.append((time.time(), data.decode(errors="replace")))
                self.lock.notify_all()
        self.dead = True
        with self.lock:
            self.lock.notify_all()

    def send(self, s: str):
        os.write(self.master, s.encode())

    def wait(self, pattern: str, timeout=30.0) -> str | None:
        """Wait until ``pattern`` (regex on ANSI-stripped text) shows up; returns the match."""
        rx = re.compile(pattern, re.S)
        deadline = time.monotonic() + timeout
        with self.lock:
            while True:
                text = self._plain()
                m = rx.search(text)
                if m:
                    return m.group(0)
                remaining = deadline - time.monotonic()
                if remaining <= 0 or (self.dead and not self._new_data()):
                    return None
                self.lock.wait(min(remaining, 0.2))

    def _new_data(self):
        return False

    def _plain(self) -> str:
        return _ANSI.sub(b"", self.buf).decode(errors="replace")

    def text(self) -> str:
        with self.lock:
            return self._plain()

    def raw(self) -> bytes:
        with self.lock:
            return self.buf

    def exit_code(self, timeout=20.0) -> int | None:
        try:
            return self.proc.wait(timeout)
        except subprocess.TimeoutExpired:
            return None

    def resize(self, cols, rows):
        import termios
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, termios_winsz(cols, rows))

    def close(self):
        if self.proc.poll() is None:
            try:
                os.killpg(self.proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                os.killpg(self.proc.pid, signal.SIGKILL)
                self.proc.wait(5)
        try:
            os.close(self.master)
        except OSError:
            pass


def termios_winsz(cols: int, rows: int) -> bytes:
    return struct.pack("HHHH", rows, cols, 0, 0)

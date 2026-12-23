"""Run a command and keep the head of its output.

A case may print without end until the probe kills it. With `capture_output` that
is gigabytes in the probe's memory (28 GB and an OOM kill once), and the wait for
what is left after the kill never ends while a grandchild holds the pipe. Here the
output is drained as it comes: the first `limit` bytes of each stream are kept, the
rest dropped.
"""
import os
import subprocess
import threading
from types import SimpleNamespace


def run(argv, cwd, env, timeout, limit=1 << 16):
    """`(argv, cwd, env, timeout)` → `.returncode`, `.stdout`, `.stderr` (bytes).

    `returncode` is `"TIMEOUT"` when the command had to be killed; `stderr` then
    ends with `[killed after <timeout>s]`.
    """
    child = subprocess.Popen(argv, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    streams = (child.stdout, child.stderr)
    head = [bytearray(), bytearray()]

    def drain(fd, i):
        while chunk := os.read(fd, 1 << 16):
            room = limit - len(head[i])
            if room > 0:
                head[i] += chunk[:room]

    # daemon: a grandchild that holds the pipe open never holds the probe
    readers = [threading.Thread(target=drain, args=(s.fileno(), i), daemon=True) for i, s in enumerate(streams)]
    for reader in readers:
        reader.start()
    tail = b""
    try:
        child.wait(timeout=timeout)
        code = child.returncode
    except subprocess.TimeoutExpired:
        child.kill()
        child.wait()
        code, tail = "TIMEOUT", f"[killed after {timeout}s]".encode()
    for reader, stream in zip(readers, streams):
        # after bash exits its pipes close at once, unless a grandchild holds them
        reader.join(timeout=2)
        if not reader.is_alive():
            stream.close()
    return SimpleNamespace(returncode=code, stdout=bytes(head[0]), stderr=bytes(head[1]) + tail)

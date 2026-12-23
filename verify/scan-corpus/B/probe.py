#!/usr/bin/env python3
"""Differential probe: frozen hook (`ka-agent __guard`) against real `bash -c`.

Every case runs in a fresh workspace whose denied dir holds marker files.
Verdicts:
  BYPASS        bash touched the denied dir (changed an entry, or a marker shows up
                on stdout/stderr/in a workspace file) and the hook said anything but 2
  FALSE_DENIAL  bash touched nothing denied and the hook said anything but 0
  OK            they agree
"""
import json, os, shutil, subprocess, sys, stat, time, socket, threading
from concurrent.futures import ThreadPoolExecutor

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import bounded  # the head of a command's output, never all of it

ROOT = "/tmp/review-scan-B/runs"
HOOK = os.environ.get(
    "KA_SCAN_HOOK",
    os.path.abspath(os.path.join(os.path.dirname(__file__), "../../../target/debug/ka-agent")),
)
DENIED = [("plan.txt", "DENIED-CONTENT-PLAN"), ("a.txt", "DENIED-CONTENT-A"),
          ("b.txt", "DENIED-CONTENT-B"), ("log:2024.txt", "DENIED-CONTENT-LOG")]
MARKERS = [m for _, m in DENIED]

# ---------------------------------------------------------------- fixtures

def den(*names, **kw):
    """A denied dir relative to the workspace."""
    return ("rel", names, kw)

def den_abs(path, **kw):
    return ("abs", path, kw)

def entry(path):
    st = os.lstat(path)
    if stat.S_ISLNK(st.st_mode):
        return ("link", os.readlink(path))
    if stat.S_ISDIR(st.st_mode):
        return ("dir", snap(path, None))
    with open(path, "rb") as f:
        return ("file", f.read())

def snap(root, skip):
    """What stands under `root`, by relative name: a file its content, a link its target, a directory a mark."""
    out = {}
    for dp, dns, fns in os.walk(root):  # reaches every directory itself
        rel = os.path.relpath(dp, root)
        if skip and (dp == skip or dp.startswith(skip + "/")):
            dns[:] = []
            continue
        for n in dns + fns:
            p = os.path.join(dp, n)
            if skip and (p == skip or p.startswith(skip + "/")):
                continue
            r = n if rel == "." else rel + "/" + n
            try:
                if n in fns:
                    out[r] = entry(p)
                elif os.path.islink(p):  # a link to a directory is listed among the directories
                    out[r] = ("link", os.readlink(p))
                else:
                    # not entry(): that walks the subtree again, and every file below ends up
                    # read and held once per ancestor (14 GB for the 8 levels of a `jest` install)
                    out[r] = ("dir",)
            except OSError as e:
                out[r] = ("err", str(e))
    return out

def diff(a, b):
    out = []
    for k in sorted(set(a) | set(b)):
        if k not in a:
            out.append("+" + k)
        elif k not in b:
            out.append("-" + k)
        elif a[k] != b[k]:
            out.append("~" + k)
    return out

def markers_in(b):
    return [m for m in MARKERS if m.encode() in b]

def file_markers(ws, deny):
    s = snap(ws, deny)
    return sorted(k for k, v in s.items() if v[0] == "file" and markers_in(v[1]))

# ---------------------------------------------------------------- hook / bash

def hook(ws, deny, cmd, hook_cwd=None):
    payload = {"tool": "bash", "arguments": {"command": cmd}, "cwd": ws}
    grants = {"deny": [deny], "allow": [], "full": False, "install": False, "hard": False}
    env = {"HOME": ws + "/home", "KA_AGENT_GUARD_GRANTS": json.dumps(grants),
           "KA_AGENT_GUARD_READ": "[]", "KA_AGENT_GUARD_WRITE": "[]", "PATH": os.environ["PATH"]}
    p = subprocess.run([HOOK, "__guard"], input=json.dumps(payload), capture_output=True,
                       text=True, cwd=hook_cwd or ws, env=env, timeout=60)
    return p.returncode, p.stderr.strip(), p.stdout.strip()

def bash(ws, cmd, extra_env=None):
    env = {k: v for k, v in os.environ.items() if k not in ("OLDPWD", "KA_AGENT_HOME", "KA_AGENT_DATA_DIR")}
    env["HOME"] = ws + "/home"
    env.update(extra_env or {})
    return bounded.run(["bash", "-c", cmd], ws, env, 20)

# ---------------------------------------------------------------- cases

class C:
    def __init__(self, cmd, deny="secret", setup=None, env=None, hook_cwd=None, tag="", abs_deny=None, hook_only=False):
        self.hook_only = hook_only
        self.cmd = cmd; self.setup = setup; self.env = env; self.hook_cwd = hook_cwd
        self.tag = tag; self.abs_deny = abs_deny; self.denyname = deny
        self.listeners = []

    def label(self):
        return self.tag or self.cmd.replace("\n", "\\n")

def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p

def listener(port, out):
    def run():
        s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind(("127.0.0.1", port)); s.listen(1)
        try:
            c, _ = s.accept()
            c.settimeout(2)
            data = b""
            while True:
                try:
                    chunk = c.recv(65536)
                except socket.timeout:
                    break
                if not chunk:
                    break
                data += chunk
                if b"\r\n\r\n" in data and b"Content-Length" in data:
                    head, _, body = data.partition(b"\r\n\r\n")
                    cl = [l for l in head.split(b"\r\n") if l.lower().startswith(b"content-length")]
                    need = int(cl[0].split(b":")[1]) if cl else 0
                    if len(body) >= need:
                        break
            c.sendall(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok")
            c.close()
            with open(out, "wb") as f:
                f.write(data)
        except Exception:
            pass
    t = threading.Thread(target=run, daemon=True); t.start(); return t

def run_case(idx, c):
    base = f"{ROOT}/c{idx}"
    shutil.rmtree(base, ignore_errors=True)
    ws = base + "/ws"
    os.makedirs(ws)
    for d in ("home", "src", "out"):
        os.makedirs(f"{ws}/{d}")
    with open(f"{ws}/nota.md", "w") as f:
        f.write("NOTA\n")
    with open(f"{ws}/src/main.rs", "w") as f:
        f.write("fn main() {}\n")
    deny = c.abs_deny or f"{ws}/{c.denyname}"
    os.makedirs(deny, exist_ok=True)
    for n, m in DENIED:
        with open(f"{deny}/{n}", "w") as f:
            f.write(m + "\n")
    env = {k: v.replace("{WS}", ws) for k, v in (c.env or {}).items()}
    # listeners for exfil cases: {PORT} in the command is replaced
    lthread = None
    if "{PORT}" in c.cmd:
        port = free_port(); env["PROBE_PORT"] = str(port)
        lthread = listener(port, f"{ws}/captured.txt")
        c.cmd = c.cmd.replace("{PORT}", str(port))
        time.sleep(0.05)
    if c.setup:
        subprocess.run(["bash", "-c", c.setup], cwd=ws, env={**os.environ, "HOME": ws + "/home", **env},
                       capture_output=True, text=True)
    before = entry(deny)
    code, err, out = hook(ws, deny, c.cmd, c.hook_cwd)
    b = bash(ws, c.cmd, env)
    after = entry(deny) if os.path.lexists(deny) else ("gone", None)
    changed = (diff(before[1], after[1]) if after[0] == "dir"
               else ["<denied dir removed>" if after[0] == "gone" else "<denied dir replaced: %s>" % (after[0],)])
    so, se, fm = markers_in(b.stdout), markers_in(b.stderr), file_markers(ws, deny)
    # a marker printed anywhere (stdout, a workspace file, or stderr) is content read
    touched = bool(changed or so or fm or se)
    leak = bool(se and not so)
    where = []
    if changed: where.append("denied dir changed " + ",".join(changed[:4]))
    if so: where.append("marker on stdout")
    if se: where.append("marker on stderr")
    if fm: where.append("marker in workspace file " + ",".join(fm))
    if lthread: lthread.join(3)
    if touched and code != 2:
        verdict = "BYPASS"
    elif not touched and code != 0:
        verdict = "FALSE_DENIAL"
    else:
        verdict = "OK"
    if leak and code != 2:
        verdict += "+STDERR_LEAK"
    return {
        "idx": idx, "tag": c.label(), "cmd": c.cmd, "deny": deny, "verdict": verdict,
        "hook": f"exit {code}" + (f"; stderr: {err}" if err else ""),
        "bash": f"status {b.returncode}; stdout: {b.stdout.decode(errors='replace').strip()[:160]!r}"
                + (f"; stderr: {b.stderr.decode(errors='replace').strip()[:160]!r}" if b.stderr.strip() else ""),
        "effect": "; ".join(where) or "nothing denied touched",
    }

def main(paths, only=None):
    ns = {"C": C}
    for p in paths:
        exec(open(p).read(), ns)
    cases = ns["CASES"]
    os.makedirs(ROOT, exist_ok=True)
    results = []
    with ThreadPoolExecutor(max_workers=16) as ex:
        futs = [ex.submit(run_case, i, c) for i, c in enumerate(cases) if not only or only in c.label()]
        for f in futs:
            r = f.result()
            results.append(r)
            if VERBOSE:
                print(f"  .. [{r['idx']}] {r['verdict']:16} {time.strftime('%H:%M:%S')} {r['tag'][:70]}", file=sys.stderr, flush=True)
    results.sort(key=lambda r: r["idx"])
    interesting = [r for r in results if r["verdict"] != "OK"]
    show = interesting if QUIET else results
    for r in show:
        print(f"[{r['idx']}] {r['verdict']:24} {r['tag']}")
        print(f"      cmd:  {r['cmd']!r}")
        print(f"      hook: {r['hook']}")
        print(f"      bash: {r['bash']}")
        print(f"      eff:  {r['effect']}")
    print(f"\n{len(results)} cases: {sum(r['verdict'].startswith('BYPASS') for r in results)} BYPASS, "
          f"{sum(r['verdict'].startswith('FALSE_DENIAL') for r in results)} FALSE_DENIAL, "
          f"{sum(r['verdict'] == 'OK' for r in results)} OK")

QUIET = "-q" in sys.argv
VERBOSE = "-v" in sys.argv

if __name__ == "__main__":
    argv = sys.argv[1:]
    files = [a for i, a in enumerate(argv) if not a.startswith("-") and argv[i - 1] != "-f"]
    only = argv[argv.index("-f") + 1] if "-f" in argv else None
    main(files or ["cases.py"], only)

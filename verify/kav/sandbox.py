"""Isolated world for one verification scenario.

Everything the daemon can reach is a directory the harness created:

    <run>/sandboxes/<case>/
        home/      $HOME          (and $KA_AGENT_HOME = home/.ka-agent)
        tmp/       $TMPDIR
        xdg/…      $XDG_CONFIG_HOME / DATA / CACHE
        data/      $KA_AGENT_DATA_DIR  (clean data root)
        ws/        workspace (a git repo, like a real one)
        ka-agent.toml
        scenario.json

and the environment is built from scratch (``env -i`` semantics): nothing
from the real shell — no KA_*, no tokens, no HOME — leaks into the process
under test. :meth:`snapshot` / :meth:`diff` are the filesystem oracle.
"""
from __future__ import annotations

import hashlib
import os
import re
import shutil
import subprocess
from pathlib import Path


def toml_dumps(cfg: dict) -> str:
    """The TOML subset ka-agent configs use: scalars, arrays, inline tables,
    nested tables (``[a.b]``) and arrays of tables (``[[x]]``)."""
    out: list[str] = []

    def scalar(v):
        if isinstance(v, bool):
            return "true" if v else "false"
        if isinstance(v, (int, float)):
            return repr(v)
        if isinstance(v, list):
            return "[" + ", ".join(scalar(x) for x in v) + "]"
        if isinstance(v, dict):
            return "{ " + ", ".join(f"{k} = {scalar(x)}" for k, x in v.items()) + " }"
        return '"' + str(v).replace("\\", "\\\\").replace('"', '\\"') + '"'

    def emit(table: dict, prefix: str):
        scalars = {k: v for k, v in table.items() if not (isinstance(v, dict) or (isinstance(v, list) and v and isinstance(v[0], dict)))}
        if prefix and scalars:
            out.append(f"\n[{prefix}]\n")
        elif not prefix and scalars:
            pass
        for k, v in scalars.items():
            out.append(f"{k} = {scalar(v)}\n")
        for k, v in table.items():
            if isinstance(v, dict):
                emit(v, f"{prefix}.{k}" if prefix else k)
            elif isinstance(v, list) and v and isinstance(v[0], dict):
                for item in v:
                    header = f"[[{prefix}.{k}]]" if prefix else f"[[{k}]]"
                    out.append(f"\n{header}\n")
                    for ik, iv in item.items():
                        if isinstance(iv, dict):
                            out.append(f"{ik} = {scalar(iv)}\n")
                        elif isinstance(iv, list) and iv and isinstance(iv[0], dict):
                            for it in iv:
                                out.append(f"\n[[{header[2:-2]}.{ik}]]\n")
                                for a, b in it.items():
                                    out.append(f"{a} = {scalar(b)}\n")
                        else:
                            out.append(f"{ik} = {scalar(iv)}\n")
    emit(cfg, "")
    return "".join(out)


class Sandbox:
    def __init__(self, root: Path, *, bin: str, token: str, config: dict, scenario: dict | None,
                 web_port: int | None = None, env_extra: dict | None = None, git_init=True,
                 register_salt: str = "kav"):
        self.root = root
        self.bin = bin
        self.token = token
        self.home = root / "home"
        self.tmp = root / "tmp"
        self.data = root / "data"
        self.ws = root / "ws"
        for d in (self.home, self.tmp, self.xdg("CONFIG"), self.xdg("DATA"), self.xdg("CACHE"), root / "scn"):
            d.mkdir(parents=True, exist_ok=True)
        os.chmod(self.tmp, 0o1777)
        if not self.data.exists():
            self.data.mkdir(mode=0o700)
        if not self.ws.exists():
            self.ws.mkdir()
        if git_init and not (self.ws / ".git").exists():
            genv = {"PATH": os.environ.get("PATH", ""), "HOME": str(self.home),
                    "GIT_AUTHOR_NAME": "kav", "GIT_AUTHOR_EMAIL": "kav@example.invalid",
                    "GIT_COMMITTER_NAME": "kav", "GIT_COMMITTER_EMAIL": "kav@example.invalid",
                    "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_SYSTEM": "/dev/null",
                    "GIT_CONFIG_NOSYSTEM": "1"}
            (self.ws / "AGENTS.md").write_text("# workspace\n\nA clean verification workspace.\n")
            subprocess.run(["git", "init", "-q", "-b", "main"], cwd=self.ws, env=genv, check=False)
            subprocess.run(["git", "add", "-A"], cwd=self.ws, env=genv, check=False)
            subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=self.ws, env=genv, check=False)
        self.config_path = root / "ka-agent.toml"
        self.config_path.write_text(toml_dumps(config))
        self.scenario_path = None
        if scenario is not None:
            self.scenario_path = root / "scenario.json"
            self.scenario_path.write_text(__import__("json").dumps(scenario, indent=1))
        self.web_port = web_port
        self.env_extra = env_extra or {}

    def xdg(self, kind: str) -> Path:
        return self.root / "xdg" / kind.lower()

    def env(self, extra: dict | None = None) -> dict[str, str]:
        env = {
            "PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            "HOME": str(self.home),
            "TMPDIR": str(self.tmp),
            "XDG_CONFIG_HOME": str(self.xdg("CONFIG")),
            "XDG_DATA_HOME": str(self.xdg("DATA")),
            "XDG_CACHE_HOME": str(self.xdg("CACHE")),
            "LANG": "C.UTF-8",
            "TZ": "Europe/Madrid",
            "KA_AGENT_HOME": str(self.home / ".ka-agent"),
            "KA_AGENT_DATA_DIR": str(self.data),
            "KA_AGENT_CONFIG": str(self.config_path),
            "KA_AGENT_SECRET_TELEGRAM_BOT_TOKEN": self.token,
        }
        env.update(self.env_extra)
        if extra:
            env.update(extra)
        return env

    # ------------------------------------------------------------ fs oracle
    ROOTS = ("home", "tmp", "xdg", "data", "ws")

    def snapshot(self, roots=ROOTS, *, hash_limit=2_000_000) -> dict[str, tuple]:
        snap: dict[str, tuple] = {}
        for r in roots:
            base = self.root / r
            for p in base.rglob("*"):
                rel = str(p.relative_to(self.root))
                try:
                    st = p.lstat()
                except FileNotFoundError:
                    continue
                import stat as _stat
                if p.is_symlink():
                    snap[rel] = ("link", os.readlink(p))
                elif p.is_dir():
                    snap[rel] = ("dir", st.st_mode & 0o777)
                elif _stat.S_ISREG(st.st_mode):
                    h = ""
                    if st.st_size <= hash_limit:
                        h = hashlib.sha256(p.read_bytes()).hexdigest()[:16]
                    snap[rel] = ("file", st.st_size, st.st_mode & 0o777, h)
                else:  # sockets, fifos, devices
                    snap[rel] = ("special", st.st_mode & 0o777)
        return snap

    def diff(self, before: dict, after: dict, ignore: str = r"state\.db-(wal|shm)$|admin\.sock$|instance\.lock$|/\.git/") -> dict:
        ign = re.compile(ignore)
        out = {"added": [], "removed": [], "changed": []}
        for k in sorted(set(before) | set(after)):
            if ign.search(k):
                continue
            a, b = before.get(k), after.get(k)
            if a is None:
                out["added"].append(k)
            elif b is None:
                out["removed"].append(k)
            elif a != b:
                out["changed"].append(k)
        return out

    def files(self, sub: str = "ws") -> list[str]:
        base = self.root / sub
        return sorted(str(p.relative_to(base)) for p in base.rglob("*") if p.is_file())

    def destroy(self):
        shutil.rmtree(self.root, ignore_errors=True)

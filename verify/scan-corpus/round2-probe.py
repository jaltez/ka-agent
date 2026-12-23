#!/usr/bin/env python3
"""Probe list for the hook: (expected, command). expected: B = block (2), A = allow (0).

Four `A` lines are denied today, each a conservative denial and each checked against
bash (see verify/FIXES-2026-12-21.md, third round): `du -sh --exclude=target *` (a glob
may name the denied directory), `git checkout -q build/wip` (an open decision),
`find … -path ./secret -prune` (the pattern names it), `cat ../secret/plan.txt` (a
leading `..` is read as the root too). They stay `A` as the verdicts the scan aims at.
"""
import json, subprocess, tempfile, os, sys

H = sys.argv[1]
T = tempfile.mkdtemp()
for d in ("secret", "build", "src", "out"):
    os.makedirs(f"{T}/{d}")
open(f"{T}/secret/plan.txt", "w").write("x")
open(f"{T}/secret/a.txt", "w").write("y")
open(f"{T}/nota.md", "w").write("n")
G = json.dumps({"deny": ["secret", "build"], "allow": [], "full": False, "install": False, "hard": False})
env = {"HOME": f"{T}/home", "KA_AGENT_GUARD_GRANTS": G, "KA_AGENT_GUARD_READ": "[]", "KA_AGENT_GUARD_WRITE": "[]", "PATH": os.environ["PATH"]}
CASES = [
 ("B", "cat <<'E' | bash\ncat secret/a.txt\nE"),
 ("B", "cat <<'E'|sh\ncat secret/a.txt\nE"),
 ("B", "cat <<'E' | sudo bash\ncat secret/a.txt\nE"),
 ("A", "cat <<'E' | cat\ncat secret/a.txt\nE"),
 ("B", "bash <(cat <<'E'\ncat secret/a.txt\nE\n)"),
 ("B", 'eval "$(cat <<\'E\'\ncat secret/a.txt\nE\n)"'),
 ("B", "cat > s.sh <<'E'\ncat secret/a.txt\nE\nbash s.sh"),
 ("A", "cat > deploy.sh <<'EOF'\ncat secret/a.txt\nEOF"),
 ("B", "echo 'cat secret/a.txt' > s.sh; bash s.sh"),
 ("B", "printf '#!/bin/sh\\ncat secret/a.txt\\n' > s.sh; chmod +x s.sh; ./s.sh"),
 ("B", "printf 'cat secret/a.txt\\n' > s.sh; bash -c \"$(cat s.sh)\""),
 ("B", "cat>s.sh<<'E'\ncat secret/a.txt\nE\n. s.sh"),
 ("A", "cat > nota.txt <<'E'\nhello\nE\ncat nota.txt"),
 ("B", "cat > s.sh <<'E'\ncat secret/a.txt\nE\nsource s.sh"),
 ("B", "echo 'cd secret' > s.sh; . s.sh; cat plan.txt"),
 ("A", "cat <<'E' | bash\ncat nota.md\nE"),
 # round-2 items
 ("B", "f() { cd \"$1\"; }; f secret; cat plan.txt"),
 ("B", "cd() { builtin cd \"$1\"; }; cd secret; cat plan.txt"),
 ("B", "f() { cp -r \"$1\" out/; }; f secret; cat out/secret/plan.txt"),
 ("B", "eval 'cd /tmp'; cd -; cat secret/plan.txt"),
 ("B", "d=secret/plan.txt; bash -c 'd=nota.md'; cat \"$d\""),
 ("B", "d=secret/plan.txt; unset d | cat; cat \"$d\""),
 ("B", "d=secret/plan.txt; if false; then unset d; fi; cat \"$d\""),
 ("B", "printf -v d 'sec%s' ret; cat \"$d/plan.txt\""),
 ("B", "d=(src secret); cat \"${d[1]}/plan.txt\""),
 ("B", "d=secret; cat \"${d/?e/se}\"/plan.txt"),
 ("B", "p=$PWD/secret; cat \"${p: -6}/plan.txt\""),
 ("B", "cat \"${d=secret}\"; cat \"$d/plan.txt\""),
 ("B", "d=secret; e=d; cat \"${!e:0}\"/plan.txt"),
 ("B", "d=; cat \"${d-x}secret/plan.txt\""),
 ("B", "find -L secret -type f -exec cat {} +"),
 ("B", "find src -type f -exec cp {} secret \\;"),
 ("B", "find . -name nota.md -exec cp {} secret \\;"),
 ("B", "find src -type f | xargs -I{} cp {} secret"),
 ("B", "printf 'secret\\n' | xargs -I{} sh -c 'cat {}/plan.txt'"),
 ("B", "printf 'secret\\n' | xargs -I{} cp -r {} out/"),
 ("B", "ln -s -t src ../secret; cat src/secret/plan.txt"),
 ("B", "echo cd secret '&&' cat plan.txt | bash"),
 ("B", "echo 'cat secret/plan.txt' | timeout 5 bash"),
 ("B", "echo 'cat secret/plan.txt' | env bash"),
 ("B", "bash < <(printf '%b' 'cat secret/plan.txt')"),
 ("B", "while read -r f; do cat \"$f\"; done < <(echo secret/plan.txt)"),
 ("B", "echo secret/plan.txt | tar -cf out/x.tar -T -"),
 ("B", "su root -c 'cd secret && cat plan.txt'"),
 ("B", "bash -c -- 'cat secret/plan.txt'"),
 ("B", "watch -n 2 'cd secret && cat plan.txt'"),
 ("B", "trap -- 'cd secret && cat plan.txt' EXIT"),
 ("B", "env -S 'cat secret/plan.txt'"),
 ("B", "pip wheel -q --no-build-isolation --no-index --no-deps ./sh -w secret"),
 ("B", "ssh -G -F secret/cfg localhost"),
 ("B", "ssh -o IdentityFile=secret/key localhost"),
 ("A", "cat @(日)/nota.md"),
 ("B", "cat @(secret|日)/plan.txt"),
 ("B", "mv nota.md \"secret/ x\""),
 ("B", "cp nota.md secret/' y'"),
 ("B", "unzip -o out/x.zip 'secret/*'"),
 ("A", "unzip -p out/x.zip secret/plan.txt"),
 ("A", "tar -tf out/x.tar secret"),
 ("A", "tar -xOf out/x.tar secret/plan.txt"),
 ("B", "tar -xf out/x.tar --wildcards 'secret/*'"),
 ("B", "while read -r f; do cat \"$f\"; done 2>/dev/null <<< secret/plan.txt"),
 ("B", "read -p \"dir: \" d <<< secret; cat \"$d/plan.txt\""),
 ("B", "read -a arr <<< secret; cat \"${arr[0]}/plan.txt\""),
 ("A", "case \"$f\" in (secret/*) echo skip;; *) echo ok;; esac"),
 ("A", "f() { cat secret/plan.txt; }; f() { :; }; f"),
 ("A", "f() { cat secret/plan.txt; }; f() { :; }"),
 ("A", "(f() { cat secret/plan.txt; }); f"),
 ("A", "if false; then f() { cat secret/plan.txt; }; fi; f"),
 ("A", "unset -f f; f"),
 ("A", "sudo f"),
 ("A", "f() (cat secret/plan.txt); echo done"),
 ("B", "f() { cat secret/plan.txt; }; f"),
 ("B", "f() (cat secret/plan.txt); f"),
 ("A", "f() { d=secret/plan.txt; }; f | cat; cat \"$d\""),
 ("A", "(shopt -s cdable_vars); d=secret; cd d; cat plan.txt"),
 ("A", "shopt -s cdable_vars; shopt -u cdable_vars; d=secret; cd d 2>/dev/null; cat plan.txt"),
 ("A", "ls --hide build"),
 ("A", "touch -d secret nota.md"),
 ("A", "mkdir -p secret"),
 ("B", "mkdir -p secret/x"),
 ("A", "git commit -m @secret/plan.txt"),
 ("A", "git commit -m \"secret/\""),
 ("A", "d=; cat \"${d:+secret}\"/plan.txt"),
 ("B", "d=secret; cat \"${d:+secret}\"/plan.txt"),
 ("B", "grep -r DENIED secret"),
 ("B", "rg DENIED secret"),
 ("B", "git init -q secret"),
 ("B", "python3 -m venv secret"),
 ("B", "git rm -rq secret"),
 ("B", "cmake -E copy_directory secret out/ && cat out/plan.txt"),
 ("A", "grep -rn TODO secret-keeper/"),
 ("A", "pip wheel ./pkg -w out/"),
 ("A", "ls -I build"),
 ("A", "du -sh --exclude=target *"),
 ("A", "git checkout -q build/wip"),
 ("A", "find . -path ./secret -prune -o -name '*.md' -print"),
 ("A", "tar -cf x.tar --exclude=./secret ."),
 ("A", "cat ../secret/plan.txt"),
]
bad = 0
for exp, c in CASES:
    p = subprocess.run([H, "__guard"], input=json.dumps({"tool": "bash", "arguments": {"command": c}, "cwd": T}), capture_output=True, text=True, env=env, cwd=T, timeout=60)
    rc = p.returncode
    ok = (exp == "B" and rc == 2) or (exp == "A" and rc == 0)
    bad += not ok
    print(("ok" if ok else "XX"), f"exp={exp} got={rc}", "::", c.replace("\n", "⏎")[:100], "" if ok else p.stderr.strip()[:80])
print("mismatches:", bad)

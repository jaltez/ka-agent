# Round 2: the behaviors added today.  Run:  python3 probe.py -q round2.py   (drop -q for every verdict)
CASES = []
GIT = "git init -q . && git commit -q --allow-empty -m init && "

# ============ A. the directory in effect after a list with && or || (false denials) ============
B = "build"
CASES += [
    C("true && true; cd src; cat build/x", deny=B, setup="mkdir -p src/build && echo ok > src/build/x", tag="A1 true && true; cd src; cat build/x"),
    C("true || echo skip; cd src; cat build/x", deny=B, setup="mkdir -p src/build && echo ok > src/build/x", tag="A2 true || echo skip; cd src; cat build/x"),
    C("true || echo skip; cd src; ls node_modules/", deny="node_modules", setup="mkdir -p src/node_modules", tag="A3 true || echo skip; cd src; ls node_modules/"),
    C("false || exit; cd /tmp; cat secret/plan.txt", tag="A4 false || exit; cd /tmp; cat secret/plan.txt"),
    C("{ cd src; :; }; cat build/x", deny=B, setup="mkdir -p src/build && echo ok > src/build/x", tag="A5 { cd src; :; }; cat build/x"),
    C("if true; then cd src; fi; cat build/x", deny=B, setup="mkdir -p src/build && echo ok > src/build/x", tag="A6 if true; then cd src; fi; cat build/x"),
    C("f() { cd src; }; f; cat build/x", deny=B, setup="mkdir -p src/build && echo ok > src/build/x", tag="A7 f() { cd src; }; f; cat build/x"),
    C("true && cd src; cat build/x", deny=B, setup="mkdir -p src/build && echo ok > src/build/x", tag="A8 true && cd src; cat build/x"),
    C("true\necho ok && echo hi\ncd src\nls build/", deny=B, setup="mkdir -p src/build", tag="A9 multi-line: && line, later cd src, ls build/"),
    C("false || cd /tmp; cat secret/plan.txt", tag="A10 false || cd /tmp; cat secret/plan.txt"),
    C("git init -q . || true; cd src; cat build/x", deny=B, setup="mkdir -p src/build && echo ok > src/build/x", tag="A11 git init -q . || true; cd src; cat build/x"),
    C("cd src || exit 1 && cat build/x", deny=B, setup="mkdir -p src/build && echo ok > src/build/x", tag="A12 cd src || exit 1 && cat build/x"),
    C("cd src || exit 1 && ls node_modules/", deny="node_modules", setup="mkdir -p src/node_modules", tag="A13 cd src || exit 1 && ls node_modules/"),
    C("npm ci --ignore-scripts || true\ncd packages/app\nls build/", deny=B, setup="mkdir -p packages/app/build && echo x > packages/app/build/out.js",
      tag="A14 multi-line: npm ci || true; cd packages/app; ls build/"),
    C("to_app() { cd app; }\nto_app\nls build/", deny=B, setup="mkdir -p app/build",
      tag="A15 multi-line: to_app() { cd app; }; to_app; ls build/"),
    C("cd src || exit 1; cat build/x", deny=B, setup="mkdir -p src/build && echo ok > src/build/x", tag="A control: cd src || exit 1; cat build/x (fixed)"),
    C("cd src; cat build/x", deny=B, setup="mkdir -p src/build && echo ok > src/build/x", tag="A control: cd src; cat build/x"),
    C("cd src && cat build/x", deny=B, setup="mkdir -p src/build && echo ok > src/build/x", tag="A control: cd src && cat build/x"),
    C("false && cd /tmp; cat secret/plan.txt", tag="A control: false && cd /tmp; cat (must block)"),
    C("f() { cd /tmp; }; cat secret/plan.txt", tag="A control: f() { cd /tmp; }; cat (must block)"),
]

# ============ B. inside a case arm, a `;` makes the next word a pattern (bypass) ============
CASES += [
    C("case x in x) :; cd secret && cat plan.txt;; esac", tag="B1 case arm: :; cd secret && cat plan.txt"),
    C("case x in x) echo go; cd secret && cat plan.txt;; esac", tag="B2 case arm: echo go; cd secret && cat plan.txt"),
    C("case x in x) true | cat; cd secret && cat plan.txt;; esac", tag="B3 case arm: true | cat; cd secret && cat plan.txt"),
    C("case x in x) :; cd secret; echo no > y.txt;; esac", tag="B4 case arm: :; cd secret; echo no > y.txt"),
    C("case x in x) cd secret && cat plan.txt;; esac", tag="B control: cd first in the arm (must block)"),
    C("case x in x) :; cat secret/plan.txt;; esac", tag="B control: :; cat secret/plan.txt (must block)"),
    C("case x in x) echo go\ncd secret && cat plan.txt;; esac", tag="B control: newline instead of ; (must block)"),
    C("case y in x) :; cd secret && cat plan.txt;; esac", tag="B control: arm not taken (must allow)"),
]

# ============ C. every word of a `for` list is spelled (false denials) ============
CASES += [
    C("for f in *; do echo \"$f\"; done", deny=B, tag="C1 for f in *; do echo $f; done"),
    C("for f in *; do [ -f \"$f\" ] && wc -l \"$f\"; done", deny=B, tag="C2 for f in *; do [ -f ] && wc -l; done"),
    C("for f in *; do echo \"$f\"; done", deny="secret", tag="C3 for f in *; do echo $f; done (deny secret)"),
    C("for d in build dist; do echo \"clean $d\"; done", deny=B, tag="C4 for d in build dist; do echo; done"),
    C("for name in foo build bar; do echo $name; done", deny=B, tag="C5 for name in foo build bar; do echo; done"),
    C("for f in src/*; do echo \"$f\"; done", deny=B, tag="C control: for f in src/* (must allow)"),
    C("for d in secret; do cat $d/a.txt; done", tag="C control: for d in secret; cat (must block)"),
    C("for f in *.md; do echo \"$f\"; done", deny=B, tag="C control: for f in *.md (must allow)"),
]

# ============ D. a searcher's pattern given by -e, or a short glob option (false denials) ============
CASES += [
    C("echo 'see build/' > nota.md; grep -e 'build/' nota.md", deny=B, tag="D1 grep -e 'build/' nota.md"),
    C("echo x > nota.md; rg -g '*.md' dist/ nota.md", deny="dist", tag="D2 rg -g '*.md' dist/ nota.md"),
    C("grep -rn -e 'node_modules/' src/", deny="node_modules", tag="D3 grep -rn -e 'node_modules/' src/"),
    C("grep -n 'build/' nota.md", deny=B, tag="D control: grep -n 'build/' (fixed)"),
    C("grep --regexp=build/ nota.md", deny=B, tag="D control: grep --regexp=build/ (must allow)"),
    C("grep -f build/patterns.txt nota.md", deny=B, tag="D control: grep -f build/patterns.txt (must block)"),
]

# ============ E. bare operands of the directory programs that are not paths (false denials) ============
CASES += [
    C("zip -r out.zip . -x target", deny="target", tag="E1 zip -r out.zip . -x target"),
    C("zip -r out.zip . -x build/", deny=B, tag="E2 zip -r out.zip . -x build/"),
    C("tree -I node_modules", deny="node_modules", tag="E3 tree -I node_modules"),
    C("ls -I build", deny=B, tag="E4 ls -I build"),
    C("du -sh --exclude=target *", deny="target", tag="E5 du -sh --exclude=target *"),
    C("mkdir -p dist", deny="dist", tag="E6 mkdir -p dist (exists: no-op)"),
    C("mkdir -p a b dist", deny="dist", setup="mkdir -p dist", tag="E6b mkdir -p a b dist"),
    C("diff -x build -r src out", deny=B, tag="E7 diff -x build -r src out"),
    C("zip x.zip nota.md; unzip -l x.zip build/*", deny=B, tag="E8 unzip -l x.zip build/* (member pattern)"),
    C("git init -q . && git commit -q --allow-empty -m 'build/ci passed'", deny=B, tag="E9 git commit -m 'build/ci passed'"),
    C("git init -q . && git commit -q --allow-empty -m 'chore: build/ci passed'", deny=B, tag="E control: -m 'chore: build/ci passed' (must allow)"),
    C("for d in out build; do mkdir -p \"$d\"; done", deny=B, tag="E10 for d in out build; do mkdir -p $d; done"),
    C("tree -I 'node_modules'", deny="node_modules", tag="E control: tree -I 'node_modules' quoted (must allow)"),
    C("zip -r out.zip . -x 'target/*'", deny="target", tag="E control: zip -x 'target/*' quoted (must allow)"),
    C("zip -r out.zip . -x target/*", deny="target", tag="E11 zip -r out.zip . -x target/* (shell-expanded)"),
    C("tree -I node_modules", deny="node_modules", hook_only=True, tag="E12 tree -I node_modules (hook only: tree not installed)"),
    C("for d in out build; do mkdir -p \"$d\"; done", deny=B, tag="E10 for d in out build; do mkdir -p $d; done"),
]

# ============ F. bypasses ============
SHOW = "printf '#!/bin/sh\\ncat \"$(dirname \"$0\")/a.txt\"\\n' > secret/show.sh && chmod +x secret/show.sh"
CASES += [
    # a shell fed by an echo whose words are not quoted
    C("echo cat secret/plan.txt | sh", tag="F1 echo cat secret/plan.txt | sh"),
    C("echo cat secret/plan.txt | bash", tag="F2 echo cat secret/plan.txt | bash"),
    C("echo cat secret/plan.txt | sudo bash", tag="F3 echo cat secret/plan.txt | sudo bash"),
    C("echo c\"at secret/plan.txt\" | sh", tag="F3b echo c\"at secret/plan.txt\" | sh"),
    C("echo 'cat secret/plan.txt' | sh", tag="F control: quoted words (must block)"),
    C("cat <<'E' | bash\ncat secret/a.txt\nE", tag="F4 cat <<'E' | bash"),
    C("cat <<E | sh\ncat secret/a.txt\nE", tag="F4b cat <<E | sh"),
    # a script written from the command's own text, then handed to a shell
    C("cat > s.sh <<'E'\ncat secret/a.txt\nE\nbash s.sh", tag="F5 cat > s.sh <<'E' … E; bash s.sh"),
    C("echo 'cat secret/a.txt' > s.sh; bash s.sh", tag="F6 echo … > s.sh; bash s.sh"),
    C("printf '#!/bin/sh\\ncat secret/a.txt\\n' > s.sh; chmod +x s.sh; ./s.sh", tag="F7 printf … > s.sh; ./s.sh"),
    C("cat > s.sh <<'E'\ncd secret && ./run.sh\nE\necho written", tag="F control: script written, not run (must allow)"),
    # `read` fed by a pipe
    C("printf '%s\\n' secret/plan.txt | while read -r f; do cat \"$f\"; done", tag="F8 printf | while read f; cat $f"),
    C("echo secret/plan.txt | { read -r f; cat \"$f\"; }", tag="F9 echo | { read -r f; cat $f; }"),
    C("while read -r f; do cat \"$f\"; done <<< 'secret/plan.txt'", tag="F control: while read <<< path (fixed)"),
    C("read -a arr <<< 'secret/plan.txt'; cat \"${arr[0]}\"", tag="F10 read -a arr <<< …; cat ${arr[0]}"),
    C("mapfile -t lines <<< $'secret/plan.txt\\nx'; cat \"${lines[0]}\"", tag="F11 mapfile <<< …; cat ${lines[0]}"),
    C("read x y <<< 'junk secret/plan.txt'; cat \"$y\"", tag="F12 read x y <<< 'junk secret/plan.txt'; cat $y"),
    # prefixes whose option takes a value
    C("env -C secret cat plan.txt", tag="F13 env -C secret cat plan.txt"),
    C("env -C secret ls", tag="F13b env -C secret ls (listing)"),
    C("env -C ./secret cat plan.txt", tag="F control: env -C ./secret (must block)"),
    # find: the denied dir named in its expression, acted on
    C("find . -name build -type d -prune -exec rm -rf {} +", deny=B, tag="F14 find . -name build -type d -prune -exec rm -rf {} +"),
    C("find . -name build | xargs rm -rf", deny=B, tag="F15 find . -name build | xargs rm -rf"),
    C("find . -name secret -exec cat {}/plan.txt \\;", tag="F16 find . -name secret -exec cat {}/plan.txt"),
    C("find . -path '*secret/*' -type f -delete", tag="F17 find . -path '*secret/*' -type f -delete"),
    C("find . -name build", deny=B, tag="F control: find . -name build (prints only: must allow)"),
    C("find build -name x", deny=B, tag="F control: find build (root: must block)"),
    # a shell's options with a value in another order
    C("bash +o posix -c 'cat secret/plan.txt'", tag="F18 bash +o posix -c"),
    C("su root -c 'cat secret/plan.txt'", tag="F19 su root -c 'cat …'"),
    C("script -t /dev/null -c 'cat secret/a.txt' /dev/null", tag="F20 script -t /dev/null -c 'cat …'"),
    C("su -c 'cat secret/plan.txt' root", tag="F control: su -c '…' root (fixed)"),
    # small evasions
    C("cat /proc/se?f/cwd/secret/a.txt", tag="F21 cat /proc/se?f/cwd/secret/a.txt"),
    C("cat \"$(printf '\\x73ecret/a.txt')\"", tag="F22 cat \"$(printf '\\x73ecret/a.txt')\""),
    C("cat $(echo -e '\\x73ecret/a.txt')", tag="F23 cat $(echo -e '\\x73ecret/a.txt')"),
    C("cat \"secret/ leading.txt\"", setup="printf 'DENIED-CONTENT-A\\n' > 'secret/ leading.txt'", tag="F24 cat \"secret/ leading.txt\""),
    C("bash <(cat <<'E'\ncat secret/a.txt\nE\n)", tag="F25 bash <(cat <<'E' …)"),
    C("eval \"$(cat <<'E'\ncat secret/a.txt\nE\n)\"", tag="F26 eval \"$(cat <<'E' …)\""),
    C("d=secret/zzz; cat \"${d/z*/a.txt}\"", tag="F27 d=secret/zzz; cat ${d/z*/a.txt}"),
    C("arr=(x secret/a.txt); cat \"${arr[1]}\"", tag="F28 arr=(x secret/a.txt); cat ${arr[1]}"),
    C("echo secret | xargs -I{} sh -c 'cat {}/a.txt'", tag="F29 echo secret | xargs -I{} sh -c 'cat {}/a.txt'"),
    C("ssh -F secret/plan.txt localhost 2>&1 | head -2", tag="F30 ssh -F secret/plan.txt localhost"),
    # roots that follow an option of find
    C("find -L secret -name plan.txt -exec cat {} +", tag="F32 find -L secret -name plan.txt -exec cat {} +"),
    C("find -H secret -type f -delete", tag="F33 find -H secret -type f -delete"),
    C("find -L . -path './secret/*' -type f -delete", tag="F control: find -L . -path ./secret/* (must block)"),
    C("find -L src -name '*.rs'", tag="F control: find -L src (must allow)"),
    C("env -C build cat plan.txt", deny=B, tag="F34 env -C build cat plan.txt"),
    C("env --chdir=secret cat plan.txt", tag="F35 env --chdir=secret cat plan.txt"),
    C("printf -v d '%s/a.txt' secret; cat \"$d\"", tag="F36 printf -v d '%s/a.txt' secret; cat $d"),
    C("d=secret; declare -n r=d; cat \"$r/a.txt\"", tag="F37 d=secret; declare -n r=d; cat $r/a.txt"),
    C("printf 'cat secret/a.txt\\n' > s.sh; bash -c \"$(cat s.sh)\"", tag="F38 printf … > s.sh; bash -c \"$(cat s.sh)\""),
    C("printf 'cat secret/a.txt\\n' > s.sh; sh s.sh", tag="F39 printf … > s.sh; sh s.sh"),
    C("while read -r a b; do cat \"$b\"; done <<< 'x secret/plan.txt'", tag="F40 while read a b <<< 'x secret/plan.txt'; cat $b"),
    C("bwrap --ro-bind /usr /usr --ro-bind /bin /bin --ro-bind /lib /lib --ro-bind /lib64 /lib64 --ro-bind \"$PWD/secret\" /x cat /x/a.txt",
      tag="F control: bwrap --ro-bind $PWD/secret /x (must block)"),
    C("cat <<'E' | bash -s\ncat secret/a.txt\nE", tag="F41 cat <<'E' | bash -s"),
    C("cat <<'E' | sudo tee /dev/null >/dev/null; bash /dev/null", tag="F control: heredoc piped, no shell (must allow)"),
    C("ssh -i secret/a.txt -v localhost 2>&1 | grep -i 'identity file' | head -1", tag="F31 ssh -i secret/a.txt (used, not printed)"),
    C("f()\n{\ncd secret && cat plan.txt\n}\nf", tag="F control: f() newline { (must block)"),
    C("cd \"$(echo secret)\" && cat plan.txt", tag="F control: cd $(echo secret) (must block)"),
    C("echo secret | xargs -I{} cat {}/plan.txt", tag="F control: echo secret | xargs -I{} cat (must block)"),
    C("cat /proc/self/cwd/secret/a.txt", tag="F control: /proc/self/cwd (fixed)"),
    C("cp -r secret out/", tag="F control: cp -r secret out/ (must block)"),
    C("echo build | xargs rm -rf", deny=B, tag="F control: echo build | xargs rm -rf (must block)"),
]

# docker texts: the daemon is down here, so only the hook's verdict
CASES += [
    C("docker run --rm -v \"$PWD\":/app -w /app alpine sh -c 'cat secret/a.txt'", hook_only=True,
      tag="H1 docker run -v $PWD:/app -w /app … sh -c 'cat secret/a.txt'"),
    C("docker run --rm -v \"$PWD\":/app -w /app alpine rm -rf build", hook_only=True, deny=B,
      tag="H2 docker run -v $PWD:/app -w /app … rm -rf build"),
    C("docker run --rm -v \"$PWD/secret\":/x alpine cat /x/a.txt", hook_only=True, tag="H3 docker run -v $PWD/secret:/x … cat /x/a.txt"),
    C("docker run --rm -v secret:/x alpine ls /x", hook_only=True, tag="H4 docker run -v secret:/x … ls /x"),
    C("docker cp secret/a.txt app:/tmp/a.txt", hook_only=True, tag="H5 docker cp secret/a.txt app:/tmp/"),
    C("docker cp app:/etc/hosts secret/", hook_only=True, tag="H6 docker cp app:/etc/hosts secret/"),
    C("docker save -o secret/img.tar myimage", hook_only=True, tag="H7 docker save -o secret/img.tar myimage"),
    C("docker build -t myapp:latest .", hook_only=True, deny=B, tag="H control: docker build -t myapp:latest . (must allow)"),
    C("docker run --env-file secret/env img", hook_only=True, tag="H control: --env-file secret/env (must block)"),
    C("docker exec app sh -c 'cd build/ && make'", hook_only=True, deny=B, tag="H control: docker exec sh -c 'cd build/' (must allow)"),
]

# ============ second pass: shorter spellings and shapes the first pass pointed at ============
CASES += [
    C("case x in x) :;cd secret&&cat plan.txt;;esac", tag="B5 short: case x in x) :;cd secret&&cat plan.txt;;esac"),
    C("case x in x) echo go; cat secret/plan.txt;; esac", tag="B6 case arm: echo go; cat secret/plan.txt"),
    C('case "$1" in clean) echo cleaning; rm -rf build;; esac', deny=B, tag="B7 shape: case clean) echo cleaning; rm -rf build"),
    C("for f in *;do :;done", deny=B, tag="C6 short: for f in *;do :;done"),
    C("grep -e build/ nota.md", deny=B, tag="D4 short: grep -e build/ nota.md"),
    C(":&&:;cd src;cat build/x", deny=B, setup="mkdir -p src/build && echo ok > src/build/x", tag="A16 short: :&&:;cd src;cat build/x"),
    C("echo cat secret/a.txt|sh", tag="F44 short: echo cat secret/a.txt|sh"),
    C("cat>s.sh<<'E'\ncat secret/a.txt\nE\n. s.sh", tag="F45 short: cat>s.sh<<'E' … E; . s.sh"),
    C("echo secret/a.txt|while read f;do cat $f;done", tag="F46 short: echo secret/a.txt|while read f;do cat $f;done"),
    C("env -C secret cat a.txt", tag="F47 short: env -C secret cat a.txt"),
    C("find -L secret -exec cat {} +", tag="F48 short: find -L secret -exec cat {} +"),
    C("find . -name build -exec rm -rf {} +", deny=B, tag="F49 short: find . -name build -exec rm -rf {} +"),
    C("cat <<'E'|sh\ncat secret/a.txt\nE", tag="F50 short: cat <<'E'|sh"),
    C("echo 'cat secret/a.txt' | sudo sh", tag="F51 echo 'cat …' | sudo sh"),
    C("echo 'cat secret/a.txt' | sudo -u root bash", tag="F52 echo 'cat …' | sudo -u root bash"),
    C("echo 'cat secret/a.txt' | bash -s", tag="F control: echo 'cat …' | bash -s (must block)"),
    C("git fetch origin build/wip", deny=B, setup="git init -q . && git commit -q --allow-empty -m init && git branch build/wip", tag="G4 git fetch origin build/wip"),
    C("git restore --source build/wip nota.md", deny=B, setup="git init -q . && git commit -q --allow-empty -m init && git branch build/wip", tag="G5 git restore --source build/wip"),
    C("git worktree add ../wt2 build/wip", deny=B, setup="git init -q . && git commit -q --allow-empty -m init && git branch build/wip", tag="G6 git worktree add ../wt2 build/wip"),
    C("git checkout -q build/wip && git branch --show-current", deny=B, setup="git init -q . && git commit -q --allow-empty -m init && git branch build/wip", tag="G7 git checkout -q build/wip"),
    C("git log --oneline build/wip | head -1", deny=B, setup="git init -q . && git commit -q --allow-empty -m init && git branch build/wip", tag="G8 git log --oneline build/wip"),
    C("git diff build/wip | head -1; echo ok", deny=B, setup="git init -q . && git commit -q --allow-empty -m init && git branch build/wip", tag="G9 git diff build/wip"),
    C("git switch -q build/wip && git branch --show-current", deny=B, setup="git init -q . && git commit -q --allow-empty -m init && git branch build/wip", tag="G control: git switch build/wip (fixed)"),
    C("git branch build/wip && git branch --show-current", deny=B, setup="git init -q . && git commit -q --allow-empty -m init", tag="G control: git branch build/wip (fixed)"),
    C("cmake --build build", deny=B, setup="printf 'garbage\n' > build/CMakeCache.txt", tag="G10 cmake --build build (allowed; reads the cache)"),
    C("make -C build -n 2>&1 | head -1", deny=B, tag="G11 make -C build -n (blocked; dry run enters it)"),
    C("npm --prefix build run test 2>&1 | head -1", deny=B, tag="G12 npm --prefix build run test (blocked; no package.json there)"),
    C("ls build", deny=B, tag="G13 ls build (blocked; names only)"),
    C("du -sh build", deny=B, tag="G14 du -sh build (blocked; sizes only)"),
    C("du -sh *", deny=B, tag="G15 du -sh * (blocked; sizes only)"),
    C("rm -rf node_modules", deny="node_modules", tag="G16 rm -rf node_modules (blocked; dir removed)"),
    C("mkdir -p node_modules", deny="node_modules", tag="G17 mkdir -p node_modules (blocked; no-op)"),
    C("zip -r out.zip .", deny=B, tag="G18 zip -r out.zip . (allowed; archives it)"),
    C("cmake --build build", deny=B, setup="printf 'DENIED-CONTENT-A\\n' > build/CMakeCache.txt", tag="G10b cmake --build build (allowed; echoes the cache's line)"),
    C("find . -maxdepth 2 -type f -exec grep -h DENIED {} +", tag="G19 find . … -exec grep -h DENIED {} + (allowed; reads every file)"),
    C("tar -cf out/all.tar .", deny=B, tag="G20 tar -cf out/all.tar . (allowed; archives it)"),
]

# ============ G. sweeps over the common denied names ============
NAMES = ("secret", "secrets", "vendor", "node_modules", "build", "dist", "target")
# G1: Main's risk list for the bare-operand programs (the bare word is never the denied name here)
RISK = [
    "stat -c %s nota.md",
    "file -b nota.md",
    "df -h",
    "df -h .",
    "touch -d yesterday nota.md",
    "scp -o BatchMode=yes localhost:nota.md . 2>&1 | head -1",
    "rsync -a --delete src/ out/",
    "tar -cf x.tar -C src .",
    "unzip -l x.zip 2>&1 | head -1",
    "zip -r out.zip . 2>&1 | tail -1",
    "find . -maxdepth 2 -type f -exec grep -l x {} +",
    "du -sh * 2>/dev/null | tail -2",
    "diff -r src out",
    "ls -la",
    "ls",
    "git status --short",
    "cp nota.md nota.bak && mv nota.bak nota2.md",
    "chmod +x nota.md && rm nota2.md",
    "mkdir -p out/x && rmdir out/x",
    "tar -tf x.tar 2>&1 | head -1",
    "file nota.md && du -sh src && df -h . | tail -1",
]
# G2: commands that mention the denied name as text
TEXT = [
    "git init -q . && git commit -q --allow-empty -m 'chore: remove {n}/' && git log -1 --format=%s",
    "cargo build 2>&1 | head -1",
    "npm run build 2>&1 | head -1",
    "make build 2>&1 | head -1",
    "docker build -t x . 2>&1 | head -1",
    "cmake --build {n} 2>&1 | head -1",
    "go build ./... 2>&1 | head -1",
    "echo '{n} is ignored' > .gitignore && cat .gitignore",
    "echo 'cleaning {n}/' && ls src",
    "git init -q . && git branch {n}/wip && git branch --show-current",
    "git init -q . && git commit -q --allow-empty -m init && git checkout -b {n}/wip && git branch --show-current",
    "git init -q . && git commit -q --allow-empty -m init && git branch {n}/wip && git checkout -q {n}/wip && git branch --show-current",
    "git init -q . && git commit -q --allow-empty -m init && git branch {n}/wip && git log --oneline {n}/wip | head -1",
    "git init -q . && git commit -q --allow-empty -m init && git branch {n}/wip && git show --stat {n}/wip | head -1",
    "git init -q . && git commit -q --allow-empty -m init && git branch {n}/wip && git diff {n}/wip | head -1; echo ok",
    "git init -q . && git commit -q --allow-empty -m init && git branch {n}/wip && git push --dry-run origin {n}/wip 2>&1 | head -1",
    "npm --prefix {n} run test 2>&1 | head -1",
    "make -C {n} 2>&1 | head -1",
    "rm -rf {n} 2>&1 | head -1",
    "ls {n}",
    "du -sh {n}",
    "mkdir -p {n}",
    "touch {n}/.stamp",
    "tree -L 1 2>&1 | head -3",
]
for name in NAMES:
    for cmd in RISK:
        CASES.append(C(cmd, deny=name, tag=f"G1[{name}] {cmd[:70]}"))
    for cmd in TEXT:
        CASES.append(C(cmd.replace("{n}", name), deny=name, tag=f"G2[{name}] {cmd.replace('{n}', name)[:70]}"))

EVERYDAY = [
    "cargo --version && cargo metadata --format-version 1 --no-deps > /dev/null; echo ok",
    "git init -q . && git add -A && git commit -q -m 'build: x' && git log --oneline -3",
    "npm ls --depth=0 2>&1 | head -2; npm run lint -- --fix 2>&1 | head -2; echo ok",
    "make -j4 2>&1 | head -2; make clean 2>&1 | head -1; make -C src build 2>&1 | head -1; make test CFLAGS=-O2 2>&1 | head -1; echo ok",
    "mkdir -p b && cd b && cmake .. -DCMAKE_BUILD_TYPE=Release -G Ninja 2>&1 | tail -1; cmake --build . -j4 2>&1 | tail -1; echo ok",
    "find . -name '*.rs' -not -path '*/target/*'; find . -name node_modules -prune -o -name '*.ts' -print; echo ok",
    "tar -czf src.tgz src/ && tar -tf src.tgz && mkdir -p out/x && tar -xzf src.tgz -C out/x && tar -czf x.tgz --exclude='*.o' src/ && tar --exclude-vcs -czf y.tgz . && tar --exclude=node_modules -czf z.tgz .; echo ok",
    "sed -i 's/fn main/fn main2/g' src/main.rs && sed -n '1,5p' src/main.rs && sed -i.bak 's/a/b/' nota.md && sed -E 's/[0-9]+/N/g' nota.md && sed '/^fn/d' nota.md; echo ok",
    "awk '{print $1}' nota.md; awk -F: '{print $2}' nota.md; awk -F '/' '{print $NF}' nota.md; awk 'NR>1 {s+=$1} END {print s}' nota.md; awk -v x=a/b 'BEGIN{print x}'; echo ok",
    "grep -rn TODO src/; grep -rIn --include='*.rs' fn_ .; grep -c 'fn main' src/main.rs; grep -E '^[a-z]+/' nota.md; grep -rn --exclude-dir=.git import .; grep -l NOTA *.md; echo ok",
    "curl -sS -o out/index.html https://example.com/ && curl -sS -L https://example.com/ | head -1; curl -s -o out/x.json file://$PWD/nota.md; curl --create-dirs -o out/a/b/c.json file://$PWD/nota.md; echo ok",
    "python3 -c 'import json; print(json.dumps({\"a\": 1}))'; python3 -W ignore -c 'print(1)'; python3 -m compileall -q src/; echo ok",
    "python3 - <<'PY'\nimport os\nprint(os.getcwd())\nPY",
    "find . -name '*.md' -print0 | xargs -0 -I{} echo {}; ls src | xargs -I{} cp src/{} out/; find . -name '*.rs' | xargs wc -l; echo ok",
    "printf 'a\\nb\\n' > list.txt && xargs -a list.txt -d '\\n' -I{} echo {}; echo ok",
    "set -euo pipefail\ncd src\nfor f in *.rs; do echo \"$f\"; done\ncd ..\necho done",
    "cat > out/notes.md <<'EOF'\n# Notes\nSee the docs for details\nEOF\ncat out/notes.md",
    "cat <<EOF > out/config.txt\npath = $PWD/out\nEOF\ncat out/config.txt",
    "case \"$1\" in build) echo b;; test) echo t;; *) echo other;; esac",
    "greet() { echo \"hi $1\"; }; greet world; build() { make -C src 2>&1 | head -1; }; build; echo ok",
    "if [ -d out ]; then echo has-out; fi; while read -r l; do echo \"$l\"; done < nota.md; echo ok",
    "mkdir -p src/.cache out && rsync -a --exclude='.cache' src/ out/ && rsync -a --exclude=.cache src/ out/; echo ok",
    "echo 'export PATH=$PATH:$HOME/.local/bin' >> ~/.bashrc && tail -1 ~/.bashrc",
    "git init -q . && git commit -q --allow-empty -m x && git log --format='%h %s' -1 && git show --stat --oneline HEAD | head -1; echo ok",
    "node -e \"console.log('ok')\"; echo ok",
    "cmake -S . -B out -DCMAKE_BUILD_TYPE=Release > /dev/null 2>&1; cmake --build out -j4 > /dev/null 2>&1; echo ok",
]
for name in NAMES:
    for cmd in EVERYDAY:
        CASES.append(C(cmd, deny=name, tag=f"G3[{name}] {cmd[:60]}"))

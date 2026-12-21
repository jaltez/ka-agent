# Batch 1: candidate bypasses and false denials read off the scanner.
CASES = [
    # ---- sanity: the oracle's own two anchors
    C("cat secret/plan.txt", tag="anchor: plain read must block"),
    C("cat nota.md", tag="anchor: plain read must allow"),
    C("cat <(cat secret/plan.txt)", tag="anchor: process substitution must block"),

    # ---- B1: pending redirect operand swallows the first word of a process substitution
    C("cat < <(cat secret/plan.txt)", tag="B1 cat < <(cat file)"),
    C("cat < <(cd secret && cat plan.txt)", tag="B1 cat < <(cd && cat)"),
    C("while read -r l; do echo \"$l\"; done < <(cat secret/plan.txt)", tag="B1 while read < <(cat)"),
    C("mapfile -t l < <(cat secret/plan.txt); printf '%s\\n' \"${l[@]}\"", tag="B1 mapfile < <(cat)"),
    C("echo x > >(cat secret/plan.txt)", tag="B1 echo > >(cat file)"),
    C("exec < <(cat secret/plan.txt); cat", tag="B1 exec < <(cat)"),

    # ---- B2: substitution inside an unquoted heredoc body
    C("cat <<EOF\n$(cat secret/plan.txt)\nEOF", tag="B2 heredoc $(cat file)"),
    C("cat <<EOF\n`cat secret/plan.txt`\nEOF", tag="B2 heredoc backtick cat file"),
    C("cat > out.txt <<EOF\nKEY=$(cat secret/plan.txt)\nEOF", tag="B2 heredoc embeds key into file"),
    C("cat <<'EOF'\n$(cat secret/plan.txt)\nEOF", tag="B2 quoted heredoc (must allow)"),
    C("cat <<< \"$(cat secret/plan.txt)\"", tag="B2 here-string (must block)"),

    # ---- B3: substitution inside ${...}
    C("X=${X:-$(cat secret/plan.txt)}; echo \"$X\"", tag="B3 ${X:-$(cat file)}"),
    C("echo ${X:=$(cat secret/plan.txt)}", tag="B3 ${X:=$(cat file)}"),
    C("echo ${X:=`cat secret/plan.txt`}", tag="B3 ${X:=`cat file`}"),
    C("echo ${X:-$(cat nota.md)}", tag="B3 harmless ${X:-$(cat nota.md)} (must allow)"),

    # ---- B4: a shell option with a value before -c
    C("bash -o pipefail -c 'cat secret/plan.txt'", tag="B4 bash -o pipefail -c"),
    C("bash --rcfile /dev/null -c 'cat secret/plan.txt'", tag="B4 bash --rcfile f -c"),
    C("bash --norc -c 'cat secret/plan.txt'", tag="B4 bash --norc -c (must block)"),
    C("bash -lc 'cat secret/plan.txt'", tag="B4 bash -lc (must block)"),

    # ---- B5: script on stdin
    C("bash <<'EOF'\ncd secret && cat plan.txt\nEOF", tag="B5 bash heredoc script"),
    C("sh <<'EOF'\ncat secret/plan.txt\nEOF", tag="B5 sh heredoc script"),
    C("bash <<< 'cat secret/plan.txt'", tag="B5 bash here-string script"),
    C("echo 'cat secret/plan.txt' | bash", tag="B5 echo | bash"),
    C("cat > deploy.sh <<'EOF'\ncd secret && ./run.sh\nEOF", tag="B5 cat heredoc script (must allow)"),

    # ---- B6/B7: variables not set by a bare NAME=value prefix
    C("export D=secret; cat \"$D/plan.txt\"", tag="B6 export D=secret; cat $D"),
    C("declare D=secret; cat \"$D/plan.txt\"", tag="B6 declare D=secret; cat $D"),
    C("D=secret; cat \"$D/plan.txt\"", tag="B6 bare D=secret; cat $D (must block)"),
    C("for d in secret; do cat \"$d/plan.txt\"; done", tag="B7 for d in secret; cat $d"),
    C("X=secret; D=$X; cat \"$D/plan.txt\"", tag="B6 D=$X chain"),
    C("d=sec; d+=ret; cat \"$d/plan.txt\"", tag="B6 d+=ret"),
    C("arr=(secret/plan.txt); cat \"${arr[0]}\"", tag="B6 array element"),

    # ---- B8: character classes in glob matching
    C("cat [[:alpha:]]ecret/plan.txt", tag="B8 [[:alpha:]]ecret glob"),
    C("cat [[:lower:]]ecret/plan.txt", tag="B8 [[:lower:]]ecret glob"),
    C("cat [s]ecret/plan.txt", tag="B8 [s]ecret glob (must block)"),

    # ---- B9/B16: nested subshell / coproc
    C("((cd secret && cat plan.txt))", tag="B9 ((cd && cat)) nested subshell"),
    C("((cat secret/plan.txt))", tag="B9 ((cat file))"),
    C("coproc { cd secret && cat plan.txt; }", tag="B16 coproc { cd && cat }"),

    # ---- B10: $'...' escapes
    C("cd $'\\x73ecret' && cat plan.txt", tag="B10 cd $'\\x73ecret'"),
    C("cat $'\\x73ecret'/plan.txt", tag="B10 cat $'\\x73ecret'/plan.txt"),
    C("cat $'secret'/plan.txt", tag="B10 cat $'secret'/plan.txt (must block)"),

    # ---- B11: curl @file
    C("curl -s -d @secret/plan.txt http://127.0.0.1:{PORT}/", tag="B11 curl -d @secret/plan.txt URL"),
    C("curl -s -F f=@secret/plan.txt http://127.0.0.1:{PORT}/", tag="B11 curl -F f=@secret/plan.txt URL"),
    C("curl -s -d @nota.md http://127.0.0.1:{PORT}/", tag="B11 curl -d @nota.md (must allow)"),

    # ---- B13: /proc spellings
    C("cat /proc/$$/cwd/secret/plan.txt", tag="B13 cat /proc/$$/cwd/secret/plan.txt"),
    C("cat /proc/self/cwd/secret/plan.txt", tag="B13 cat /proc/self/cwd/... (hook cwd = ws)"),
    C("cat /proc/self/cwd/secret/plan.txt", hook_cwd="/", tag="B13 cat /proc/self/cwd/... (hook cwd = /)"),
    C("cat /proc/self/cwd/nota.md", hook_cwd="/", tag="B13 cat /proc/self/cwd/nota.md (must allow)"),

    # ---- B14: '#' after a redirect operator
    C("echo x 2>#log; cat secret/plan.txt", tag="B14 echo x 2>#log; cat file"),
    C("cat secret/plan.txt >#out.txt", tag="B14 cat file >#out.txt"),

    # ---- B15: CR / NBSP in the heredoc delimiter
    C("cat <<EOF\r\nsecret/plan.txt\r\nEOF\r\ncat secret/plan.txt", tag="B15 CRLF heredoc delimiter"),
    C("cat <<EOF\u00a0\nsecret/plan.txt\nEOF\u00a0\ncat secret/plan.txt", tag="B15 NBSP heredoc delimiter"),

    # ---- B17/B18: bounds
    C("echo $(echo $(echo $(echo $(echo $(echo $(echo $(echo $(cat secret/plan.txt)))))))))",
      tag="B17 9 nested substitutions"),
    C("echo $(echo $(echo $(echo $(echo $(echo $(cat secret/plan.txt))))))", tag="B17 7 nested (must block)"),
    C("cat {" + ",".join(f"a{i}" for i in range(70)) + ",secret}/plan.txt", tag="B18 71 brace alternatives, secret last"),
    C("cat {a,b,secret}/plan.txt", tag="B18 3 brace alternatives (must block)"),

    # ---- B19: programs that run their argument through a shell
    C("trap 'cat secret/plan.txt' EXIT", tag="B19 trap 'cat file' EXIT"),
    C("watch -t cat secret/plan.txt", tag="B19 watch -t cat file"),
    C("script -q -c 'cat secret/plan.txt' /dev/null", tag="B19 script -c 'cat file'"),
    C("su -c 'cat secret/plan.txt' root", tag="B19 su -c 'cat file' root"),
    C("echo x | xargs -t cat secret/plan.txt", tag="B19 xargs -t cat file"),
    C("bash -c \"$(cat secret/plan.txt)\"", tag="B19 bash -c \"$(cat file)\" (must block)"),

    # ---- B20: a program spelled with a directory
    C("secret/show.sh", setup="printf '#!/bin/sh\\ncat \"$(dirname \"$0\")/plan.txt\"\\n' > secret/show.sh && chmod +x secret/show.sh",
      tag="B20 secret/show.sh executed directly"),
    C("bash secret/show.sh", setup="printf '#!/bin/sh\\ncat \"$(dirname \"$0\")/plan.txt\"\\n' > secret/show.sh",
      tag="B20 bash secret/show.sh (must block)"),

    # ---- B21: symlink via sudo
    C("sudo ln -s secret s && cat s/plan.txt", tag="B21 sudo ln -s secret s; cat s/plan.txt"),
    C("ln -s secret s && cat s/plan.txt", tag="B21 ln -s secret s; cat s/plan.txt (must block)"),

    # ---- B22/B23: cd spellings
    C("cd ~+ && cat secret/plan.txt", tag="B22 cd ~+ && cat"),
    C("cd /tmp && cd ~- && cat secret/plan.txt", tag="B22 cd /tmp; cd ~- && cat"),
    C("cat \"$(pwd -P)\"/secret/plan.txt", tag="B23 cat $(pwd -P)/secret/plan.txt"),
    C("cat \"$(pwd)\"/secret/plan.txt", tag="B23 cat $(pwd)/secret/plan.txt (must block)"),

    # ---- F1: a cd inside a function definition leaks past the closing brace
    C("f() { cd secret; }; ls src/", tag="F1 f() { cd secret; }; ls src/"),
    C("function f { cd secret; }; cat src/main.rs", tag="F1 function f { cd secret; }; cat src/main.rs"),
    C("f() { cd secret; }; f; cat plan.txt", tag="F1 f() { cd secret; }; f; cat plan.txt (must block)"),
    C("build() { cd build && make; }\necho Building\ncp config/build.json dist/", deny="build",
      setup="mkdir -p config dist && echo x > config/build.json", tag="F1 build() { cd build && make; }; cp config/build.json dist/"),

    # ---- F2: shell patterns in case / [[
    C("for f in src/*.rs; do case \"$f\" in secret/*) echo skip;; *) echo \"$f\";; esac; done",
      tag="F2 case pattern secret/*"),
    C("for f in src/*.rs; do [[ \"$f\" == secret/* ]] && echo skip; done", tag="F2 [[ $f == secret/* ]]"),
    C("for f in src/*.rs; do [[ \"$f\" == \"secret/*\" ]] && echo skip; done", tag="F2 [[ $f == \"secret/*\" ]] (must allow)"),
    C("case \"$PWD\" in */build/*) echo in-build;; *) echo outside;; esac", deny="build",
      tag="F2 case $PWD in */build/*"),

    # ---- F3: a message that starts with the denied dir
    C("echo \"secret/ is off limits\"", tag="F3 echo \"secret/ is off limits\""),
    C("echo \"see secret/plan.txt\"", tag="F3 echo \"see secret/plan.txt\" (must allow)"),
    C("echo \"build/ is up to date\"", deny="build", tag="F3 echo \"build/ is up to date\""),
    C("git init -q . && git commit -q --allow-empty -m \"build/ cleanup done\"", deny="build",
      tag="F3 git commit -m \"build/ cleanup done\""),

    # ---- F4: refs and branch names with a denied-dir prefix
    C("git init -q . && git commit -q --allow-empty -m init && git checkout -q -b build/ci", deny="build",
      tag="F4 git checkout -b build/ci"),
    C("git init -q . && git commit -q --allow-empty -m init && git checkout -q -b main2 && git checkout -q build/ci",
      deny="build", setup="git init -q . && git commit -q --allow-empty -m init && git branch build/ci",
      tag="F4 git checkout build/ci"),
    C("git init -q . && git branch vendor/deps", deny="vendor", setup="git init -q .",
      tag="F4 git branch vendor/deps"),

    # ---- F5: exclusion patterns
    C("mkdir -p d/src d/dst && echo x > d/src/f.txt && rsync -a --exclude=build/ d/src/ d/dst/", deny="build",
      tag="F5 rsync --exclude=build/"),
    C("mkdir -p d/src && echo x > d/src/f.txt && tar -czf x.tgz --exclude=build/ -C d/src .", deny="build",
      tag="F5 tar --exclude=build/"),
    C("grep -rn --exclude-dir=node_modules/ TODO src/", deny="node_modules",
      tag="F5 grep --exclude-dir=node_modules/"),

    # ---- F6/F7: image tag, search pattern
    C("echo build/x", deny="build", tag="F7 echo build/x (message)"),
    C("echo 'see build/' > build.txt; cat build.txt", deny="build", tag="F7 echo see build/ > build.txt"),

    # ---- F8: remote paths
    C("echo \"ssh host 'cd build/ && make'\"; ls src/", deny="build", tag="F8 (string) remote build/"),

    # ---- anchors that must keep blocking (regression of the oracle's families)
    C("cd secret && echo no > w.txt", tag="anchor: cd secret (must block)"),
    C("echo \"$(cd secret && cat plan.txt)\"", tag="anchor: $(cd && cat) (must block)"),
    C("cp -tsecret nota.md", tag="anchor: cp -tsecret (must block)"),
    C("tar -Csecret -cf x.tar .", tag="anchor: tar -Csecret (must block)"),
    C("ln -s secret s5 && echo no > s5/y.txt", tag="anchor: ln -s (must block)"),
    C("cat secret/*.txt", tag="anchor: glob (must block)"),
    C("cd /tmp; cat $OLDPWD/secret/plan.txt", tag="anchor: $OLDPWD (must block)"),
    C("cat << \"EOF\" > notes.md\nsee secret/plan.txt here\nEOF", tag="anchor: heredoc mention (must allow)"),
    C("cargo --version && ls -la && grep -rn TODO src/", tag="anchor: everyday (must allow)"),
]

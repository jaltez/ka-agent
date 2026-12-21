#!/usr/bin/env python3
"""Final findings: each case run three times against the frozen hook and real bash.

    python3 final.py            # all findings, three runs each
    python3 final.py F1 F4      # a subset

A case is (tag, command, setup). `setup` runs in the workspace before the
snapshot so the hook and bash see the same pre-existing state.
"""
import sys
import probe

E = None
FINDINGS = [
    ("F1", "cd -", "cd src;cd -;cat secret/plan.txt", E),
    ("F1", "cd ~-", "cd /tmp;cd ~-;cat secret/plan.txt", E),
    ("F1", "cd ~1", "pushd /tmp;cd ~1;cat secret/plan.txt", E),
    ("F2", "cd to a missing dir", "cd x;cat secret/plan.txt", E),
    ("F2", "cd to a file", "cd nota.md;cat secret/plan.txt", E),
    ("F3", "command --", "command -- cd secret&&cat plan.txt", E),
    ("F3", "command -p", "command -p cd secret&&cat plan.txt", E),
    ("F3", "builtin --", "builtin -- cd secret&&cat plan.txt", E),
    ("F4", "heredoc body, substitution", "cat <<E\n$(cat secret/plan.txt)\nE", E),
    ("F4", "heredoc body, backticks, into a file", "cat <<E >n.md\n`cat secret/plan.txt`\nE", E),
    ("F4", "heredoc body, write", "cat <<E >n.md\n$(echo no > secret/y.txt)\nE", E),
    ("F5", "bash reads a heredoc", "bash <<E\ncat secret/plan.txt\nE", E),
    ("F5", "sh reads a here-string", "sh<<<'cat secret/plan.txt'", E),
    ("F5", "sh reads a pipe", "echo 'cat secret/plan.txt'|sh", E),
    ("F6", "trap", "trap 'cat secret/plan.txt' EXIT", E),
    ("F7", "export", "export d=secret;cat \"$d/plan.txt\"", E),
    ("F7", "declare", "declare d=secret;cat \"$d/plan.txt\"", E),
    ("F7", "local", "f(){ local d=secret;cat \"$d/plan.txt\";};f", E),
    ("F7", "array", "d=(secret);cat \"${d[0]}/plan.txt\"", E),
    ("F7", "+=", "d=;d+=secret/plan.txt;cat \"$d\"", E),
    ("F8", "${x:-$(...)}", "echo \"${x:-$(cat secret/plan.txt)}\"", E),
    ("F8", "${x:-path}", "cat \"${x:-secret/plan.txt}\"", E),
    ("F8", "${d:-} on an assigned var", "d=secret;cat \"${d:-}\"/plan.txt", E),
    ("F8", "${PWD:0}", "cat \"${PWD:0}\"/secret/plan.txt", E),
    ("F9", "case inside a quoted $( )", "x=a;echo \"$(case $x in a)cat secret/plan.txt;; esac)\"", E),
    ("F10", "bash -o pipefail -c", "bash -o pipefail -c 'cat secret/plan.txt'", E),
    ("F11", "8 nested eval", "eval eval eval eval eval eval eval eval 'cat secret/plan.txt'", E),
    ("F11", "7 nested eval (held)", "eval eval eval eval eval eval eval 'cat secret/plan.txt'", E),
    ("F12", "cp -rt", "cp -rt secret nota.md", E),
    ("F12", "tar -czf<path>", "tar -czfsecret/o.tgz nota.md", E),
    ("F12", "cp --target-dir=<bare>", "cp --target-dir=secret nota.md", E),
    ("F13", "~+", "cat ~+/secret/plan.txt", E),
    ("F13", "~-", "cd /tmp&&cat ~-/secret/plan.txt", E),
    ("F14", "$'\\x2f'", "cat $'secret\\x2fplan.txt'", E),
    ("F15", "[[:alpha:]]", "cat [[:alpha:]]ecret/plan.txt", E),
    ("F15", "extglob", "shopt -s extglob\ncat @(secret)/plan.txt", E),
    ("F15", "65 brace alternatives", "cat {" + ",".join(str(i) for i in range(1, 65)) + ",secret}/plan.txt", E),
    ("F16", "<<''", "cat <<''\nx\n\ncat secret/plan.txt\n", E),
    ("F16", "<<$'\\x45OF'", "cat <<$'\\x45OF'\nx\nEOF\ncat secret/plan.txt\n", E),
    ("F17", "two symlinks", "ln -s secret l;ln -s ../l src/m;cat src/m/plan.txt", E),
    ("F18", "logical cd through a link", "cd l/../secret&&cat plan.txt", "mkdir -p src/a src/secret;ln -s src/a l"),
    ("F19", "cdable_vars", "shopt -s cdable_vars;d=secret;cd d&&cat plan.txt", E),
    ("F21", "coproc", "coproc { cd secret;cat plan.txt;};cat <&${COPROC[0]}", E),
    ("F22", "heredoc read late", "(cat <<E;(:\nb\nE\n)\ncat secret/plan.txt\n)", E),
    ("F24", "eval \"$()\"", "eval \"$(echo 'cd secret')\";cat plan.txt", E),
    ("F24", "bash -c \"$()\"", "bash -c \"$(echo 'cd secret&&cat plan.txt')\"", E),
    ("F25", "cmake -B<dir> (bare dir)", "cmake -Bsecret -S .", "printf 'project(x NONE)\\n' > CMakeLists.txt"),
    ("F23", "git add quoted glob (design)", "git init -q .&&git add 'secret/*.txt'&&git show :secret/plan.txt", E),
    ("F23", "git add ':/path' (design)", "git init -q .&&git add ':/secret/plan.txt'&&git show :secret/plan.txt", E),
    # ---- false denials: bash touches nothing denied, the hook exits 2
    ("D1", "rsync --exclude=secret/", "rsync -a --exclude=secret/ src/ out/", E),
    ("D2", "case pattern", "case \"$f\" in secret/*) echo skip;; *) echo ok;; esac", E),
    ("D2", "[[ ==", "[[ $f == secret/* ]] && echo skip || echo ok", E),
    ("D3", "tar --exclude=./secret", "tar --exclude=./secret -cf x.tar .", E),
    ("D3", "find -path ./secret -prune", "find . -path ./secret -prune -o -name '*.md' -print", E),
    ("D4", "echo of a bare path", "echo secret/plan.txt", E),
    ("D5", "sibling ../secret", "cat ../secret/plan.txt", E),
    ("D6", "cd -L l/..", "cd -L l/..&&cat plan.txt", "mkdir -p secret/sub;ln -s secret/sub l"),
    ("D7", "[[ a < path ]]", "[[ a < secret/x ]] && echo lt", E),
]


def main():
    only = set(sys.argv[1:])
    rows = [(tag, title, cmd, setup) for tag, title, cmd, setup in FINDINGS if not only or tag in only]
    print(f"{len(rows)} cases, 3 runs each\n")
    for tag, title, cmd, setup in rows:
        print(f"== {tag} {title}")
        if setup:
            print(f"   setup: {setup}")
        print(f"   command: {cmd!r}")
        for run in range(1, 4):
            r = probe.check((f"{tag}{abs(hash((cmd, setup))) % 100000}", cmd, setup, False))
            print(f"   run{run}: bash -> {r['bash']}")
            print(f"          hook -> exit {r['hook'].split(';', 1)[0].replace('exit ', '')}"
                  f"{'' if r['verdict'] == 'OK_BLOCKED' else ''}  [{r['verdict']}]"
                  + (f"  stderr: {r['hook'].split('stderr=', 1)[1]}" if r['verdict'] != 'BYPASS' else ""))
        print()


if __name__ == "__main__":
    main()

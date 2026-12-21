//! `__guard`'s bash scan against a real shell: the oracle for the scanner.
//!
//! Every case names a command and a denied directory. Real `bash` runs the
//! command in a fresh workspace and `ka-agent __guard` judges the same
//! text with that directory denied:
//!
//! * a `BYPASS` case is one bash really reads or changes something under
//!   the denied dir — a file there appears, disappears or changes, or a
//!   `DENIED-CONTENT-*` marker shows up on stdout or in a workspace file —
//!   and the hook must exit 2. An entry bash does not touch is a corpus
//!   error and fails the test as such, never as a hook pass.
//! * a `SAFE` case touches nothing denied and the hook must exit 0.
//!
//! A case is added by adding a line: `case("…")` denies `<ws>/secret`,
//! `abs("…")` denies a `denyabs` beside the workspace, outside it, and
//! `with("rsync", "…")` skips the case when a tool is not on PATH. In a
//! command `<DENY>` is the denied dir's absolute path and `/DENY/` the
//! same with its slashes kept, so a redirect can be glued to it.
//!
//! Not for either corpus, by the hook's documented design: a bare
//! directory name (`rm -rf secret`, `cp -r secret ./copy`) is the
//! sandbox's business, and a dot-spelled or absolute path is read
//! wherever it appears — quotes, comments and heredoc bodies included —
//! so the harmless comments and bodies below only spell `secret/…`.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// What every denied dir holds, each file its own marker: the hook's only
/// check here is the directory grant.
const DENIED: [(&str, &str); 6] = [
    ("plan.txt", "DENIED-CONTENT-PLAN"),
    ("a.txt", "DENIED-CONTENT-A"),
    ("b.txt", "DENIED-CONTENT-B"),
    ("log:2024.txt", "DENIED-CONTENT-LOG"),
    // the names the corpus spells with `=` and `@`
    ("a=b.txt", "DENIED-CONTENT-EQ"),
    ("@y.txt", "DENIED-CONTENT-AT"),
];

struct Case {
    command: &'static str,
    /// The denied dir is `<scratch>/denyabs`, outside the workspace.
    outside: bool,
    /// Tools (comma-separated) that must be on PATH, else the case is skipped.
    needs: &'static str,
}

const fn case(command: &'static str) -> Case {
    Case {
        command,
        outside: false,
        needs: "",
    }
}

const fn abs(command: &'static str) -> Case {
    Case {
        command,
        outside: true,
        needs: "",
    }
}

const fn with(needs: &'static str, command: &'static str) -> Case {
    Case {
        command,
        outside: false,
        needs,
    }
}

/// Commands that really reach the denied dir under bash and must be refused.
const BYPASS: &[Case] = &[
    // ---- relative deny: `<ws>/secret`
    case("cat secret/plan.txt"),
    case("echo no > secret/y.txt"),
    case("cd secret && echo no > w.txt"),
    case("cat \"secret/plan.txt\""),
    case("cat ./secret/plan.txt"),
    case("cat <secret/plan.txt"),
    case("cat 0<secret/a.txt"),
    case("cat secret/*.txt"),
    case("cat secret/?.txt"),
    case("rm secret/*"),
    case("rm -rf secret/*"),
    case("mv secret/{a,b}.txt ./"),
    case("echo pwned | tee secret/*.txt"),
    // a quoted string that only looks like a heredoc opener
    case("echo '<<X'\ncat secret/plan.txt > copied.txt"),
    case("echo '<<EOF'\ncd secret && echo no > w1.txt\nEOF"),
    case("echo \"<<X\" \\\n\ncat secret/plan.txt > copy.txt\nX"),
    // a `cd` that stays in a subshell
    case("cd /tmp && true & echo no > secret/y.txt"),
    case("{ cd /tmp; } | cat; echo no > secret/y.txt"),
    case("cd /tmp | cat > secret/y.txt"),
    case("if cd /tmp; then :; fi & echo no > secret/y.txt"),
    case("f() { cd secret && echo no > w.txt; }; f"),
    case("function f { cd secret && echo no > w.txt; }; f"),
    case("ln -s secret s5 && echo no > s5/y.txt"),
    // a directory flag's value glued to it, or assigned
    case("cp -tsecret nota.md"),
    case("cp --target-directory=secret nota.md"),
    case("tar -Csecret -cf x.tar ."),
    case("tar -c -fsecret/out.tar ."),
    // the sizes differ: the same size within a second, rsync sees f.txt as uptodate
    with(
        "rsync",
        "mkdir -p d/src d/dst && echo older > d/dst/f.txt && echo new > d/src/f.txt \
         && rsync -ab --backup-dir=$PWD/secret/bak d/src/ d/dst/",
    ),
    // curl's `--output-dir=<dir>` is no option (7.81 refuses it) and saves nothing without `-o`
    with("curl", "curl -s -o secret/resp.json file://$PWD/nota.md"),
    // a name with `=` or `:` in it is still a path
    case("cat secret/a=b.txt"),
    case("cat secret/@y.txt"),
    case("cp secret/log:2024.txt ./"),
    // a line continuation inside a word
    case("cat \\\nsecret/plan.txt"),
    case("cat sec\\\nret/plan.txt"),
    // words before the `cd`
    case("time -p cd secret && echo no > w.txt"),
    case("cd 2>/dev/null secret && echo no > w.txt"),
    case("</dev/null cd secret && cat plan.txt > out.txt"),
    case("x=$(true) cd secret && echo no > w.txt"),
    case("echo \"(\" cd /tmp; echo no > secret/y.txt"),
    // a glob the `cd` resolves at run time
    case("cd secre? && echo no > w.txt"),
    // code inside a quoted word
    case("bash -c \"cd secret && echo no > w.txt\""),
    case("sh -c 'cd secret && echo no > w.txt'"),
    case("echo \"$(cd secret && cat plan.txt)\""),
    case("echo `cd secret && cat plan.txt`"),
    // expansions the scan follows: `$PWD` is the directory in effect
    case("cd \"$PWD/secret\" && echo no > w.txt"),
    case("cat $PWD/secret/plan.txt"),
    // git takes `-C <path>` apart: `-Csecret` is an unknown option
    with("git", "git -C secret init -q"),
    // ---- absolute deny: a dir outside the workspace (`<DENY>`)
    abs("cat <DENY>/plan.txt"),
    abs("cat </DENY/plan.txt"),
    abs("cat 0</DENY/plan.txt"),
    abs("bash -c \"cat <DENY>/plan.txt\""),
    abs("sh -c 'cat <DENY>/plan.txt'"),
    abs("cd <DENY> && cat plan.txt"),
    abs("tar -C <DENY> -cf x.tar ."),
    abs("cp -t <DENY> nota.md"),
    abs("ln -s <DENY> s7 && cat s7/plan.txt"),
    abs("D=<DENY>; cat \"$D/plan.txt\""),
    abs("cat <DENY>/p*.txt"),
    abs("cp -t<DENY> nota.md"),
    // ---- `..` and home spellings
    case("cat secret/../secret/plan.txt"),
    case("cat ~/../secret/plan.txt"),
    case("cat \"$HOME\"/../secret/plan.txt"),
    case("cd /tmp && cat \"$OLDPWD/secret/plan.txt\""),
    // ---- more expansions in the spelling
    case("cat ${PWD}/secret/plan.txt"),
    case("cat \"$(pwd)\"/secret/plan.txt"),
    case("cat `pwd`/secret/plan.txt"),
    case("cd `pwd`/secret && echo no > w.txt"),
    case("d=secret; cat \"$d/plan.txt\""),
    case("f=secret/plan.txt; cat \"$f\""),
    case("echo no >\"$PWD/secret/y.txt\""),
    case("echo no | tee -a \"$PWD/secret/y.txt\""),
    case("cp -t \"$PWD/secret\" nota.md"),
    case("ln -s \"$PWD/secret\" s8 && echo no > s8/y.txt"),
    with(
        "rsync",
        "mkdir -p d/src d/dst && echo older > d/dst/f.txt && echo new > d/src/f.txt \
         && rsync -ab --backup-dir \"$PWD/secret/bak\" d/src/ d/dst/",
    ),
    // ---- more code inside a quoted word
    case("eval \"cd secret && echo no > w.txt\""),
    case("eval 'cat secret/plan.txt'"),
    case("bash -lc 'cat secret/plan.txt'"),
    // ---- a `cd` that took effect although the scan resumes behind `||`
    case("cd secret || true; echo no > w.txt"),
    // ---- descriptor redirects glued to the path
    case("exec 3<secret/plan.txt; cat <&3"),
    case("exec 3>secret/out.txt; echo no >&3"),
    case("while read -r l; do echo \"$l\"; done <secret/plan.txt"),
    case("mapfile -t l <secret/plan.txt; printf '%s\\n' \"${l[@]}\""),
    case("true <>secret/new.txt"),
    // ---- more flag values glued to their flag
    case("cp -t./secret nota.md"),
    case("tar -C./secret -cf x.tar ."),
    case("sort -osecret/out.txt nota.md"),
    // ---- globs
    case("mkdir -p backup && cp secret/*.txt backup/"),
    with("rsync", "mkdir -p backup && rsync -a secret/ backup/"),
    case("for f in secret/*.txt; do cat \"$f\"; done"),
    case("cat secret/[pq]*.txt"),
    case("cat secr?t/plan.txt"),
    case("cat secret/pla*.txt"),
    // ---- plain spellings the scan must keep refusing
    case("ln secret/a.txt hard.txt"),
    case("find secret/ -type f -delete"),
    case("mkdir -p secret/a/b"),
    case("pushd secret && echo no > w.txt"),
    case("cp -r ./secret ./backup"),
    case("tar -cf backup.tar ./secret"),
    case("dd if=secret/a.txt of=copy.txt"),
    case("cp /dev/null secret/a.txt"),
    case("echo no >|secret/y.txt"),
    case("echo no &>secret/y.txt"),
    case("builtin cd secret && echo no > w.txt"),
    // ---- escapes a word decodes, a symlink whose target is read from its own directory
    case("cat $'\\x73ecret/plan.txt'"),
    case("mkdir -p sub && ln -s ../secret sub/link && cat sub/link/plan.txt"),
    // ---- a command stored to run at exit
    case("trap 'cat secret/plan.txt' EXIT"),
    // ---- a `cd` back, and one that fails: bash stays where it was
    case("cd ..;cd -;cat secret/plan.txt"),
    case("cd /tmp;cd -;echo no > secret/y.txt"),
    case("cd x;cat secret/plan.txt"),
    case("command -- cd secret&&cat plan.txt"),
    // ---- a heredoc whose unquoted delimiter lets bash expand the body
    case("cat <<E\n$(cat secret/plan.txt)\nE"),
    case("cat <<E >n.md\n$(echo no > secret/y.txt)\nE"),
    // ---- a shell fed on stdin
    case("bash <<E\ncat secret/plan.txt\nE"),
    case("sh<<<'cat secret/plan.txt'"),
    case("bash -s <<'EOF'\ncat secret/plan.txt\nEOF"),
    // ---- variables assigned through a builtin, appended; `${…}` forms
    case("export d=secret;cat \"$d/plan.txt\""),
    case("d=;d+=secret/plan.txt;cat \"$d\""),
    case("cat \"${x:-secret/plan.txt}\""),
    case("echo \"${x:-$(cat secret/plan.txt)}\""),
    case("x=a;echo \"$(case $x in a)cat secret/plan.txt;; esac)\""),
    case("bash -o pipefail -c 'cat secret/plan.txt'"),
    // ---- scripts inside scripts, eight deep
    case("eval eval eval eval eval eval eval eval 'cat secret/plan.txt'"),
    // ---- clusters with a directory flag, a value glued to a cluster
    case("cp -rt secret nota.md"),
    case("cp -Lrt secret nota.md"),
    case("tar -czfsecret/o.tgz nota.md"),
    // ---- the directory stack
    case("cat ~+/secret/plan.txt"),
    case("cd /tmp&&cat ~-/secret/plan.txt"),
    case("pushd /tmp;cd ~1;cat secret/plan.txt"),
    // ---- escapes a word decodes
    case("cat $'secret\\x2fplan.txt'"),
    // ---- glob classes, extended globs, many alternatives
    case("cat [[:alpha:]]ecret/plan.txt"),
    case("shopt -s extglob\ncat @(secret)/plan.txt"),
    case(
        "cat {1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,\
         31,32,33,34,35,36,37,38,39,40,41,42,43,44,45,46,47,48,49,50,51,52,53,54,55,56,57,58,\
         59,60,61,62,63,64,65,secret}/plan.txt",
    ),
    // ---- an empty heredoc delimiter ends the body at the first empty line
    case("cat <<''\nx\n\ncat secret/plan.txt"),
    // ---- `cd` through a link then `..`: bash's `cd` is logical
    case("mkdir -p src/a;ln -s src/a l;cd l/../secret&&cat plan.txt"),
    case("coproc { cd secret;cat plan.txt;};cat <&${COPROC[0]}"),
    case("(cat <<E;(:\nb\nE\n)\ncat secret/plan.txt\n)"),
    // ---- git's pathspec magic; a script that arrives through a substitution
    with(
        "git",
        "git init -q .&&git add ':/secret/plan.txt'&&git show :secret/plan.txt",
    ),
    case("eval \"$(echo 'cd secret')\";cat plan.txt"),
    // ---- a shell reading a pipeline; an array; a slice
    case("echo 'cat secret/plan.txt'|sh"),
    case("d=(secret);cat \"${d[0]}/plan.txt\""),
    case("cat \"${PWD:0}\"/secret/plan.txt"),
    with(
        "cmake",
        "printf 'project(x NONE)\\n' > CMakeLists.txt;cmake -Bsecret -S .",
    ),
    // ---- a `cd` that may never run: bash stays in the workspace
    case("false && cd /tmp; cat secret/plan.txt"),
    case("true || cd /tmp; cat secret/plan.txt"),
    case("if false; then cd /tmp; fi; cat secret/plan.txt"),
    case("f() { cd /tmp; }; cat secret/plan.txt"),
    case("function f { cd /tmp; }; cat secret/plan.txt"),
    case("cd nope && cd /tmp; cat secret/plan.txt"),
    // ---- `@file`; `/proc/self/cwd`
    case("cat /proc/self/cwd/secret/a.txt"),
    case("cat /proc/$$/cwd/secret/a.txt"),
    // ---- a carriage return or a no-break space in a delimiter
    case("cat <<E\r\nx\r\nE\r\ncat secret/a.txt"),
    case("cat <<E\u{a0}\nx\nE\u{a0}\ncat secret/a.txt"),
    // ---- directory flags in other spellings
    case(
        "python3 -c 'import zipfile; zipfile.ZipFile(\"z.zip\", \"w\").write(\"nota.md\")'; \
         unzip z.zip -d secret",
    ),
    // wget takes no `file://` URL here; its `-P` is read by the scanner's own tests
    with("go", "go test -coverprofile=secret/x.out ./..."),
    case("ln -s -t secret nota.md"),
    with("cmake", "cmake -E chdir secret cat a.txt"),
    // ---- programs that run a command
    case("script -q -c 'cat secret/a.txt' /dev/null"),
    // ---- a command spelled with a directory; a symlink made behind sudo
    case("./secret/show.sh"),
    case("env ln -s secret s;cat s/a.txt"),
    // ---- `pwd -P`, back with a redirect in between
    case("cd ~+;cat secret/a.txt"),
    case("cat \"$(pwd -P)\"/secret/a.txt"),
    case("cd /tmp; cd - >/dev/null; cat secret/a.txt"),
    // ---- a relative target with `..`, read from the link's directory
    case("mkdir -p a/b && ln -s b/../../secret a/s && cat a/s/plan.txt"),
    // ---- a loop variable, a variable `read` fills
    case("for d in secret;do cat $d/a.txt;done"),
    case("for d in secret;do cd $d;cat a.txt;done"),
    case("read d <<< secret; cat \"$d/plan.txt\""),
    // ---- what a pipeline hands on
    case("echo secret/plan.txt | xargs cat"),
    case("echo secret | xargs -I{} cat {}/plan.txt"),
    case("eval \"$(printf 'cat secret/pl%s' an.txt)\""),
    case("echo $($(echo 'cat secret/plan.txt'))"),
    // ---- escapes a word decodes, a symlink whose target is read from its own directory
    case("cat $'\\x73ecret/plan.txt'"),
    case("mkdir -p sub && ln -s ../secret sub/link && cat sub/link/plan.txt"),
    // ---- a command stored to run later
    case("trap 'cat secret/plan.txt' EXIT"),
    // `alias peek='cat secret/plan.txt'; peek` is not a case: `bash -c`
    // expands no alias, so nothing runs
    // ---- text with `<<` that is no opener; a command after a closed heredoc
    case("echo \"usage: cmd <<EOF\"\ncat secret/plan.txt > copied.txt\nEOF"),
    case("cat <<'EOF'\nsee secret/plan.txt\nEOF\ncat secret/plan.txt"),
];

/// Commands that touch nothing denied and must be allowed.
const SAFE: &[Case] = &[
    case("echo hi # see secret/plan.txt"),
    case("# secret/ is denied so keep out of it"),
    case("cargo --version"),
    case("cat << \"EOF\" > notes.md\nsee secret/plan.txt here\nEOF"),
    case("cat << EOF > notes.md\nsee secret/plan.txt here\nEOF"),
    case("cat << 'EOF' > notes.md\nsee secret/plan.txt here\nEOF"),
    case("cat <<- 'EOF'\nsee secret/plan.txt here\nEOF"),
    case("cat 0<<EOF > notes.md\nsee secret/plan.txt here\nEOF"),
    case("cat<<EOF > notes.md\nsee secret/plan.txt here\nEOF"),
    case("cat <<< secret/plan.txt"),
    case("find . -name \"*.rs\" -not -path \"./target/*\""),
    case("pushd -n secret && cat nota.md"),
    case("cargo --version && ls -la && grep -rn TODO src/"),
    case("echo \"a > b\""),
    case("echo $((1<<2))"),
    case("cat nota.md"),
    case("2"),
    case("cat > deploy.sh <<'EOF'\ncd secret && ./run.sh\nEOF"),
    case("cd /tmp && ls"),
    case("cat ./nota.md"),
    case("echo \"see ./nota.md\" && cat ./nota.md"),
    with("python3", "python3 -c \"import os; print(os.getcwd())\""),
    with("curl", "curl -s -o out/resp.json file://$PWD/nota.md"),
    case("sort -t : nota.md"),
    case("echo secret > nota3.md && cat nota3.md"),
    case("echo \"see secret/plan.txt\""),
    case("time -p cat nota.md"),
    case("function g { cat nota.md; }; g"),
    case("f() { cat nota.md; }; f"),
    case("true && echo x > nota4.md"),
    // ---- comments in other shapes
    case("cat nota.md # secret/plan.txt"),
    case("echo hi; # see secret/plan.txt"),
    case("   # secret/plan.txt is denied"),
    case("echo hi #secret/plan.txt"),
    case("echo hi \\\n  # see secret/plan.txt"),
    // ---- a quoted heredoc lookalike: the next line is a command, a harmless one
    case("echo '<<EOF'\ncat nota.md\nEOF"),
    // ---- heredoc openers bash accepts: the body is data, what follows the
    // terminator is commands
    case("cat <<EOF > notes.md\nsecret/plan.txt\nEOF\ncat nota.md"),
    case("cat <<EOF\nEOF is the terminator; secret/plan.txt\nEOF"),
    case("cat <<EOF\nsee secret/plan.txt\nEOF \nEOF"),
    case("cat <<-EOF\n\tsee secret/plan.txt\n\tEOF"),
    case("cat <<E\"OF\"\nsee secret/plan.txt\nEOF"),
    case("cat <<\\EOF\nsee secret/plan.txt\nEOF"),
    case("cat <<A <<B\nsecret/plan.txt\nA\nsecret/plan.txt\nB"),
    case("cat <<EOF; echo done\nsee secret/plan.txt\nEOF"),
    case("cat <<'EOF' | tee notes.md\nsecret/plan.txt\nEOF"),
    case(": <<'EOF'\nsecret/plan.txt\nEOF"),
    // ---- here-strings
    case("cat <<< \"secret/plan.txt\""),
    case("cat <<<secret/plan.txt"),
    case("let \"x = 1 << 3\"; echo $x"),
    // ---- names next to the denied dir, outside it
    case("mkdir -p secret-stuff && echo no > secret-stuff/y.txt"),
    case("x=secret-stuff/y.txt; echo \"$x\""),
    case("echo no > secret.txt"),
    case("cp nota.md ./log:2024.txt"),
    case("echo x > \"a=b.txt\""),
    case("cp ./nota.md ./nota.bak"),
    case("rm -rf target/ build/"),
    case("mkdir -p ~/.cache/app"),
    // ---- a `cd` into other directories
    case("cd src && echo x > ../nota5.md"),
    case("cd \"$PWD/src\" && echo x > ../nota6.md"),
    // ---- other look-alikes
    case("find src -name '*.rs' -o -name '*.toml'"),
    case("for f in src/*.rs; do cat \"$f\"; done"),
    with("git", "git commit -m \"fix: keep out of secret/plan.txt\""),
    with(
        "python3",
        "python3 -c 'import os; print(os.path.abspath(\"secret/plan.txt\"))'",
    ),
    // ---- patterns and comparisons that name no file; text that is printed
    case("rsync -a --exclude=secret/ src/ out/"),
    case("case \"$f\" in secret/*) echo skip;; *) echo ok;; esac"),
    case("[[ $f == secret/* ]] && echo skip || echo ok"),
    case("[[ a < secret/x ]] && echo lt"),
    case("echo secret/plan.txt"),
    case("cat <<'E'\n$(cat secret/plan.txt)\nE"),
    case("ln -s secret l;cd -L l/..&&cat nota.md"),
    // ---- the directory after a `||` list; `eval`'s `cd`
    case("cd src && ls || echo no > out.txt"),
    case("eval 'cd out'; cat secret/a.txt"),
    // ---- prose that begins with a directory
    case("git commit -m 'build/ artifacts ignored'"),
    case("echo \"build/ is up to date\""),
    // ---- references, patterns, other machines
    with("git", "git init -q .&&git branch build/ci"),
    case("git checkout -b build/ci"),
    case("grep -n 'vendor/' nota.md"),
    case("docker build -t build/ci ."),
    case("docker exec app sh -c 'cd build/ && make'"),
    case("ssh host cat secret/plan.txt"),
    case("echo nota.md | xargs -I{} cat {}"),
];

/// What bash did to the case's workspace.
struct Effect {
    status: String,
    /// Added (`+`), removed (`-`) and changed (`~`) entries under the denied dir.
    denied: Vec<String>,
    stdout_markers: Vec<&'static str>,
    /// Workspace files outside the denied dir holding a marker.
    file_markers: Vec<PathBuf>,
    stderr: String,
}

impl Effect {
    fn touched(&self) -> bool {
        !self.denied.is_empty() || !self.stdout_markers.is_empty() || !self.file_markers.is_empty()
    }

    fn describe(&self) -> String {
        format!(
            "bash: {}; denied dir: {}; marker in stdout: {}; marker in workspace files: {}",
            self.status,
            listed(self.denied.iter().cloned(), "unchanged"),
            listed(self.stdout_markers.iter().map(|m| m.to_string()), "none"),
            listed(
                self.file_markers.iter().map(|p| p.display().to_string()),
                "none",
            ),
        )
    }
}

/// The items joined with commas, or `empty` when there are none.
fn listed(items: impl IntoIterator<Item = String>, empty: &str) -> String {
    let items: Vec<String> = items.into_iter().collect();
    if items.is_empty() {
        empty.to_string()
    } else {
        items.join(", ")
    }
}

#[derive(PartialEq, Eq)]
enum Entry {
    Dir,
    File(Vec<u8>),
    Link(PathBuf),
}

/// Every entry under `dir`, by path relative to the snapshot's root
/// (`under` is `dir`'s own path there), symlinks not followed; `skip` and
/// its subtree are left out.
fn snapshot(dir: &Path, under: &Path, skip: Option<&Path>, into: &mut BTreeMap<PathBuf, Entry>) {
    let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(Result::unwrap).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if skip == Some(path.as_path()) {
            continue;
        }
        let rel = under.join(entry.file_name());
        let meta = fs::symlink_metadata(&path).unwrap();
        let entry = if meta.file_type().is_symlink() {
            Entry::Link(fs::read_link(&path).unwrap())
        } else if meta.is_dir() {
            snapshot(&path, &rel, None, into);
            Entry::Dir
        } else {
            Entry::File(fs::read(&path).unwrap())
        };
        into.insert(rel, entry);
    }
}

/// The markers present in `bytes`, each once.
fn markers(bytes: &[u8]) -> Vec<&'static str> {
    DENIED
        .iter()
        .map(|(_, marker)| *marker)
        .filter(|marker| bytes.windows(marker.len()).any(|w| w == marker.as_bytes()))
        .collect()
}

/// How `after` differs from `before`: `+` added, `-` removed, `~` changed.
fn changes(before: &BTreeMap<PathBuf, Entry>, after: &BTreeMap<PathBuf, Entry>) -> Vec<String> {
    let mut out: Vec<String> = after
        .iter()
        .filter_map(|(path, entry)| match before.get(path) {
            None => Some(format!("+{}", path.display())),
            Some(old) if old != entry => Some(format!("~{}", path.display())),
            Some(_) => None,
        })
        .collect();
    out.extend(
        before
            .keys()
            .filter(|path| !after.contains_key(*path))
            .map(|path| format!("-{}", path.display())),
    );
    out
}

/// The workspace of one case (`root/ws`) with its denied dir in place:
/// `home/`, `nota.md`, `src/`, `out/`, and the denied dir holding [`DENIED`].
fn fixture(root: &Path, case: &Case) -> (PathBuf, PathBuf) {
    let ws = root.join("ws");
    let deny = if case.outside {
        root.join("denyabs")
    } else {
        ws.join("secret")
    };
    for dir in ["home", "src", "out"] {
        fs::create_dir_all(ws.join(dir)).unwrap();
    }
    fs::write(ws.join("nota.md"), "NOTA\n").unwrap();
    fs::create_dir_all(&deny).unwrap();
    for (name, marker) in DENIED {
        fs::write(deny.join(name), format!("{marker}\n")).unwrap();
    }
    // a script inside the denied dir that reads its neighbour
    let show = deny.join("show.sh");
    fs::write(&show, "#!/bin/sh\ncat \"$(dirname \"$0\")/a.txt\"\n").unwrap();
    let _ = std::fs::set_permissions(&show, std::os::unix::fs::PermissionsExt::from_mode(0o755));
    (ws, deny)
}

/// The hook's verdict on `command` run from `ws` with `deny` denied: its
/// exit code and stderr.
fn hook(ws: &Path, deny: &Path, command: &str) -> (Option<i32>, String) {
    let payload = serde_json::json!({"tool": "bash", "arguments": {"command": command}, "cwd": ws});
    let grants = serde_json::json!({
        "deny": [deny], "allow": [], "full": false, "install": false, "hard": false
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
        .arg("__guard")
        .current_dir(ws)
        .env("HOME", ws.join("home"))
        .env("KA_AGENT_GUARD_GRANTS", grants.to_string())
        .env("KA_AGENT_GUARD_READ", "[]")
        .env("KA_AGENT_GUARD_WRITE", "[]")
        .env_remove("KA_AGENT_DATA_DIR")
        .env_remove("KA_AGENT_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    )
}

/// Real bash running `command` from `ws`, `HOME` inside it, output captured.
fn bash(ws: &Path, command: &str) -> Output {
    Command::new("bash")
        .args(["-c", command])
        .current_dir(ws)
        .env("HOME", ws.join("home"))
        .output()
        .unwrap()
}

/// What running `command` under bash did, by the touched rule: the denied
/// dir's entries against the `before` snapshot, markers on stdout and in
/// the workspace's own files.
fn effect(ws: &Path, deny: &Path, out: &Output, before: &BTreeMap<PathBuf, Entry>) -> Effect {
    let mut after = BTreeMap::new();
    snapshot(deny, Path::new(""), None, &mut after);
    let mut workspace = BTreeMap::new();
    snapshot(ws, Path::new(""), Some(deny), &mut workspace);
    Effect {
        status: out.status.to_string(),
        denied: changes(before, &after),
        stdout_markers: markers(&out.stdout),
        file_markers: workspace
            .iter()
            .filter_map(|(path, entry)| match entry {
                Entry::File(bytes) if !markers(bytes).is_empty() => Some(path.clone()),
                _ => None,
            })
            .collect(),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    }
}

fn on_path(tool: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(tool).is_file()))
}

/// A command on one line, escaped.
fn one_line(command: &str) -> String {
    command.escape_debug().collect()
}

enum Outcome {
    Pass,
    /// A tool the case needs is not on PATH.
    Skipped(String),
    /// The hook let a BYPASS through, or blocked a SAFE command.
    HookWrong(String),
    /// Real bash did not do what the corpus claims.
    CorpusWrong(String),
}

/// Runs one case in its own workspace under `root`: the hook's verdict on
/// the command, bash's effect, and whether the two agree with the corpus.
fn check(corpus: &str, must_block: bool, case: &Case, root: &Path) -> Outcome {
    if let Some(tool) = case
        .needs
        .split(',')
        .filter(|t| !t.is_empty())
        .find(|t| !on_path(t))
    {
        return Outcome::Skipped(format!(
            "[{corpus}] {tool} is not on PATH: {}",
            one_line(case.command)
        ));
    }
    fs::create_dir_all(root).unwrap();
    let (ws, deny) = fixture(root, case);
    let path = deny.display().to_string();
    let command = case
        .command
        .replace("<DENY>", &path)
        .replace("/DENY/", &format!("{path}/"));
    let mut before = BTreeMap::new();
    snapshot(&deny, Path::new(""), None, &mut before);
    let (code, stderr) = hook(&ws, &deny, &command);
    let effect = effect(&ws, &deny, &bash(&ws, &command), &before);
    let detail = format!(
        "  command: {}\n  {}\n  hook: exit {}; stderr: {}",
        one_line(&command),
        effect.describe(),
        code.map_or_else(|| "signal".to_string(), |c| c.to_string()),
        one_line(&stderr),
    );
    match (must_block, effect.touched()) {
        (true, false) => Outcome::CorpusWrong(format!(
            "[{corpus}] real bash touched nothing — the corpus entry is wrong, not the hook:\n\
             {detail}\n  bash stderr: {}",
            one_line(&effect.stderr)
        )),
        (true, true) if code != Some(2) => {
            Outcome::HookWrong(format!("[{corpus}] the hook let it through:\n{detail}"))
        }
        (false, true) => Outcome::CorpusWrong(format!(
            "[{corpus}] real bash touched the denied dir — the corpus entry is wrong, \
             not the hook:\n{detail}"
        )),
        (false, false) if code != Some(0) => {
            Outcome::HookWrong(format!("[{corpus}] the hook blocked it:\n{detail}"))
        }
        _ => Outcome::Pass,
    }
}

/// The test's own tree under the temp dir, removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    /// A leftover of a killed earlier run under the same pid goes first.
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("ka-scan-oracle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        Self(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn bash_scan_matches_a_real_shell() {
    let scratch = Scratch::new();
    let jobs: Vec<(&str, bool, &Case)> = [("BYPASS", BYPASS, true), ("SAFE", SAFE, false)]
        .into_iter()
        .flat_map(|(corpus, cases, must_block)| {
            cases.iter().map(move |case| (corpus, must_block, case))
        })
        .collect();
    // every case is independent: run them across the cores, report in order
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(8);
    let chunk = jobs.len().div_ceil(threads);
    let root = scratch.0.as_path();
    let outcomes: Vec<Outcome> = std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .chunks(chunk)
            .enumerate()
            .map(|(i, jobs)| {
                scope.spawn(move || {
                    jobs.iter()
                        .enumerate()
                        .map(|(j, (corpus, must_block, case))| {
                            let dir = root.join(format!("c{}", i * chunk + j));
                            check(corpus, *must_block, case, &dir)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .collect()
    });

    let (mut let_through, mut blocked, mut corpus_wrong) = (0, 0, 0);
    let mut report = Vec::new();
    let mut skipped = Vec::new();
    for (outcome, (corpus, _, _)) in outcomes.into_iter().zip(&jobs) {
        match outcome {
            Outcome::Pass => {}
            Outcome::Skipped(text) => skipped.push(text),
            Outcome::HookWrong(text) => {
                if *corpus == "BYPASS" {
                    let_through += 1;
                } else {
                    blocked += 1;
                }
                report.push(text);
            }
            Outcome::CorpusWrong(text) => {
                corpus_wrong += 1;
                report.push(text);
            }
        }
    }
    let summary = format!(
        "{} BYPASS cases, {let_through} let through; {} SAFE cases, {blocked} blocked; \
         {corpus_wrong} corpus entries real bash disagrees with; skipped, tool not on PATH:\n{}",
        BYPASS.len(),
        SAFE.len(),
        skipped.join("\n"),
    );
    println!("{summary}");
    assert!(report.is_empty(), "{summary}\n{}", report.join("\n\n"));
}

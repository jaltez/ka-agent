//! `ka-agent __guard`: the engine's pre_tool_use hook that keeps the
//! assistant out of ka-agent's own files. The engine matches rules on the
//! raw path argument, so `write { path: "../config.toml" }` from the
//! workspace never hits a pattern rule; this hook normalizes the path
//! (`~`, `.`, `..`, symlinks) and refuses when it lands inside a
//! protected list.
//!
//! A bash command names its paths as words: every path-shaped one, every
//! redirect target, every value of a directory flag and every bare name
//! with a directory in it, each spelled against the directory in effect
//! where it appears — a `cd` earlier in the command is followed (see
//! [`bash_paths`]), so `cd secret && echo x > out.txt` is checked as
//! `<cwd>/secret/out.txt`, and a `cd` into a denied directory is refused by
//! itself. The scan is lexical and best-effort: a path a program derives
//! without naming it, or a bare name that is a directory (`rm -rf secret`),
//! is not seen. The sandbox is the hard boundary, this hook the guard in
//! front of it.
//!
//! Contract (ka engine hooks): the tool call arrives as JSON on stdin
//! `{"tool","arguments","cwd"}`; exit 2 blocks the call and stderr is the
//! reason the model sees. Any other exit allows it.

use std::path::{Path, PathBuf};

use ka_agent_core::fs::{inside, lexical, resolve};
use serde_json::Value;

/// Protected lists, from the worker env (set by the daemon).
fn protected(var: &str) -> Vec<PathBuf> {
    std::env::var_os(var)
        .map(|joined| std::env::split_paths(&joined).collect())
        .unwrap_or_default()
}

/// The path argument of a file tool (`grep`, `glob` and `code_map` may
/// omit it: then `cwd`).
fn target_path(tool: &str, args: &Value, cwd: &Path) -> Option<PathBuf> {
    let raw = args
        .get("path")
        .and_then(Value::as_str)
        .or_else(|| args.get("file").and_then(Value::as_str))
        .map(str::to_string);
    let raw = match raw {
        Some(r) => r,
        // grep/glob/code_map legitimately cover the whole cwd; glob never
        // writes
        None if matches!(tool, "grep" | "glob" | "code_map") => cwd.display().to_string(),
        None => return None,
    };
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        home.join(rest).display().to_string()
    } else {
        raw
    };
    let p = PathBuf::from(expanded);
    Some(if p.is_absolute() { p } else { cwd.join(p) })
}

/// Grant decisions from the worker env (`KA_AGENT_GUARD_GRANTS`,
/// serialized by `WorkerEnv::sanitize`). Absent env = all-false: every
/// grant check below stays off.
#[derive(Debug, Clone, Default, PartialEq)]
struct Grants {
    install: bool,
    full: bool,
    hard: bool,
    deny: Vec<PathBuf>,
    allow: Vec<PathBuf>,
}

fn grants_env() -> Grants {
    let Some(text) = std::env::var("KA_AGENT_GUARD_GRANTS").ok() else {
        return Grants::default();
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return Grants::default();
    };
    let dirs = |key: &str| -> Vec<PathBuf> {
        v[key]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|d| d.as_str())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default()
    };
    Grants {
        install: v["install"].as_bool().unwrap_or(false),
        full: v["full"].as_bool().unwrap_or(false),
        hard: v["hard"].as_bool().unwrap_or(false),
        deny: dirs("deny"),
        allow: dirs("allow"),
    }
}

/// Bash self-protection beyond the file-level list. In every mode the
/// enumerated own files (config, store, secrets, …) are denied; when
/// `hard` (allow mode or `grants.full`) no operator gate remains for
/// bash, so the whole data root and the binary are protected too — the
/// workspace (the hook's `cwd`) and the attachments dir stay writable.
fn bash_protects(resolved: &Path, cwd: &Path, hard: bool) -> Option<String> {
    if let Some(hit) = inside(resolved, &protected("KA_AGENT_GUARD_WRITE")) {
        return Some(format!(
            "protected: ka-agent's own files ({} is inside {})",
            resolved.display(),
            hit.display()
        ));
    }
    if !hard {
        return None;
    }
    let root = std::env::var_os("KA_AGENT_DATA_DIR").map(PathBuf::from)?;
    let hit = inside(resolved, std::slice::from_ref(&root))?;
    let r = resolve(resolved);
    let open = [resolve(cwd), resolve(&root.join("attachments"))];
    if open.iter().any(|ok| r == *ok || r.starts_with(ok)) {
        return None;
    }
    if let Ok(exe) = std::env::current_exe()
        && resolve(&exe) == r
    {
        return Some(format!(
            "protected: ka-agent's own files ({} is the ka-agent binary)",
            r.display()
        ));
    }
    Some(format!(
        "protected: ka-agent's own files ({} is inside {})",
        r.display(),
        hit.display()
    ))
}

/// Strip one level of quotes when they wrap the whole word.
fn unquote(word: &str) -> &str {
    let bytes = word.as_bytes();
    if bytes.len() >= 2 {
        let (a, b) = (bytes[0], bytes[bytes.len() - 1]);
        if (a == b'"' || a == b'\'') && a == b {
            return &word[1..word.len() - 1];
        }
    }
    word
}

/// True when the word is path-shaped: absolute, home- or
/// dot-relative.
fn path_shaped(word: &str) -> bool {
    word.starts_with('/')
        || word.starts_with("~/")
        || word.starts_with("./")
        || word.starts_with("../")
}

/// True when a word is read as a path: path-shaped, or a bare relative
/// name with a directory in it. A here-string carries text, whatever it
/// looks like.
fn names_a_path(word: &str) -> bool {
    !word.starts_with("<<<") && (path_shaped(word) || nested(word))
}

/// True when a bare relative word names a path: a first component followed
/// by more (`secret/plan.txt`, `src/`). Flags, URLs (`:`), assignments,
/// globs and expansions are not.
fn nested(word: &str) -> bool {
    match word.split_once('/') {
        Some((head, _)) => {
            !head.is_empty()
                && !head.starts_with(['-', '$'])
                && !word.contains([':', '@', '=', '*', '?', '{', '('])
        }
        None => false,
    }
}

/// Split a command into words the way the shell sees structure: whitespace
/// separates (a newline ends a command, like `;`), quotes group and are
/// dropped, and operators outside quotes (`&&`, `||`, `;`, `|`, `&`, `>`,
/// `>>`, `(`, `)`) stand as words of their own. Nothing is expanded: `$X`
/// and backticks stay literal; a backtick substitution groups like a
/// subshell. A heredoc's body is data, not command: the lines between
/// `<<EOF` and `EOF` yield no word.
fn shell_words(command: &str) -> Vec<String> {
    /// Cut the pending word; one that opens a heredoc (`<<EOF`, `<<-EOF`)
    /// queues its delimiter (and whether `<<-` strips leading tabs).
    fn cut(word: &mut String, words: &mut Vec<String>, heredocs: &mut Vec<(String, bool)>) {
        if word.is_empty() {
            return;
        }
        let word = std::mem::take(word);
        if let Some(op) = word.strip_prefix("<<")
            && !word.starts_with("<<<")
        {
            let (strip_tabs, delimiter) = match op.strip_prefix('-') {
                Some(delimiter) => (true, delimiter),
                None => (false, op),
            };
            if !delimiter.is_empty() {
                heredocs.push((delimiter.to_string(), strip_tabs));
            }
        }
        words.push(word);
    }
    let mut words = Vec::new();
    let mut word = String::new();
    // The heredocs opened on the line being read; their bodies follow its newline.
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    let mut rest = command.chars().peekable();
    while let Some(c) = rest.next() {
        match c {
            // the quotes are dropped; what they grouped is one word
            '\'' if !word.ends_with('$') => {
                for c in rest.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    word.push(c);
                }
            }
            // `$'…`: the `$` goes with the quotes
            '\'' => {
                word.pop();
                for c in rest.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    word.push(c);
                }
            }
            '"' => {
                while let Some(c) = rest.next() {
                    match c {
                        '"' => break,
                        // inside double quotes a backslash escapes these
                        '\\' if rest
                            .peek()
                            .is_some_and(|n| matches!(n, '"' | '\\' | '$' | '`')) =>
                        {
                            word.extend(rest.next());
                        }
                        c => word.push(c),
                    }
                }
            }
            '\\' => word.extend(rest.next()),
            // `(` opens a subshell; the parenthesis of `$(`, `>(`, `<(`
            // stays glued to the operator that needs it
            '(' if matches!(word.as_str(), "$" | ">" | "<") => {
                word.push('(');
                cut(&mut word, &mut words, &mut heredocs);
            }
            '(' | ')' => {
                cut(&mut word, &mut words, &mut heredocs);
                words.push(c.to_string());
            }
            '>' => {
                cut(&mut word, &mut words, &mut heredocs);
                let mut op = String::from(">");
                if rest.next_if(|&n| n == '>').is_some() {
                    op.push('>');
                }
                match rest.peek() {
                    // `>&2` copies a file descriptor: no file is named
                    Some('&') => {
                        op.push('&');
                        while let Some(&n) = rest.peek() {
                            if n.is_whitespace() || matches!(n, '>' | '<' | ')' | ';' | '|' | '&') {
                                break;
                            }
                            rest.next();
                            op.push(n);
                        }
                    }
                    // `>|`: the clobbering redirect
                    Some('|') => {
                        rest.next();
                    }
                    _ => {}
                }
                words.push(op);
            }
            '&' | '|' => {
                cut(&mut word, &mut words, &mut heredocs);
                let doubled = rest.next_if(|&n| n == c).is_some();
                words.push(if doubled {
                    format!("{c}{c}")
                } else {
                    c.to_string()
                });
            }
            ';' | '`' => {
                cut(&mut word, &mut words, &mut heredocs);
                words.push(c.to_string());
            }
            '\n' => {
                cut(&mut word, &mut words, &mut heredocs);
                words.push(";".into());
                // The bodies of the heredocs this line opened are not read.
                for (delimiter, strip_tabs) in heredocs.drain(..) {
                    let mut closed = false;
                    while !closed {
                        let mut line = String::new();
                        let mut newline = false;
                        for c in rest.by_ref() {
                            if c == '\n' {
                                newline = true;
                                break;
                            }
                            line.push(c);
                        }
                        let body = if strip_tabs {
                            line.trim_start_matches('\t')
                        } else {
                            line.as_str()
                        };
                        if body == delimiter {
                            closed = true;
                        } else if !newline {
                            // unterminated: the rest of the command is the body
                            break;
                        }
                    }
                }
            }
            c if c.is_whitespace() => cut(&mut word, &mut words, &mut heredocs),
            c => word.push(c),
        }
    }
    cut(&mut word, &mut words, &mut heredocs);
    words
}

/// A path the command names, spelled against the directory in effect where
/// it appears.
#[derive(Debug, PartialEq, Eq)]
struct BashPath {
    path: PathBuf,
    /// A `cd` target: the directory itself is what lands in a denied dir.
    cd: bool,
}

/// `token` as the shell would spell it: `~` through `home`, relative
/// against `base`, absolute as is. `None` for a home-relative name with no
/// `HOME`.
fn spelled_path(token: &str, base: &Path, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(rest) = token.strip_prefix("~/") {
        return home.map(|h| h.join(rest));
    }
    let path = Path::new(token);
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    })
}

/// The directory a `cd` lands in. `None` when it cannot be known here: `-`
/// is the previous directory, `$X` an expansion, a glob resolves at run time.
fn cd_directory(word: &str, cur: &Path, home: Option<&Path>) -> Option<PathBuf> {
    if word == "-" || word.contains(['$', '`', '*', '?', '[']) {
        return None;
    }
    if word == "~" {
        return home.map(PathBuf::from);
    }
    spelled_path(word, cur, home).map(|p| lexical(&p))
}

/// Flags whose value is a directory (`git -C`, `make -C`, `tar -C`, `cp -t`,
/// `cmake -D` aside): the word after them is a path whatever it looks like.
const DIR_FLAGS: [&str; 8] = [
    "-C",
    "-t",
    "-D",
    "--target-directory",
    "--directory",
    "--cache-dir",
    "--git-dir",
    "--work-tree",
];

/// What a `NAME=value` or `--flag=value` word assigns, when the name is
/// plain (`path=`, `--output=`, `of=`): the value is what may name a path.
fn assigned_value(word: &str) -> Option<&str> {
    let (name, value) = word.trim_start_matches('-').split_once('=')?;
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then_some(value)
}

/// Words that still precede the command word: a reserved word (`{`, `if`,
/// `then`, `!`…), `time`, `command`, `builtin`, or a `NAME=value` prefix.
fn precedes_command(word: &str) -> bool {
    matches!(
        word,
        "{" | "!"
            | "if"
            | "then"
            | "elif"
            | "else"
            | "while"
            | "until"
            | "do"
            | "time"
            | "command"
            | "builtin"
    ) || (!word.starts_with('-') && assigned_value(word).is_some())
}

/// The paths a bash command names, each spelled against the directory in
/// effect where it appears: path-shaped words, redirect targets and the
/// values of directory flags (whatever they look like), bare names with a
/// directory in them, assigned values. A `cd` is followed through the rest
/// of the command — a subshell, a backtick substitution or a `$(…)` keeps
/// it to itself, and after `||` the `cd` did not take — and is reported
/// itself ([`BashPath::cd`]), so the directory it moves into is checked
/// too. A `cd` that cannot be followed (`cd -`, `cd $X`) is read as a
/// no-op: the names after it are checked where the last known directory
/// would put them.
fn bash_paths(command: &str, cwd: &Path, home: Option<&Path>) -> Vec<BashPath> {
    let mut out = Vec::new();
    let mut cur = cwd.to_path_buf();
    // The directory when the current command began: where `||` resumes.
    let mut segment = cur.clone();
    let mut subshells: Vec<PathBuf> = Vec::new();
    let mut pushed: Vec<PathBuf> = Vec::new();
    let mut backtick = false;
    // What the next word is: the start of a command, a `cd` argument, a
    // redirect target, the value of a directory flag.
    let (mut program, mut cd, mut target, mut dir_flag) = (true, false, false, false);
    // A pending `cd` is a `pushd`: the directory left behind is remembered.
    let mut push = false;
    for word in shell_words(command) {
        match word.as_str() {
            "&&" | "|" | ";" | "&" | "||" => {
                if word == "||" {
                    cur = segment.clone();
                } else if cd && let Some(dir) = home {
                    // a bare `cd` goes home
                    cur = dir.to_path_buf();
                }
                segment = cur.clone();
                (program, cd, target, dir_flag) = (true, false, false, false);
                continue;
            }
            w if w.ends_with('(') => {
                subshells.push(cur.clone());
                segment = cur.clone();
                (program, cd, target, dir_flag) = (true, false, false, false);
                continue;
            }
            ")" => {
                let Some(outer) = subshells.pop() else {
                    // a `case` pattern's `)`: what follows is a command
                    (program, cd, target, dir_flag) = (true, false, false, false);
                    continue;
                };
                cur = outer;
                segment = cur.clone();
                (program, cd, target, dir_flag) = (false, false, false, false);
                continue;
            }
            "`" => {
                if backtick && let Some(outer) = subshells.pop() {
                    cur = outer;
                } else if !backtick {
                    subshells.push(cur.clone());
                }
                backtick = !backtick;
                segment = cur.clone();
                (program, cd, target, dir_flag) = (true, false, false, false);
                continue;
            }
            ">" | ">>" => {
                // a leading redirect leaves the command word still to come
                target = true;
                cd = false;
                continue;
            }
            _ => {}
        }
        if target || dir_flag {
            // `>&2` copies a descriptor; a flag's own value is not its directory
            let names_one = if dir_flag {
                word == "-" || !word.starts_with('-')
            } else {
                !word.starts_with('&')
            };
            (target, dir_flag) = (false, false);
            if names_one && let Some(path) = spelled_path(&word, &cur, home) {
                out.push(BashPath { path, cd: false });
            }
            continue;
        }
        if program {
            if matches!(word.as_str(), "cd" | "pushd") {
                cd = true;
                push = word == "pushd";
                program = false;
                continue;
            }
            if word == "popd" {
                if let Some(dir) = pushed.pop() {
                    cur = dir;
                }
                program = false;
                continue;
            }
            // `2> file cmd`: the descriptor number is no command word
            if precedes_command(&word)
                || (!word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()))
            {
                continue;
            }
        }
        program = false;
        if cd {
            // `cd -P dir`, `cd -- dir`
            if word.starts_with('-') && word.len() > 1 {
                continue;
            }
            cd = false;
            if let Some(dir) = cd_directory(&word, &cur, home) {
                if push {
                    pushed.push(cur.clone());
                }
                cur = dir.clone();
                out.push(BashPath {
                    path: dir,
                    cd: true,
                });
            }
            push = false;
            continue;
        }
        // `--target-directory=dir`
        if let Some((flag, value)) = word.split_once('=') {
            if DIR_FLAGS.contains(&flag)
                && !value.is_empty()
                && let Some(path) = spelled_path(value, &cur, home)
            {
                out.push(BashPath { path, cd: false });
            }
        } else if DIR_FLAGS.contains(&word.as_str()) {
            dir_flag = true;
        }
        let value = word.trim_end_matches(',');
        let candidate = assigned_value(value).unwrap_or(value);
        if names_a_path(candidate)
            && let Some(path) = spelled_path(candidate, &cur, home)
        {
            out.push(BashPath { path, cd: false });
        }
    }
    out
}

/// The deny grant a resolved path lands in, as the model reads it. A `cd`
/// target names the directory itself, so the reason says so.
fn deny_reason(resolved: &Path, cd: bool, deny: &[PathBuf]) -> Option<String> {
    inside(resolved, deny).map(|hit| {
        let what = if cd {
            "the command changes into it; "
        } else {
            ""
        };
        format!(
            "denied by grant for {} — {what}remove or change the [[grants.path]] entry to allow it",
            hit.display()
        )
    })
}

/// The first program word of one shell segment and the words after it,
/// with sudo/doas (and their flags, including `-u <user>`-style pairs)
/// stripped. `None` when the segment names nothing.
fn split_program(segment: &str) -> Option<(String, Vec<String>)> {
    let words: Vec<String> = segment
        .split_whitespace()
        .map(|w| unquote(w).trim_end_matches([';', ',']).to_string())
        .collect();
    let mut i = 0;
    if words.first().is_some_and(|w| w == "sudo" || w == "doas") {
        i = 1;
        while i < words.len() {
            let w = &words[i];
            if w == "-u" || w == "-g" {
                i += 2; // the flag and its value
            } else if w.starts_with('-') {
                i += 1;
            } else {
                break;
            }
        }
    }
    let prog = words.get(i)?;
    let base = prog.rsplit('/').next().unwrap_or(prog).to_string();
    Some((base, words[i + 1..].to_vec()))
}

/// True when the command installs software. Conservative by design:
/// plain `apt list`, `pip show` or `npm install` (local) never match —
/// only install subcommands (and `-g` for npm) do.
fn install_class(command: &str) -> bool {
    for segment in command.split([';', '\n']).flat_map(|s| {
        s.split("&&")
            .flat_map(|s| s.split("||"))
            .flat_map(|s| s.split('|'))
    }) {
        let Some((prog, rest)) = split_program(segment) else {
            continue;
        };
        // first word after the program that is not a flag
        let sub = rest.iter().find(|w| !w.starts_with('-'));
        let any = |needle: &str| rest.iter().any(|w| w == needle);
        let installs = match prog.as_str() {
            "apt" | "apt-get" | "dnf" | "yum" | "pip" | "pip3" | "pipx" | "cargo" | "go" => {
                sub.is_some_and(|s| s == "install")
            }
            "dpkg" => any("-i") || any("--install"),
            "pacman" => ["-S", "-Sy", "-Su", "-Syu", "-Syy", "-Syyu", "--sync"]
                .iter()
                .any(|f| any(f)),
            "npm" => {
                sub.is_some_and(|s| s == "install" || s == "i" || s == "add")
                    && (any("-g") || any("--global"))
            }
            "nix-env" => any("-i") || any("-iA") || any("--install"),
            _ => false,
        };
        if installs {
            return true;
        }
    }
    false
}

/// Every path the command names, resolved the way the shell would land on
/// it, against the bash checks.
fn bash_guard(command: &str, cwd: &Path, g: &Grants) -> std::process::ExitCode {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    for item in bash_paths(command, cwd, home.as_deref()) {
        let resolved = resolve(&item.path);
        // Self-protection always holds, whatever the grants.
        if let Some(reason) = bash_protects(&resolved, cwd, g.hard) {
            eprintln!("{reason}");
            return std::process::ExitCode::from(2);
        }
        if !g.full
            && let Some(reason) = deny_reason(&resolved, item.cd, &g.deny)
        {
            eprintln!("{reason}");
            return std::process::ExitCode::from(2);
        }
    }
    if g.full {
        // No gate remains: pre-approve so ask mode never asks.
        println!("{{\"decision\":\"allow\"}}");
        return std::process::ExitCode::SUCCESS;
    }
    if install_class(command) {
        if g.install {
            // Pre-approve: the hook's allow downgrades the permission
            // ask to allow (hardstops still apply engine-side).
            println!("{{\"decision\":\"allow\"}}");
        } else {
            eprintln!("app installs are denied — set grants.install = true to allow them");
            return std::process::ExitCode::from(2);
        }
    }
    std::process::ExitCode::SUCCESS
}

pub fn run() -> std::process::ExitCode {
    let mut input = String::new();
    if std::io::Read::read_to_string(&mut std::io::stdin(), &mut input).is_err() {
        return std::process::ExitCode::SUCCESS;
    }
    let Ok(payload) = serde_json::from_str::<Value>(input.trim()) else {
        return std::process::ExitCode::SUCCESS;
    };
    let tool = payload["tool"].as_str().unwrap_or("");
    let args = payload.get("arguments").cloned().unwrap_or(Value::Null);
    let cwd = payload["cwd"]
        .as_str()
        .filter(|c| !c.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"));
    let g = grants_env();
    if tool == "bash" {
        let command = args["command"].as_str().unwrap_or("");
        return bash_guard(command, &cwd, &g);
    }
    let Some(target) = target_path(tool, &args, &cwd) else {
        return std::process::ExitCode::SUCCESS;
    };
    let resolved = resolve(&target);
    let list = match tool {
        "write" | "edit" => protected("KA_AGENT_GUARD_WRITE"),
        "read" | "grep" | "code_map" => protected("KA_AGENT_GUARD_READ"),
        _ => return std::process::ExitCode::SUCCESS,
    };
    if let Some(hit) = inside(&resolved, &list) {
        eprintln!(
            "protected: ka-agent's own files ({} is inside {})",
            resolved.display(),
            hit.display()
        );
        return std::process::ExitCode::from(2);
    }
    if !g.full
        && let Some(reason) = deny_reason(&resolved, false, &g.deny)
    {
        eprintln!("{reason}");
        return std::process::ExitCode::from(2);
    }
    // A granted dir pre-approves the write/edit call (the hook's allow
    // only downgrades an ask: engine deny rules still refuse). This is
    // the mechanism for N allow dirs — no first-rule-per-tool quirk.
    if matches!(tool, "write" | "edit") && (g.full || inside(&resolved, &g.allow).is_some()) {
        println!("{{\"decision\":\"allow\"}}");
    }
    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    /// The paths a command names with `cwd = /ws` and `HOME = /home/u`, as
    /// they read from the workspace.
    fn rels(command: &str) -> Vec<String> {
        bash_paths(command, Path::new("/ws"), Some(Path::new("/home/u")))
            .into_iter()
            .map(|p| {
                let spelled = p.path.display().to_string();
                spelled.strip_prefix("/ws/").unwrap_or(&spelled).to_string()
            })
            .collect()
    }

    #[test]
    fn paths_are_spelled_against_the_command_cwd() {
        assert_eq!(rels("touch /tmp/outside-grants"), ["/tmp/outside-grants"]);
        assert_eq!(
            rels("echo x > /srv/log.txt 2>>/srv/err.txt"),
            ["/srv/log.txt", "/srv/err.txt"]
        );
        assert_eq!(
            rels("cat ~/notes ./here ../up;"),
            ["/home/u/notes", "./here", "../up"]
        );
        assert_eq!(
            rels("tool --flag path=/etc/app.conf plain"),
            ["/etc/app.conf"]
        );
        // words that are not paths and redirects without targets never appear
        assert!(rels("echo hi && ls -la").is_empty());
        // quotes are dropped, so a quoted path is one word
        assert_eq!(rels("rm '/root/secret'"), ["/root/secret"]);
        assert_eq!(rels("rm '/root/secret file'"), ["/root/secret file"]);
        assert_eq!(rels("echo x > 'my file.txt'"), ["my file.txt"]);
    }

    #[test]
    fn redirect_targets_are_paths_however_they_are_spelled() {
        // glued or separate, any shape: a bare relative name lands in the cwd
        assert_eq!(rels("echo no > secret/y.txt"), ["secret/y.txt"]);
        assert_eq!(rels("echo no>secret/y.txt"), ["secret/y.txt"]);
        assert_eq!(
            rels("cat secret/a.txt >w.txt 2>&1"),
            ["secret/a.txt", "w.txt"]
        );
        // `>&2` copies a descriptor, `>(…)` is a process substitution: neither names a file
        assert_eq!(
            rels("cmd 2>&1 >f.txt | tee secret/log.txt"),
            ["f.txt", "secret/log.txt"]
        );
        assert_eq!(rels("cat >(ls) <(cat secret/x.txt)"), ["secret/x.txt"]);
    }

    #[test]
    fn a_cd_is_followed_through_the_command() {
        // the directory in effect where the word appears
        assert_eq!(
            rels("cd secret && echo no > w.txt"),
            ["secret", "secret/w.txt"]
        );
        assert_eq!(rels("cd secret&&echo no>w.txt"), ["secret", "secret/w.txt"]);
        assert_eq!(rels("cd a; cd b; echo > c.txt"), ["a", "a/b", "a/b/c.txt"]);
        assert_eq!(
            rels("cd secret\ncat ../x.txt"),
            ["secret", "secret/../x.txt"]
        );
        assert_eq!(
            rels("cd -- secret && echo > o.txt"),
            ["secret", "secret/o.txt"]
        );
        // a subshell keeps its `cd`; after `||` the `cd` did not take
        assert_eq!(
            rels("(cd secret && ls); echo > out.txt"),
            ["secret", "out.txt"]
        );
        assert_eq!(rels("cd secret || echo > out.txt"), ["secret", "out.txt"]);
        assert_eq!(
            rels("cd secret && ls || echo > out.txt"),
            ["secret", "secret/out.txt"]
        );
        // a bare `cd` and `cd ~` go home
        assert_eq!(rels("cd && echo > out.txt"), ["/home/u/out.txt"]);
        assert_eq!(
            rels("cd ~/tmp && echo > out.txt"),
            ["/home/u/tmp", "/home/u/tmp/out.txt"]
        );
        // an echo of `cd` is not a `cd`
        assert_eq!(rels("echo cd secret && echo > out.txt"), ["out.txt"]);
    }

    #[test]
    fn heredoc_bodies_are_data_not_commands() {
        // a script written through a heredoc: its `cd` is not the command's
        assert_eq!(
            rels("cat > deploy.sh <<'EOF'\ncd secret && ./run.sh\nEOF\necho done > out.txt"),
            ["deploy.sh", "out.txt"]
        );
        // a path named in the body names nothing; after the body, reading resumes
        assert_eq!(
            rels(
                "cat <<EOF > notes.md\nsee secret/plan.txt and /etc/hosts\nEOF\ncd secret && echo > x.txt"
            ),
            ["notes.md", "secret", "secret/x.txt"]
        );
        // `<<-` strips leading tabs; two heredocs on one line; an unterminated one
        assert!(rels("cat <<-EOF\n\tbody secret/x.txt\n\tEOF").is_empty());
        assert!(rels("cat <<A <<B\nsecret/x.txt\nA\n/y.txt\nB").is_empty());
        assert!(rels("cat <<EOF\nsecret/x.txt").is_empty());
        // a here-string is a word, not a heredoc
        assert!(rels("cat <<<secret/x.txt").is_empty());
    }

    #[test]
    fn a_cd_that_cannot_be_followed_is_read_as_a_no_op() {
        // `-` is the previous directory, `$D` an expansion, a glob resolves at
        // run time: the names after it are read against the last known one
        assert_eq!(rels("cd - && echo > out.txt"), ["out.txt"]);
        assert_eq!(
            rels("cd $D && echo > out.txt && cat /etc/hosts"),
            ["out.txt", "/etc/hosts"]
        );
        assert_eq!(rels("cd secre* && echo > w.txt"), ["w.txt"]);
        assert_eq!(rels("cd $PWD && echo no > secret/y.txt"), ["secret/y.txt"]);
        // the expansion of `cd $(…)/dir` runs in the old directory; so is
        // read what follows it
        assert_eq!(
            rels("cd $(ls secret/b.txt)/x && echo > out.txt"),
            ["secret/b.txt", "/x", "out.txt"]
        );
    }

    #[test]
    fn the_command_word_is_found_behind_prefixes() {
        for command in [
            "if true; then cd secret && echo no > w.txt; fi",
            "{ cd secret && echo no > w.txt; }",
            "FOO=1 cd secret && echo no > w.txt",
            "case $x in a) cd secret && echo no > w.txt;; esac",
            "`cd secret && echo no > w.txt`",
        ] {
            assert_eq!(rels(command), ["secret", "secret/w.txt"], "{command}");
        }
        // a leading redirect names its file, and the command word follows it
        assert_eq!(
            rels("2>/dev/null cd secret && echo no > w.txt"),
            ["/dev/null", "secret", "secret/w.txt"]
        );
    }

    #[test]
    fn directory_flags_and_the_directory_stack() {
        assert_eq!(rels("git -C secret status"), ["secret"]);
        assert_eq!(
            rels("tar -czf /tmp/x.tgz -C secret ."),
            ["/tmp/x.tgz", "secret"]
        );
        assert_eq!(rels("cp a.txt -t secret"), ["secret"]);
        assert_eq!(rels("cp --target-directory=secret a.txt"), ["secret"]);
        // `pushd` remembers where it came from; `popd` returns there
        assert_eq!(
            rels("pushd secret && echo no > w.txt; popd; echo > o.txt"),
            ["secret", "secret/w.txt", "o.txt"]
        );
        // the same flag with a value that is no directory costs nothing:
        // it only ever matters where the name lands
        assert_eq!(rels("sort -t : notes.csv"), [":"]);
    }

    #[test]
    fn quotes_read_like_the_shell() {
        // an escaped quote inside double quotes does not end them
        assert_eq!(rels("echo \"\\\"\"> secret/out.txt"), ["secret/out.txt"]);
        assert_eq!(rels("cat $'secret'/y.txt"), ["secret/y.txt"]);
        // any `name=value`: the value is what may name a path
        assert_eq!(
            rels("dd if=/dev/zero of=secret/y.txt bs=1"),
            ["/dev/zero", "secret/y.txt"]
        );
    }

    #[test]
    fn bare_names_with_a_directory_are_paths() {
        assert_eq!(rels("touch secret/y.txt"), ["secret/y.txt"]);
        assert_eq!(
            rels("cp src/a.txt secret/b.txt"),
            ["src/a.txt", "secret/b.txt"]
        );
        assert_eq!(
            rels("wget --output=secret/x.bin http://h/a/b"),
            ["secret/x.bin"]
        );
        // not paths: a flag glued to one, a URL, a glob, a bare word; an
        // assigned value is read for what it names
        assert_eq!(
            rels("cmd -Isecret/inc k=secret/x http://h/a/b secret x*.txt"),
            ["secret/x"]
        );
        // plain prose with a slash is collected too: like an echoed absolute
        // path, it only ever matters where it lands
        assert_eq!(rels("echo and/or y/n"), ["and/or", "y/n"]);
    }

    #[test]
    fn a_relative_write_into_a_deny_dir_is_denied() {
        let dir = std::env::temp_dir().join(format!("ka-guard-deny-{}", std::process::id()));
        let ws = dir.join("ws");
        std::fs::create_dir_all(ws.join("secret")).unwrap();
        let secret = resolve(&ws.join("secret"));
        let deny = vec![secret.clone()];
        let reasons = |command: &str| {
            bash_paths(command, &ws, Some(&dir.join("home")))
                .into_iter()
                .filter_map(|p| deny_reason(&resolve(&p.path), p.cd, &deny))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            reasons("echo no > secret/y.txt"),
            [
                "denied by grant for {} — remove or change the [[grants.path]] entry to allow it"
                    .replace("{}", secret.display().to_string().as_str())
            ]
        );
        // a bare name after a `cd` is covered by the `cd` itself
        assert_eq!(
            reasons("cd secret && touch q.txt"),
            ["denied by grant for {} — the command changes into it; remove or change the [[grants.path]] entry to allow it"
                .replace("{}", secret.display().to_string().as_str())]
        );
        // the same names outside the deny dir are free
        assert!(reasons("cd src && echo no > w.txt").is_empty());
        assert!(reasons("echo no > y.txt").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dotdot_escape_from_the_workspace_is_caught() {
        let root = std::env::temp_dir().join(format!("ka-guard-esc-{}", std::process::id()));
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(root.join("config.toml"), "x").unwrap();
        let target = target_path("write", &serde_json::json!({"path": "../config.toml"}), &ws)
            .expect("path");
        let resolved = resolve(&target);
        assert!(
            inside(&resolved, &[root.join("config.toml")]).is_some(),
            "{}",
            resolved.display()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn grep_without_a_path_checks_the_cwd() {
        let ws = std::env::temp_dir().join(format!("ka-guard-grep-{}", std::process::id()));
        std::fs::create_dir_all(ws.join("secrets")).unwrap();
        // From the workspace root a bare grep is fine; run from inside the
        // protected dir it is refused.
        let target = target_path("grep", &serde_json::json!({"pattern": "x"}), &ws).expect("cwd");
        assert!(inside(&resolve(&target), &[ws.join("secrets")]).is_none());
        let inside_dir = target_path(
            "grep",
            &serde_json::json!({"pattern": "x"}),
            &ws.join("secrets"),
        )
        .expect("cwd");
        assert!(
            inside(&resolve(&inside_dir), &[ws.join("secrets")]).is_some(),
            "a cwd search inside a protected dir is refused"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn code_map_takes_the_read_check_and_defaults_to_the_cwd() {
        let ws = std::env::temp_dir().join(format!("ka-guard-map-{}", std::process::id()));
        std::fs::create_dir_all(ws.join("secrets")).unwrap();
        // ka 0.14's structural map reads the workspace like `read`/`grep`.
        let named =
            target_path("code_map", &serde_json::json!({"path": "secrets"}), &ws).expect("path");
        assert!(
            inside(&resolve(&named), &[ws.join("secrets")]).is_some(),
            "a map of a protected dir is refused"
        );
        let bare = target_path("code_map", &serde_json::json!({}), &ws).expect("cwd");
        assert_eq!(bare, ws, "no path: the cwd is the target");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn classifier_matches_install_commands_only() {
        for yes in [
            "sudo apt-get install -y cowsay",
            "sudo apt install cowsay",
            "apt-get -y install htop",
            "doas dnf install ripgrep",
            "yum install git",
            "dpkg -i pkg.deb",
            "dpkg --install pkg.deb",
            "pacman -Syu",
            "npm install -g typescript",
            "npm i -g prettier",
            "pip install requests",
            "pip3 install --user httpie",
            "pipx install black",
            "cargo install ripgrep",
            "go install golang.org/x/tools/cmd/goimports@latest",
            "nix-env -i hello",
            "nix-env -iA nixpkgs.hello",
            "cd /tmp && sudo apt-get install -y sl",
            "sudo -u root apt-get install -y sl",
        ] {
            assert!(install_class(yes), "should match: {yes}");
        }
        for no in [
            "apt list --upgradable",
            "apt-get update",
            "pip show requests",
            "pip3 --version",
            "npm install", // local project install
            "npm list -g",
            "cargo build --release",
            "go build ./...",
            "dpkg -l",
            "pacman -Q",
            "nix-env -q",
            "echo apt-get install -y cowsay",
            "cat /var/log/apt-get install notes",
            "sudo ls /root",
        ] {
            assert!(!install_class(no), "must not match: {no}");
        }
    }

    #[test]
    fn split_program_strips_sudo_flags_and_paths() {
        let (prog, rest) = split_program("sudo apt-get install -y cowsay").unwrap();
        assert_eq!(prog, "apt-get");
        assert_eq!(rest, vec!["install", "-y", "cowsay"]);
        let (prog, rest) = split_program("doas -u root ls -la").unwrap();
        assert_eq!(prog, "ls");
        assert_eq!(rest, vec!["-la"]);
        assert_eq!(split_program("/usr/bin/env whoami").unwrap().0, "env");
        assert_eq!(split_program("apt list").unwrap().0, "apt");
        assert_eq!(split_program(""), None);
    }
}

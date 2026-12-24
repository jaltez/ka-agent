//! `ka-agent __guard`: the engine's pre_tool_use hook that keeps the
//! assistant out of ka-agent's own files. The engine matches rules on the
//! raw path argument, so `write { path: "../config.toml" }` from the
//! workspace never hits a pattern rule; this hook normalizes the path
//! (`~`, `.`, `..`, symlinks) and refuses when it lands inside a
//! protected list.
//!
//! A bash command names its paths as words. Two passes read them. The
//! coarse one sees absolute and dot-spelled paths wherever they appear in
//! the raw text, as it always has. The shell one ([`crate::shell_scan`])
//! reads the rest the way bash spells them: quotes, comments, heredoc
//! bodies, redirects, the values of directory flags, `cd`, subshells,
//! globs, a bare directory operand — so `cd secret && echo x > out.txt`
//! is checked as `<cwd>/secret/out.txt`, `cat <secret/plan.txt` as a read
//! of the file, `rm -rf secret` as a command on the directory, and a `cd`
//! into a denied directory is refused by itself. What stays out of reach,
//! by design, is a path a program derives without naming it, and a
//! command that walks the whole workspace without naming it. The sandbox
//! is the hard boundary, this hook the guard in front of it.
//!
//! Contract (ka engine hooks): the tool call arrives as JSON on stdin
//! `{"tool","arguments","cwd"}`; exit 2 blocks the call and stderr is the
//! reason the model sees. Any other exit allows it.

use std::path::{Path, PathBuf};

use ka_agent_core::fs::{inside, resolve};
use serde_json::Value;

use crate::shell_scan::{bash_paths, lands, unreadable_path};

/// Protected lists, from the worker env (set by the daemon).
fn protected(var: &str) -> Vec<PathBuf> {
    std::env::var_os(var)
        .map(|joined| std::env::split_paths(&joined).collect())
        .unwrap_or_default()
}

/// `s` as one shell word: single-quoted, a quote inside spelled `'\''`.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A path as the tool spelled it, made absolute: `~/` against the home
/// directory, anything else against `cwd`.
fn spelled(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        home.join(rest).display().to_string()
    } else {
        raw.to_string()
    };
    let p = PathBuf::from(expanded);
    Some(if p.is_absolute() { p } else { cwd.join(p) })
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
    spelled(&raw, cwd)
}

/// Every file a file tool touches. An `edit` may name several: a batch
/// (`edits: [{path, old, new}, …]`), a patch (whose `---` and `+++`
/// headers do), or one file. The engine's own reader enumerates them, so
/// the guard sees exactly the files the hand would write; anything else
/// is the one `path` argument.
fn targets(tool: &str, args: &Value, cwd: &Path) -> Vec<PathBuf> {
    if tool == "edit" {
        let all = ka_engine::hands::edit::target_paths(args);
        if !all.is_empty() {
            return all.iter().filter_map(|raw| spelled(raw, cwd)).collect();
        }
    }
    target_path(tool, args, cwd).into_iter().collect()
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
    /// The daemon's home (the operator's `~`), for the sensitive list.
    home: Option<PathBuf>,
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
        home: v["home"].as_str().map(PathBuf::from),
    }
}

/// The whole data root and the binary, for when no operator gate remains
/// (`hard`: allow mode or `grants.full`) — then a tool that never asks
/// is all that stands between the model and the store, the memory, every
/// conversation. The workspace (the hook's `cwd`) and the attachments dir
/// stay open. A glob is matched as what it may expand to.
fn hard_protects(resolved: &Path, pattern: Option<&Path>, cwd: &Path) -> Option<String> {
    let root = std::env::var_os("KA_AGENT_DATA_DIR").map(PathBuf::from)?;
    let hit = lands(resolved, pattern, std::slice::from_ref(&root))?;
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

/// Bash self-protection beyond the file-level list. In every mode the
/// enumerated own files (config, store, secrets, …) are denied; when
/// `hard` (allow mode or `grants.full`) no operator gate remains for
/// bash, so the whole data root and the binary are protected too — the
/// workspace (the hook's `cwd`) and the attachments dir stay writable. A
/// glob is matched against the lists as what it may expand to.
fn bash_protects(
    resolved: &Path,
    pattern: Option<&Path>,
    cwd: &Path,
    hard: bool,
) -> Option<String> {
    if let Some(hit) = lands(resolved, pattern, &protected("KA_AGENT_GUARD_WRITE")) {
        return Some(format!(
            "protected: ka-agent's own files ({} is inside {})",
            resolved.display(),
            hit.display()
        ));
    }
    hard.then(|| hard_protects(resolved, pattern, cwd))
        .flatten()
}

/// The sensitive locations the assistant never reads or writes, in every
/// mode — the operator's own credentials and the host's password files.
/// `~` is the daemon's home (`Grants::home`) and the hook's own HOME (what
/// a `~` in the worker's shell expands to). A `[[grants.path]]` allow entry
/// covering a path lifts the rule; a `deny` entry adds to it.
fn sensitive_paths(g: &Grants) -> Vec<PathBuf> {
    const REL: &[&str] = &[
        ".ssh",
        ".gnupg",
        ".aws",
        ".kube",
        ".config/gh",
        ".config/gcloud",
        ".docker/config.json",
        ".netrc",
        ".git-credentials",
        ".npmrc",
        ".pgpass",
    ];
    let mut homes: Vec<PathBuf> = Vec::new();
    if let Some(h) = &g.home {
        homes.push(h.clone());
    }
    if let Some(h) = std::env::var_os("HOME").map(PathBuf::from)
        && !homes.contains(&h)
    {
        homes.push(h);
    }
    let mut out = Vec::new();
    for home in &homes {
        for rel in REL {
            out.push(home.join(rel));
        }
    }
    out.push(PathBuf::from("/etc/shadow"));
    out.push(PathBuf::from("/etc/sudoers"));
    out
}

/// The sensitive-location hit for a resolved path (or the pattern it may
/// expand to), unless a grant's allow dir covers it: a grant lifts the
/// built-in rule.
fn sensitive_hit(
    resolved: &Path,
    pattern: Option<&Path>,
    g: &Grants,
    sensitive: &[PathBuf],
) -> Option<PathBuf> {
    if inside(resolved, &g.allow).is_some() {
        return None;
    }
    lands(resolved, pattern, sensitive)
}

/// Why a path that lands in a sensitive location is denied.
fn sensitive_reason(resolved: &Path, hit: &Path) -> String {
    format!(
        "denied: {} is in a sensitive location ({}) — a [[grants.path]] allow entry covering it permits it",
        resolved.display(),
        hit.display()
    )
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

/// Path-shaped tokens of a bash command, conservatively tokenized on
/// whitespace: words that look like paths, `>`/`>>`/`2>` redirect
/// targets (glued or separate), and `path=` argument values. Trailing
/// shell punctuation is dropped so `touch /a/b;` still yields `/a/b`.
///
/// This is the coarse pass, as it always ran: quote-blind and structure-
/// blind, so an absolute or dot-spelled path is read wherever it appears.
/// The shell pass ([`crate::shell_scan`]) reads the rest.
fn coarse_path_tokens(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in command.split_whitespace() {
        let word = unquote(word);
        // redirect targets, glued (">file", "2>>file") or separate ("> file")
        let word = word
            .strip_prefix("2>>")
            .or_else(|| word.strip_prefix("2>"))
            .or_else(|| word.strip_prefix("1>>"))
            .or_else(|| word.strip_prefix("1>"))
            .or_else(|| word.strip_prefix("&>>"))
            .or_else(|| word.strip_prefix("&>"))
            .or_else(|| word.strip_prefix(">>"))
            .or_else(|| word.strip_prefix('>'))
            .unwrap_or(word);
        if word == ">" || word == ">>" {
            continue; // the target is its own word
        }
        let value = word.strip_prefix("path=").unwrap_or(word);
        let trimmed = value.trim_end_matches([';', ',', '&', '|']);
        if path_shaped(trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Where a coarse token is read: `~` through `HOME`; a relative one
/// against the tool's directory, and against the hook's own as it always
/// was.
fn coarse_spelled(token: &str, cwd: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    if let Some(rest) = token.strip_prefix("~/") {
        return home.map(|h| vec![h.join(rest)]).unwrap_or_default();
    }
    let path = PathBuf::from(token);
    if path.is_absolute() {
        vec![path]
    } else {
        vec![cwd.join(&path), path]
    }
}

/// Why a path that lands in `hit` is denied. A `cd` target names the
/// directory itself, so the reason says so.
fn deny_reason(hit: &Path, cd: bool) -> String {
    let what = if cd {
        "the command changes into it; "
    } else {
        ""
    };
    format!(
        "denied by grant for {} — {what}remove or change the [[grants.path]] entry to allow it",
        hit.display()
    )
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
/// it, against the bash checks. Two passes: the coarse one reads absolute
/// and dot-spelled paths wherever they appear in the raw text, as it
/// always has; the shell one reads the rest the way bash spells them.
fn bash_guard(command: &str, cwd: &Path, g: &Grants) -> std::process::ExitCode {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let sensitive = sensitive_paths(g);
    // A `~name` the shell expands through the passwd database: the scan
    // cannot know whose home it is, so the command is refused rather than
    // guessed at.
    if let Some(spelling) = unreadable_path(command, cwd, home.as_deref()) {
        eprintln!("{spelling}: a ~user path cannot be checked — write the full path");
        return std::process::ExitCode::from(2);
    }
    for token in coarse_path_tokens(command) {
        for path in coarse_spelled(&token, cwd, home.as_deref()) {
            let resolved = resolve(&path);
            // Self-protection always holds, whatever the grants.
            if let Some(reason) = bash_protects(&resolved, None, cwd, g.hard) {
                eprintln!("{reason}");
                return std::process::ExitCode::from(2);
            }
            if !g.full
                && let Some(hit) = inside(&resolved, &g.deny)
            {
                eprintln!("{}", deny_reason(&hit, false));
                return std::process::ExitCode::from(2);
            }
            if let Some(hit) = sensitive_hit(&resolved, None, g, &sensitive) {
                eprintln!("{}", sensitive_reason(&resolved, &hit));
                return std::process::ExitCode::from(2);
            }
        }
    }
    for item in bash_paths(command, cwd, home.as_deref()) {
        let resolved = resolve(&item.path);
        let pattern = item.pattern.then_some(item.path.as_path());
        if let Some(reason) = bash_protects(&resolved, pattern, cwd, g.hard) {
            eprintln!("{reason}");
            return std::process::ExitCode::from(2);
        }
        if !g.full
            && let Some(hit) = lands(&resolved, pattern, &g.deny)
        {
            eprintln!("{}", deny_reason(&hit, item.cd));
            return std::process::ExitCode::from(2);
        }
        if let Some(hit) = sensitive_hit(&resolved, pattern, g, &sensitive) {
            eprintln!("{}", sensitive_reason(&resolved, &hit));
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
        // The hand runs the command in `args.cwd` when the call names one:
        // that is a `cd` ahead of it, read like any other — followed for
        // every relative path, and refused by itself when it goes where
        // the grants refuse.
        let command = match args["cwd"].as_str().map(str::trim) {
            Some(dir) if !dir.is_empty() && dir != "." => {
                format!("cd {} && {command}", shell_quote(dir))
            }
            _ => command.to_string(),
        };
        return bash_guard(&command, &cwd, &g);
    }
    let targets = targets(tool, &args, &cwd);
    if targets.is_empty() {
        return std::process::ExitCode::SUCCESS;
    }
    let list = match tool {
        "write" | "edit" => protected("KA_AGENT_GUARD_WRITE"),
        "read" | "grep" | "code_map" => protected("KA_AGENT_GUARD_READ"),
        _ => return std::process::ExitCode::SUCCESS,
    };
    // One file outside every rule is enough to refuse the whole call: a
    // batch is one write, and a patch that touches ka-agent's own memory
    // beside a granted file is not a granted patch.
    let mut all_granted = true;
    let sensitive = sensitive_paths(&g);
    for target in &targets {
        let resolved = resolve(target);
        if let Some(hit) = inside(&resolved, &list) {
            eprintln!(
                "protected: ka-agent's own files ({} is inside {})",
                resolved.display(),
                hit.display()
            );
            return std::process::ExitCode::from(2);
        }
        if let Some(hit) = sensitive_hit(&resolved, None, &g, &sensitive) {
            eprintln!("{}", sensitive_reason(&resolved, &hit));
            return std::process::ExitCode::from(2);
        }
        // Self-protection holds whatever the grants, and reads never ask:
        // in allow mode (or `grants.full`) no gate stands before the data
        // root, so the whole root is protected, exactly like for bash.
        if g.hard
            && let Some(reason) = hard_protects(&resolved, None, &cwd)
        {
            eprintln!("{reason}");
            return std::process::ExitCode::from(2);
        }
        if !g.full
            && let Some(hit) = inside(&resolved, &g.deny)
        {
            eprintln!("{}", deny_reason(&hit, false));
            return std::process::ExitCode::from(2);
        }
        all_granted &= inside(&resolved, &g.allow).is_some();
    }
    // A granted dir pre-approves the write/edit call (the hook's allow
    // only downgrades an ask: engine deny rules still refuse). This is
    // the mechanism for N allow dirs — no first-rule-per-tool quirk, and
    // every file of the call has to be in one.
    if matches!(tool, "write" | "edit") && (g.full || all_granted) {
        println!("{{\"decision\":\"allow\"}}");
    }
    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    /// The coarse tokens of a command that land in `dirs`, read against
    /// the workspace.
    fn coarse(command: &str, dirs: &[PathBuf]) -> Vec<PathBuf> {
        let home = std::env::temp_dir().join(format!("ka-guard-home-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let hits = coarse_path_tokens(command)
            .into_iter()
            .flat_map(|t| coarse_spelled(&t, Path::new("/ws"), Some(&home)))
            .filter(|p| inside(p, dirs).is_some())
            .collect::<Vec<_>>();
        let _ = std::fs::remove_dir_all(&home);
        hits
    }

    #[test]
    fn the_sensitive_locations_are_denied_in_every_mode_unless_a_grant_lifts_them() {
        let home = PathBuf::from("/home/op");
        let ws = Path::new("/ws");
        let g = Grants {
            home: Some(home.clone()),
            ..Default::default()
        };
        let list = sensitive_paths(&g);
        for p in [
            home.join(".ssh/id_rsa"),
            home.join(".aws/credentials"),
            home.join(".config/gcloud/credentials.db"),
            home.join(".git-credentials"),
            home.join(".pgpass"),
            PathBuf::from("/etc/shadow"),
            PathBuf::from("/etc/sudoers"),
        ] {
            let resolved = resolve(&p);
            assert!(
                sensitive_hit(&resolved, None, &g, &list).is_some(),
                "{}",
                p.display()
            );
            assert_eq!(
                bash_guard(&format!("cat {}", p.display()), ws, &g),
                std::process::ExitCode::from(2),
                "{}",
                p.display()
            );
        }
        // `.env` in the workspace is not on the list (the decision: builtin, no .env)
        assert!(sensitive_hit(Path::new("/ws/.env"), None, &g, &list).is_none());
        assert_eq!(
            bash_guard("cat .env", ws, &g),
            std::process::ExitCode::SUCCESS
        );
        // a piped read and a write are refused like a plain one
        assert_eq!(
            bash_guard("cat /etc/shadow | head -1", ws, &g),
            std::process::ExitCode::from(2)
        );
        assert_eq!(
            bash_guard("echo x >> /etc/sudoers", ws, &g),
            std::process::ExitCode::from(2)
        );
        assert_eq!(
            bash_guard("cd /etc && cat ./shadow", ws, &g),
            std::process::ExitCode::from(2)
        );
        // `full` (the operator's own posture) does not lift it...
        let full = Grants {
            full: true,
            hard: true,
            home: Some(home.clone()),
            ..Default::default()
        };
        let list = sensitive_paths(&full);
        assert!(sensitive_hit(&resolve(&home.join(".ssh/id_rsa")), None, &full, &list).is_some());
        assert_eq!(
            bash_guard(&format!("cat {}/.ssh/id_rsa", home.display()), ws, &full),
            std::process::ExitCode::from(2)
        );
        // ...an allow grant covering the path does
        let lifted = Grants {
            full: true,
            allow: vec![home.join(".ssh")],
            home: Some(home.clone()),
            ..Default::default()
        };
        let list = sensitive_paths(&lifted);
        assert!(sensitive_hit(&resolve(&home.join(".ssh/id_rsa")), None, &lifted, &list).is_none());
        // a glob over the dir is refused by what it may expand to
        let sudo = sensitive_paths(&g);
        assert!(sensitive_hit(Path::new("/etc"), Some(Path::new("/etc/*")), &g, &sudo).is_some());
    }

    #[test]
    fn a_cwd_argument_is_quoted_as_the_word_it_is() {
        assert_eq!(shell_quote("/ws/a b"), "'/ws/a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn an_edit_is_read_through_every_file_it_names() {
        let cwd = Path::new("/ws");
        // a batch, by `path` and by the engine's `file_path` alias
        let batch = serde_json::json!({"edits": [
            {"path": "src/a.rs", "old": "x", "new": "y"},
            {"file_path": "notes/b.md", "old": "x", "new": "y"}
        ]});
        assert_eq!(
            targets("edit", &batch, cwd),
            vec![
                PathBuf::from("/ws/src/a.rs"),
                PathBuf::from("/ws/notes/b.md")
            ]
        );
        // a patch: the files its headers name
        let patch = serde_json::json!({"patch": "--- a/one.txt\n+++ b/one.txt\n@@ -1 +1 @@\n-x\n+y\n--- /abs/two.txt\n+++ /abs/two.txt\n@@ -1 +1 @@\n-x\n+y\n"});
        let mut from_patch = targets("edit", &patch, cwd);
        from_patch.sort();
        from_patch.dedup();
        assert_eq!(
            from_patch,
            vec![PathBuf::from("/abs/two.txt"), PathBuf::from("/ws/one.txt")]
        );
        // one file, and the other tools' one path
        assert_eq!(
            targets(
                "edit",
                &serde_json::json!({"path": "one.md", "old": "x", "new": "y"}),
                cwd
            ),
            vec![PathBuf::from("/ws/one.md")]
        );
        assert_eq!(
            targets(
                "write",
                &serde_json::json!({"path": "out.txt", "content": "x"}),
                cwd
            ),
            vec![PathBuf::from("/ws/out.txt")]
        );
        assert_eq!(
            targets("grep", &serde_json::json!({"pattern": "x"}), cwd),
            vec![PathBuf::from("/ws")]
        );
        // a call that names no file is no file call for the guard
        assert!(targets("edit", &serde_json::json!({"old": "x", "new": "y"}), cwd).is_empty());
    }

    #[test]
    fn the_coarse_pass_reads_absolute_paths_wherever_they_appear() {
        let deny = [PathBuf::from("/abs/deny")];
        // quoted scripts and messages, a heredoc body, a comment: as it always has
        for command in [
            "cat /abs/deny/plan.txt",
            "bash -c \"cat /abs/deny/plan.txt\"",
            "sh -c 'cat /abs/deny/plan.txt'",
            "echo \"see /abs/deny/plan.txt\"",
            "cat <<'EOF'\nsee /abs/deny/plan.txt\nEOF",
            "# see /abs/deny/plan.txt",
            "echo x > /abs/deny/out.txt 2>>/abs/deny/err.txt",
            "tool path=/abs/deny/app.conf",
        ] {
            assert!(!coarse(command, &deny).is_empty(), "{command}");
        }
        // a relative name the coarse pass never read
        assert!(coarse("cat secret/plan.txt", &[PathBuf::from("/ws/secret")]).is_empty());
        // the tokens, as the base wrote them
        assert_eq!(
            coarse_path_tokens("echo x > '/tmp/a b' 2>>/tmp/c; https://h/a/b"),
            ["/tmp/c"] // the quoted name with a space splits: the shell pass reads it
        );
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

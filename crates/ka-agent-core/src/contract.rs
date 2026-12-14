//! Task contracts: what a scheduled task's turns may do. A contract is the
//! restricting half of ka's task contract — the paths a turn may write,
//! the paths it never writes, and the tools that always need a person —
//! and ka's engine enforces it for as long as the task's turn runs:
//! evaluated before every allow rule and before the session's mode, so a
//! contracted turn stays inside its bounds whatever else would waive the
//! ask. It travels with the task (its payload JSON) and, when a fire has
//! to wait in the queue, with the queued message.

use serde::{Deserialize, Serialize};

/// The one line a path-bounded contract needs when it leaves the shell
/// open: the engine checks `write` and `edit` targets, never what a shell
/// command touches.
pub const SHELL_HINT: &str =
    "shell commands are not path-checked — add --confirm bash to gate them";

/// A contract is read by the model on every turn and by people on cards
/// and in listings: these keep it that size.
pub const MAX_OUTCOME_CHARS: usize = 400;
pub const MAX_CLAUSE_ENTRIES: usize = 32;
pub const MAX_PATTERN_CHARS: usize = 200;

/// What a task's turns may do.
///
/// ka's contract also has `verify` (a shell command the engine runs
/// unattended and ungated after an edit) and `max_diff_lines` (counted
/// over a whole strand, so a turn late in a long session would find the
/// budget already spent). Neither is taken here: a task can be created
/// through chat, the web panel and the model's own `cron_manage`, and
/// neither field means the same thing on a shared session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskContract {
    /// What the task is for, one line: shown to the model with every turn.
    pub outcome: String,
    /// Glob patterns relative to the workspace (`src/**`, `Cargo.toml`).
    /// A write to anything else asks; a trigger fire, where nobody can
    /// answer, is denied. Paths outside the workspace never match.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_paths: Vec<String>,
    /// Glob patterns a turn never writes, in any mode, whatever a person
    /// would answer. Forbidden wins over allowed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forbidden_paths: Vec<String>,
    /// Tool names or globs (`bash`, `github__*`, `bash:git push*`) that
    /// always ask a person under this contract — allow rules and "for
    /// this session" do not answer them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub require_human_approval: Vec<String>,
}

impl TaskContract {
    /// A contract from its clauses: entries trimmed, empties dropped,
    /// repeats collapsed, everything checked. `Err` is the reason to show
    /// the operator.
    pub fn new(
        outcome: impl Into<String>,
        allowed_paths: &[String],
        forbidden_paths: &[String],
        require_human_approval: &[String],
    ) -> Result<Self, String> {
        let contract = Self {
            outcome: outcome.into(),
            allowed_paths: tidy(allowed_paths),
            forbidden_paths: tidy(forbidden_paths),
            require_human_approval: tidy(require_human_approval),
        };
        contract.validate_clauses()?;
        Ok(contract)
    }

    /// Fill an empty outcome from the task's own prompt: the prompt is
    /// what the task is for.
    pub fn default_outcome(&mut self, prompt: &str) {
        if self.outcome.trim().is_empty() {
            self.outcome = prompt.trim().to_string();
        }
    }

    /// A contract ready to store: its outcome from the task's own text
    /// when `--outcome` was absent, then everything checked.
    pub fn finished(mut self, prompt: &str) -> Result<Self, String> {
        self.default_outcome(prompt);
        self.validate()?;
        Ok(self)
    }

    /// Whether `require_human_approval` makes `tool` ask — read the way
    /// ka reads the list: `tool_glob`, or `tool_glob:arg_glob`.
    pub fn confirms(&self, tool: &str) -> bool {
        self.require_human_approval.iter().any(|entry| {
            let (tool_glob, _) = entry.split_once(':').unwrap_or((entry, ""));
            glob_match(tool_glob.trim(), tool)
        })
    }

    /// Whether the contract bounds paths and still leaves the shell open.
    pub fn leaves_shell_open(&self) -> bool {
        (!self.allowed_paths.is_empty() || !self.forbidden_paths.is_empty())
            && !self.confirms("bash")
    }

    /// What a creation reply says about a stored contract: the summary,
    /// and the shell hint when the contract needs it.
    pub fn note(&self) -> String {
        let mut note = format!("contract: {}", self.summary());
        if self.leaves_shell_open() {
            note.push('\n');
            note.push_str(SHELL_HINT);
        }
        note
    }

    /// The engine's question prefix for every ask and refusal a contract
    /// raises (`CONTRACT — path … is outside task contract …`).
    pub const ASK_PREFIX: &'static str = "CONTRACT — ";

    /// Whether an engine question was raised by a contract.
    pub fn is_contract_ask(question: &str) -> bool {
        question.trim_start().starts_with(Self::ASK_PREFIX)
    }

    /// Why `always` and "allow for this session" refuse a contract ask:
    /// a grant that answered it would be the waiver the contract exists
    /// to prevent.
    pub const NOT_A_GRANT: &'static str = "a task-contract ask is decided one call at a time — \
                                          allow or deny it; no rule and no session-allow answers \
                                          it";

    /// The clauses in one line, as listings and notes show them
    /// (`allow src/** · forbid .env* · confirm bash`). The outcome is not
    /// repeated: it is the task's own text.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.allowed_paths.is_empty() {
            parts.push(format!("allow {}", self.allowed_paths.join(", ")));
        }
        if !self.forbidden_paths.is_empty() {
            parts.push(format!("forbid {}", self.forbidden_paths.join(", ")));
        }
        if !self.require_human_approval.is_empty() {
            parts.push(format!(
                "confirm {}",
                self.require_human_approval.join(", ")
            ));
        }
        parts.join(" · ")
    }

    /// Everything a contract must hold, checked before it is stored and
    /// again before a turn runs under it.
    pub fn validate(&self) -> Result<(), String> {
        let outcome = self.outcome.trim();
        if outcome.is_empty() {
            return Err("a contract needs an outcome: what the task is for, in one line".into());
        }
        if outcome.chars().count() > MAX_OUTCOME_CHARS {
            return Err(format!(
                "the outcome is too long — {MAX_OUTCOME_CHARS} characters at most"
            ));
        }
        self.validate_clauses()
    }

    /// The clauses on their own — what [`Self::new`] checks. The outcome
    /// may still be empty here: a task fills it from its own text.
    fn validate_clauses(&self) -> Result<(), String> {
        for (what, patterns, relative) in [
            ("--allow", &self.allowed_paths, true),
            ("--forbid", &self.forbidden_paths, false),
        ] {
            if patterns.len() > MAX_CLAUSE_ENTRIES {
                return Err(format!("{what}: {MAX_CLAUSE_ENTRIES} patterns at most"));
            }
            for pattern in patterns {
                validate_pattern(pattern, relative)
                    .map_err(|e| format!("{what} {pattern:?}: {e}"))?;
            }
        }
        if self.require_human_approval.len() > MAX_CLAUSE_ENTRIES {
            return Err(format!("--confirm: {MAX_CLAUSE_ENTRIES} tools at most"));
        }
        for tool in &self.require_human_approval {
            if tool.chars().count() > MAX_PATTERN_CHARS {
                return Err(format!(
                    "--confirm {tool:?}: {MAX_PATTERN_CHARS} characters at most"
                ));
            }
            if tool.split_once(':').is_some_and(|(_, arg)| arg.is_empty()) {
                return Err(format!(
                    "--confirm {tool:?}: a tool and an argument glob around the `:` \
                     (`bash:git push*`), or just the tool"
                ));
            }
        }
        if self.allowed_paths.is_empty()
            && self.forbidden_paths.is_empty()
            && self.require_human_approval.is_empty()
        {
            return Err(
                "a contract needs at least one clause: --allow, --forbid or --confirm".into(),
            );
        }
        Ok(())
    }
}

/// A contract written as the flags of [`split_contract_argv`], in one
/// line — the web form's field, an admin op's argument. A value with
/// spaces goes in double quotes (`--outcome "update the changelog"`).
/// `Ok(None)` for an empty line. The outcome may still be empty: the
/// task's own text fills it in ([`TaskContract::default_outcome`]).
pub fn contract_from_flags(text: &str) -> Result<Option<TaskContract>, String> {
    let split = split_contract_argv(&shell_words(text)?)?;
    if !split.words.is_empty() {
        return Err(format!(
            "a contract is its flags only (--allow <glob> · --forbid <glob> · --confirm <tool> \
             · --outcome <text>) — not understood: {}",
            split.words.join(" ")
        ));
    }
    Ok(split.contract)
}

/// One line into words: whitespace-separated, `"…"` keeps its spaces and
/// a backslash escapes the quote inside it.
fn shell_words(text: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if quoted && chars.peek().is_some_and(|next| *next == '"') => {
                word.push('"');
                chars.next();
            }
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            c => {
                word.push(c);
                started = true;
            }
        }
    }
    if quoted {
        return Err("a double quote is left open".into());
    }
    if started {
        words.push(word);
    }
    Ok(words)
}

/// A creation reply, then what it says about the contract the task was
/// made under — nothing when there is none.
pub fn reply_with_contract(reply: impl AsRef<str>, contract: Option<&TaskContract>) -> String {
    match contract {
        None => reply.as_ref().to_string(),
        Some(contract) => format!("{}\n{}", reply.as_ref(), contract.note()),
    }
}

/// `*` and `?` over one name: ka's own `glob_match` (which the core
/// crate cannot reach), so `confirms` reads a tool glob as the engine
/// will.
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star: Option<usize> = None;
    let mut star_t = 0;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            star_t = t;
            p += 1;
        } else if let Some(at) = star {
            p = at + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// Entries as stored: trimmed, `/` separators, empties dropped, repeats
/// collapsed in first-seen order.
fn tidy(entries: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in entries {
        let entry = raw.trim().replace('\\', "/");
        if !entry.is_empty() && !out.contains(&entry) {
            out.push(entry);
        }
    }
    out
}

fn validate_pattern(pattern: &str, relative: bool) -> Result<(), String> {
    if pattern.chars().count() > MAX_PATTERN_CHARS {
        return Err(format!("{MAX_PATTERN_CHARS} characters at most"));
    }
    if pattern.chars().any(char::is_control) {
        return Err("a pattern is one line".into());
    }
    if pattern.starts_with('~') {
        return Err("a pattern names a workspace path, not a home directory".into());
    }
    if pattern.split('/').any(|seg| seg == "..") {
        return Err("a pattern is relative to the workspace: no `..`".into());
    }
    if relative && pattern.starts_with('/') {
        return Err(
            "an allowed pattern is relative to the workspace — outside paths never match, so \
             they need no pattern of their own"
                .into(),
        );
    }
    Ok(())
}

/// What [`split_contract_argv`] gives back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitContract {
    /// The words with the contract flags and their values removed.
    pub words: Vec<String>,
    /// `None` when the words carried no contract flag.
    pub contract: Option<TaskContract>,
}

/// Take the contract flags out of a task command's words — the one syntax
/// for every surface that creates a task (CLI, chat, the web form, the
/// model's `cron_manage`):
///
/// ```text
/// --allow <glob>     a path the turn may write (repeatable)
/// --forbid <glob>    a path it never writes (repeatable)
/// --confirm <tool>   a tool that always asks (repeatable)
/// --outcome <text>   what the task is for; defaults to the task's text
/// ```
///
/// The flags may sit anywhere before `--`, `--if` or the first word that
/// is not a flag: everything from `--` or `--if` on belongs to the task
/// (a watcher's command, a cron's gate) and is kept as it is.
pub fn split_contract_argv(words: &[String]) -> Result<SplitContract, String> {
    let usage = "contract flags: --allow <glob> · --forbid <glob> · --confirm <tool> · \
                 --outcome <text>";
    let mut rest = Vec::with_capacity(words.len());
    let mut allowed = Vec::new();
    let mut forbid = Vec::new();
    let mut confirm = Vec::new();
    let mut outcome = String::new();
    let mut seen = false;
    let mut i = 0;
    while i < words.len() {
        let word = words[i].as_str();
        // The task's own tail: a watcher's command, a cron's gate.
        if word == "--" || word == "--if" {
            rest.extend_from_slice(&words[i..]);
            break;
        }
        let clause = match word {
            "--allow" => &mut allowed,
            "--forbid" => &mut forbid,
            "--confirm" => &mut confirm,
            "--outcome" => {
                if !outcome.is_empty() {
                    return Err(format!("give `--outcome` once — {usage}"));
                }
                let Some(value) = words.get(i + 1) else {
                    return Err(format!("`--outcome` needs a text — {usage}"));
                };
                outcome = value.trim().to_string();
                seen = true;
                i += 2;
                continue;
            }
            _ => {
                rest.push(words[i].clone());
                i += 1;
                continue;
            }
        };
        let Some(value) = words.get(i + 1) else {
            return Err(format!("`{word}` needs a value — {usage}"));
        };
        let value = value.trim();
        if value.is_empty() {
            return Err(format!("`{word}` needs a value — {usage}"));
        }
        clause.push(value.to_string());
        seen = true;
        i += 2;
    }
    if !seen {
        return Ok(SplitContract {
            words: rest,
            contract: None,
        });
    }
    let contract = TaskContract::new(outcome, &allowed, &forbid, &confirm)?;
    Ok(SplitContract {
        words: rest,
        contract: Some(contract),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn words(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_flag_is_no_contract() {
        let split = split_contract_argv(&words(&["every", "1d", "hi", "--if", "true"])).unwrap();
        assert_eq!(split.words, words(&["every", "1d", "hi", "--if", "true"]));
        assert!(split.contract.is_none());
    }

    #[test]
    fn flags_come_out_wherever_they_sit() {
        let split = split_contract_argv(&words(&[
            "every",
            "1d",
            "--allow",
            "CHANGELOG.md",
            "update",
            "--confirm",
            "bash:git push*",
            "the changelog",
            "--forbid",
            ".env*",
        ]))
        .unwrap();
        assert_eq!(
            split.words,
            words(&["every", "1d", "update", "the changelog"])
        );
        let c = split.contract.unwrap();
        assert_eq!(c.allowed_paths, ["CHANGELOG.md"]);
        assert_eq!(c.forbidden_paths, [".env*"]);
        assert_eq!(c.require_human_approval, ["bash:git push*"]);
        assert!(c.outcome.is_empty(), "the task's text fills it in");
        assert_eq!(
            c.summary(),
            "allow CHANGELOG.md · forbid .env* · confirm bash:git push*"
        );
    }

    #[test]
    fn the_task_tail_is_left_alone() {
        // A watcher's command and a cron's gate keep every word.
        for tail in [
            &["--", "systemctl", "status", "build"][..],
            &["--if", "git", "diff", "--quiet"][..],
        ] {
            let mut all = words(&["every", "5m", "--allow", "out.log"]);
            all.extend(words(tail));
            let mut expected = words(&["every", "5m"]);
            expected.extend(words(tail));
            let split = split_contract_argv(&all).unwrap();
            assert_eq!(split.words, expected);
        }
    }

    #[test]
    fn a_bad_contract_says_why() {
        let cases: [(&[&str], &str); 8] = [
            (&["--allow"], "`--allow` needs a value"),
            (&["--allow", "   "], "`--allow` needs a value"),
            (
                &["--allow", "/etc/**"],
                "an allowed pattern is relative to the workspace",
            ),
            (&["--forbid", "../x"], "no `..`"),
            (&["--allow", "~/*.ssh"], "not a home directory"),
            (
                &["--allow", "a", "--outcome", "one", "--outcome", "two"],
                "give `--outcome` once",
            ),
            (&["--outcome", "only text"], "needs at least one clause"),
            (&["--confirm", "bash:"], "a tool and an argument glob"),
        ];
        for (input, want) in cases {
            let err = split_contract_argv(&words(input)).unwrap_err();
            assert!(err.contains(want), "{input:?}: {err}");
        }
        // A forbidden path may sit outside the workspace, by its absolute path.
        assert!(
            split_contract_argv(&words(&["--forbid", "/etc/**"])).is_ok(),
            "outside paths can be forbidden absolutely"
        );
    }

    #[test]
    fn entries_are_tidied_and_the_outcome_defaults() {
        let mut c = TaskContract::new(
            "  ",
            &[
                " a.rs ".to_string(),
                "a.rs".into(),
                "src\\lib.rs".to_string(),
            ],
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(c.allowed_paths, ["a.rs", "src/lib.rs"]);
        c.default_outcome("  update the changelog \n");
        assert_eq!(c.outcome, "update the changelog");
        // Stored payloads never carry the empty clauses.
        let json = serde_json::to_string(&c).unwrap();
        assert_eq!(
            json,
            r#"{"outcome":"update the changelog","allowed_paths":["a.rs","src/lib.rs"]}"#
        );
    }

    #[test]
    fn an_old_style_or_foreign_contract_does_not_load() {
        // ka's own contract fields are refused by name, never ignored.
        let err = serde_json::from_str::<TaskContract>(r#"{"outcome":"x","verify":"cargo test"}"#)
            .unwrap_err();
        assert!(err.to_string().contains("verify"), "{err}");
        let bare: TaskContract = serde_json::from_str(r#"{"outcome":"x"}"#).unwrap();
        assert!(
            bare.validate().is_err(),
            "a contract with no clause confines nothing"
        );
    }

    #[test]
    fn a_reply_names_the_contract_and_says_when_the_shell_stays_open() {
        let paths_only = TaskContract::new("", &["CHANGELOG.md".to_string()], &[], &[])
            .unwrap()
            .finished("update the changelog")
            .unwrap();
        assert_eq!(paths_only.outcome, "update the changelog");
        assert!(paths_only.leaves_shell_open());
        assert_eq!(
            paths_only.note(),
            "contract: allow CHANGELOG.md\nshell commands are not path-checked — add --confirm \
             bash to gate them"
        );
        // Read as ka reads the list: by name, by argument glob, by tool glob.
        for confirm in ["bash", "bash:git push*", "b*", "*"] {
            let bound =
                TaskContract::new("x", &["a".to_string()], &[], &[confirm.to_string()]).unwrap();
            assert!(bound.confirms("bash"), "{confirm}");
            assert!(!bound.leaves_shell_open(), "{confirm}");
        }
        let narrow = TaskContract::new("x", &[], &[], &["bash:git push*".to_string()]).unwrap();
        assert!(!narrow.confirms("edit"));
        // A contract that bounds no path needs no hint.
        let confirm_only = TaskContract::new("x", &[], &[], &["bash".to_string()]).unwrap();
        assert!(!confirm_only.leaves_shell_open());
        assert_eq!(confirm_only.note(), "contract: confirm bash");
        assert_eq!(
            reply_with_contract("made", Some(&confirm_only)),
            "made\ncontract: confirm bash"
        );
        assert_eq!(reply_with_contract("made", None), "made");
    }

    #[test]
    fn a_contract_in_flags_from_one_line() {
        let c = contract_from_flags(
            "--allow CHANGELOG.md --allow docs/** --confirm bash --outcome \"keep it short\"",
        )
        .unwrap()
        .unwrap();
        assert_eq!(c.allowed_paths, ["CHANGELOG.md", "docs/**"]);
        assert_eq!(c.require_human_approval, ["bash"]);
        assert_eq!(c.outcome, "keep it short");
        assert!(contract_from_flags("  ").unwrap().is_none());
        for (line, want) in [
            ("--allow a and stray words", "flags only"),
            ("--allow", "`--allow` needs a value"),
            ("--allow \"open", "left open"),
        ] {
            let err = contract_from_flags(line).unwrap_err();
            assert!(err.contains(want), "{line:?}: {err}");
        }
    }

    #[test]
    fn a_contract_ask_is_known_by_its_prefix() {
        assert!(TaskContract::is_contract_ask(
            "CONTRACT — path `x` is outside task contract allowed_paths [a]. Proceed anyway?"
        ));
        assert!(!TaskContract::is_contract_ask("run `rm -rf /`?"));
        assert!(!TaskContract::is_contract_ask(
            "the CONTRACT — word inside a question"
        ));
    }
}

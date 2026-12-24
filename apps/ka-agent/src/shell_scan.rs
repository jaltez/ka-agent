//! The shell side of the bash scan: the paths a command names, read the
//! way bash spells them.
//!
//! A lexer turns the command into words and operators: quotes group
//! (`$'…'` decodes its escapes), a comment and a heredoc body are data,
//! `\<newline>` continues a line, and
//! `$(…)`, backticks and the script handed to a shell are commands of
//! their own. The scanner walks the result with the directory in effect —
//! a `cd` is followed; a subshell, a pipeline segment and a background job
//! keep theirs — and with what each word is: a redirect target, the value
//! of a directory flag, a `cd` target, an assignment, an option glued to
//! its value, or an argument. A path is read wherever the shell spells
//! it: absolute, `~`- or dot-relative, or a bare name with a directory in
//! it, globs and braces included (a pattern is matched against the
//! lists). A quoted glob is a pattern for the program, not a path the
//! shell spells.
//!
//! Beyond the words themselves, the scan reads what the command spells
//! into them: an array's elements one by one (negative and arithmetic
//! indices included), the fields an unquoted expansion splits into, and
//! the lines a `read` takes from text the command itself wrote — a
//! here-string, a heredoc, an `echo`'s or `yes`'s output, behind `tee`,
//! `cat` or `head` — with the compound that reads them read again for
//! every line, and what its body assigns standing after it, as in bash: a
//! `while` leaves its read empty at the end of the input unless its body
//! broke, a `for` keeps the line of its last iteration. A bare name that
//! is a directory (`rm -rf secret`) is read for the programs whose
//! operands are directories.
//!
//! One directory a command never names is read by convention, the package
//! managers': `npm install` writes the `node_modules` beside the nearest
//! `package.json` up from where it stands, so that directory is named for
//! the subcommands of `npm`, `pnpm`, `yarn` and `bun` that put, move or
//! remove packages there — behind `sudo` or `env`, after a `cd` — and the
//! directory the command moves the install to is read in its place
//! (`--prefix`, `-C`, `--cwd`, `--dir`; `--modules-folder` and
//! `--modules-dir` name their own). A global install (`-g`, `yarn global
//! add`) lands in the manager's own directory — for npm, the prefix the
//! command gave — and `--dry-run` and a lockfile-only run write nothing:
//! none of them names that directory. Everything else of theirs is read
//! like any word.
//!
//! What stays out of reach, by design: a path a program derives without
//! naming it (`cd $X` for a `$X` never assigned,
//! `python3 -c "open(…)"`), what a file or a filter other than a line
//! count hands a `read`, a command that walks the whole workspace
//! without naming what it meets (`tar -cf x .`, `grep -r x .`), and the
//! other `node_modules` a workspace install writes (`npm install -w a
//! -w b`). Read the other way, a `while` whose body breaks is taken to
//! stop at its first line: a `break` behind a condition may stop at any.
//! The sandbox is the hard boundary; this scan is the guard in front of
//! it.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ka_agent_core::fs::{inside, lexical, resolve};

/// A path a command names, spelled against the directory in effect where
/// it appears.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BashPath {
    pub(crate) path: PathBuf,
    /// A `cd` target: the directory itself is what lands in a denied dir.
    pub(crate) cd: bool,
    /// The spelling carries glob characters: what it may expand to is
    /// matched against the lists.
    pub(crate) pattern: bool,
}

fn scanner(home: Option<&Path>) -> Scan {
    Scan {
        home: home.map(PathBuf::from),
        out: Vec::new(),
        vars: HashMap::new(),
        aliases: Vec::new(),
        depth: 0,
        deferred: HashMap::new(),
        deferred_reads: HashMap::new(),
        active: Vec::new(),
        namerefs: HashMap::new(),
        written: HashMap::new(),
        exported: HashSet::new(),
        left_oldpwd: None,
        left_pushed: Vec::new(),
        unreadable: None,
    }
}

/// The paths a bash command names.
pub(crate) fn bash_paths(command: &str, cwd: &Path, home: Option<&Path>) -> Vec<BashPath> {
    let mut scan = scanner(home);
    scan.command(command, cwd.to_path_buf());
    let mut seen = std::collections::HashSet::new();
    scan.out
        .retain(|p| seen.insert((p.path.clone(), p.cd, p.pattern)));
    scan.out
}

/// The first path spelling the scan cannot read: a `~name` the shell
/// would expand through the passwd database, not `$HOME`, so the scan
/// cannot know the directory it names. `None` when there is none.
pub(crate) fn unreadable_path(command: &str, cwd: &Path, home: Option<&Path>) -> Option<String> {
    let mut scan = scanner(home);
    scan.command(command, cwd.to_path_buf());
    scan.unreadable
}

/// The entry of `dirs` a spelled path lands in — or, for a pattern, the
/// one it may expand into.
pub(crate) fn lands(resolved: &Path, pattern: Option<&Path>, dirs: &[PathBuf]) -> Option<PathBuf> {
    match pattern {
        Some(pattern) => pattern_hits(pattern, dirs),
        None => inside(resolved, dirs),
    }
}

/// The entry of `dirs` a glob may expand into: its fixed part is resolved,
/// and the rest is matched component by component against each entry, in
/// either direction — `secret/*` reaches into `secret`, `sec?et/x` is
/// inside it, `s*/x` may be.
fn pattern_hits(pattern: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
    let spelled: Vec<_> = pattern
        .components()
        .map(|c| c.as_os_str().to_os_string())
        .collect();
    let Some(first) = spelled.iter().position(|c| has_glob(&c.to_string_lossy())) else {
        return inside(&resolve(pattern), dirs);
    };
    let base = resolve(&PathBuf::from_iter(&spelled[..first]));
    let tail = &spelled[first..];
    // a pattern reaches an entry when it matches the entry's components
    // from its fixed base on, goes on below it, or skips any depth (`**`)
    dirs.iter().find_map(|dir| {
        let dir = resolve(dir);
        if inside(&base, std::slice::from_ref(&dir)).is_some() {
            return Some(dir);
        }
        let rest: Vec<OsString> = dir
            .strip_prefix(&base)
            .ok()?
            .components()
            .map(|c| c.as_os_str().to_os_string())
            .collect();
        reaches(tail, &rest).then_some(dir)
    })
}

/// Whether a glob's components, read against an entry's, match them all,
/// go on below the entry, or skip any depth with `**`.
fn reaches(pattern: &[OsString], entry: &[OsString]) -> bool {
    match (pattern.first(), entry.first()) {
        (None, _) | (Some(_), None) => true,
        (Some(p), Some(_)) if p == "**" => {
            reaches(&pattern[1..], entry) || reaches(pattern, &entry[1..])
        }
        (Some(p), Some(c)) => {
            glob_match(p.as_encoded_bytes(), c.as_encoded_bytes())
                && reaches(&pattern[1..], &entry[1..])
        }
    }
}

// ---------------------------------------------------------------- lexer

/// A piece of a word.
#[derive(Debug, Clone, PartialEq)]
enum Part {
    /// Literal text; `quoted` tells whether the shell leaves glob
    /// characters alone in it (quotes and escapes do).
    Text { text: String, quoted: bool },
    /// A command substitution (`$(…)` or backticks): commands of their own.
    Script(String),
}

#[derive(Debug, Clone, PartialEq)]
struct Word {
    parts: Vec<Part>,
    /// The word begins with unquoted, unescaped text (an assignment, an
    /// option…).
    bare_start: bool,
}

impl Word {
    fn text(&self) -> String {
        let mut out = String::new();
        for part in &self.parts {
            if let Part::Text { text, .. } = part {
                out.push_str(text);
            }
        }
        out
    }

    /// Every glob character of the word comes from quotes or escapes: the
    /// shell passes the pattern on for the program to read.
    fn glob_is_quoted(&self) -> bool {
        self.has_glob() && !self.unquoted_glob()
    }

    fn has_glob(&self) -> bool {
        self.parts
            .iter()
            .any(|p| matches!(p, Part::Text { text, .. } if has_glob(text)))
    }

    fn unquoted_glob(&self) -> bool {
        self.parts
            .iter()
            .any(|p| matches!(p, Part::Text { text, quoted: false } if has_glob(text)))
    }

    /// Written between quotes or behind a backslash: as a heredoc
    /// delimiter, it leaves the body as written.
    fn literal(&self) -> bool {
        !self.bare_start
            || self
                .parts
                .iter()
                .any(|p| matches!(p, Part::Text { quoted: true, .. }))
    }

    fn is_plain(&self) -> bool {
        self.parts.iter().all(|p| matches!(p, Part::Text { .. }))
    }

    fn scripts(&self) -> impl Iterator<Item = &str> {
        self.parts.iter().filter_map(|p| match p {
            Part::Script(body) => Some(body.as_str()),
            Part::Text { .. } => None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Pipe,
    /// `|&`
    PipeBoth,
    Bg,
    And,
    Or,
    Semi,
    Newline,
    Open,
    Close,
    /// A redirect to or from a file: `>`, `>>`, `<>`, `>|`, `&>`, `<`.
    ToFile,
    /// `>&word`: a descriptor copy, or a file when `word` is no number.
    DupOrFile,
    /// `<&word`: a descriptor copy.
    Dup,
    /// `<<word` / `<<-word`: the word is the delimiter of a heredoc, whose
    /// body follows the line.
    Heredoc {
        strip_tabs: bool,
    },
    /// `<<<word`: the word is text, not a file.
    HereString,
    /// `<(…)`, `>(…)`: a process substitution; `input` for `<(…)`.
    Process {
        input: bool,
    },
}

impl Op {
    fn is_redirect(self) -> bool {
        matches!(
            self,
            Self::ToFile | Self::DupOrFile | Self::Dup | Self::Heredoc { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(Word),
    Op(Op),
    /// A heredoc's body, and whether its delimiter was quoted: then bash
    /// hands it on as written.
    Heredoc(String, bool),
}

/// The command as words and operators. Nothing is expanded beyond what is
/// static: a `$X` stays literal (the scanner knows what the command
/// spells), so a word's text is what the shell would spell were every
/// other variable empty.
fn lex(src: &str) -> Vec<Tok> {
    let mut lexer = Lexer {
        // read as extended globs whatever the shell's option: a word bash
        // could not close with them off runs nothing
        extglob: true,
        src: src.chars().collect(),
        pos: 0,
        out: Vec::new(),
        parts: Vec::new(),
        started: false,
        bare_start: false,
        text: String::new(),
        text_quoted: false,
        heredocs: Vec::new(),
        delimiter: None,
        glob: 0,
    };
    lexer.run();
    lexer.out
}

struct Lexer {
    src: Vec<char>,
    pos: usize,
    out: Vec<Tok>,
    /// The word being read.
    parts: Vec<Part>,
    started: bool,
    bare_start: bool,
    /// The run of text being read, and whether it is quoted.
    text: String,
    text_quoted: bool,
    /// Heredocs opened on the line being read, awaiting their bodies
    /// after its newline: the delimiter, whether `<<-` strips tabs, and
    /// whether the delimiter was quoted.
    heredocs: Vec<(String, bool, bool)>,
    /// A `<<` was read: the next word is its delimiter.
    delimiter: Option<bool>,
    /// `extglob` is on in this command: `@(`, `*(`… are globbing, and
    /// their parentheses and bars belong to the word.
    extglob: bool,
    /// Parentheses open inside an extended glob.
    glob: usize,
}

impl Lexer {
    fn peek(&self) -> Option<char> {
        self.src.get(self.pos).copied()
    }

    fn take(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }

    fn take_if(&mut self, c: char) -> bool {
        let yes = self.peek() == Some(c);
        if yes {
            self.pos += 1;
        }
        yes
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.src.get(self.pos + n).copied()
    }

    fn push(&mut self, c: char, quoted: bool) {
        if !self.text.is_empty() && self.text_quoted != quoted {
            self.flush();
        }
        if self.text.is_empty() {
            self.text_quoted = quoted;
        }
        self.text.push(c);
        self.started = true;
    }

    fn push_str(&mut self, s: &str, quoted: bool) {
        for c in s.chars() {
            self.push(c, quoted);
        }
    }

    fn flush(&mut self) {
        if self.text.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.text);
        if self.parts.is_empty() {
            self.bare_start = !self.text_quoted;
        }
        let quoted = self.text_quoted;
        self.parts.push(Part::Text { text, quoted });
    }

    fn script(&mut self, body: String) {
        self.flush();
        if self.parts.is_empty() {
            self.bare_start = false;
        }
        self.parts.push(Part::Script(body));
        self.started = true;
    }

    fn end_word(&mut self) {
        self.flush();
        if !self.started {
            return;
        }
        self.started = false;
        let word = Word {
            parts: std::mem::take(&mut self.parts),
            bare_start: self.bare_start,
        };
        if let Some(strip_tabs) = self.delimiter.take() {
            self.heredocs
                .push((word.text(), strip_tabs, word.literal()));
        }
        self.out.push(Tok::Word(word));
    }

    fn op(&mut self, op: Op) {
        self.end_word();
        self.out.push(Tok::Op(op));
        if let Op::Heredoc { strip_tabs } = op {
            self.delimiter = Some(strip_tabs);
        }
    }

    fn run(&mut self) {
        while let Some(c) = self.take() {
            match c {
                // `\<newline>` continues the line; `\c` quotes the character
                '\\' => match self.peek() {
                    Some('\n') => self.pos += 1,
                    Some(n) => {
                        self.pos += 1;
                        self.push(n, true);
                    }
                    None => {}
                },
                '\'' => {
                    self.started = true;
                    while let Some(n) = self.take() {
                        if n == '\'' {
                            break;
                        }
                        self.push(n, true);
                    }
                }
                '"' => {
                    self.started = true;
                    self.double_quoted();
                }
                '$' => self.dollar(false),
                '`' => self.backtick(),
                // a comment starts a word of its own
                '#' if !self.started => {
                    while let Some(n) = self.peek() {
                        if n == '\n' {
                            break;
                        }
                        self.pos += 1;
                    }
                }
                '\n' => {
                    self.op(Op::Newline);
                    self.bodies();
                }
                // `(( … ))` is arithmetic: its `<<` shifts (a nested subshell
                // has a space between the parentheses)
                '(' if self.peek() == Some('(') => {
                    let body = self.arithmetic();
                    for script in scripts_in(&body) {
                        self.script(script);
                    }
                }
                // an extended glob: `@(`, `*(`, `+(`, `?(`, `!(`
                '(' if self.extglob
                    && matches!(
                        self.src.get(self.pos.wrapping_sub(2)),
                        Some('@' | '*' | '+' | '?' | '!')
                    ) =>
                {
                    self.push('(', false);
                    self.glob += 1;
                }
                ' ' | '\t' => self.end_word(),
                '<' | '>' => self.redirect(c),
                '|' if self.glob > 0 => self.push('|', false),
                '|' => match self.peek() {
                    Some('|') => {
                        self.pos += 1;
                        self.op(Op::Or);
                    }
                    Some('&') => {
                        self.pos += 1;
                        self.op(Op::PipeBoth);
                    }
                    _ => self.op(Op::Pipe),
                },
                '&' => match self.peek() {
                    Some('&') => {
                        self.pos += 1;
                        self.op(Op::And);
                    }
                    // `&>`: stdout and stderr to the file
                    Some('>') => {
                        self.pos += 1;
                        self.op(Op::ToFile);
                    }
                    _ => self.op(Op::Bg),
                },
                ';' => {
                    self.take_if(';');
                    self.op(Op::Semi);
                }
                '(' => self.op(Op::Open),
                ')' if self.glob > 0 => {
                    self.push(')', false);
                    self.glob -= 1;
                }
                ')' => self.op(Op::Close),
                c => self.push(c, false),
            }
        }
        self.end_word();
    }

    fn redirect(&mut self, c: char) {
        let op = match c {
            '>' => match self.peek() {
                Some('>') => {
                    self.pos += 1;
                    Op::ToFile
                }
                Some('&') => {
                    self.pos += 1;
                    if self.take_if('>') {
                        Op::ToFile
                    } else {
                        Op::DupOrFile
                    }
                }
                Some('|') => {
                    self.pos += 1;
                    Op::ToFile
                }
                Some('(') => {
                    self.pos += 1;
                    self.op(Op::Process { input: false });
                    self.op(Op::Open);
                    return;
                }
                _ => Op::ToFile,
            },
            '<' => match self.peek() {
                Some('<') => {
                    self.pos += 1;
                    match self.peek() {
                        Some('-') => {
                            self.pos += 1;
                            Op::Heredoc { strip_tabs: true }
                        }
                        Some('<') => {
                            self.pos += 1;
                            Op::HereString
                        }
                        _ => Op::Heredoc { strip_tabs: false },
                    }
                }
                Some('>') => {
                    self.pos += 1;
                    Op::ToFile
                }
                Some('&') => {
                    self.pos += 1;
                    Op::Dup
                }
                Some('(') => {
                    self.pos += 1;
                    self.op(Op::Process { input: true });
                    self.op(Op::Open);
                    return;
                }
                _ => Op::ToFile,
            },
            _ => return,
        };
        self.op(op);
    }

    /// The bodies of the heredocs opened on the line that just ended: the
    /// lines up to each delimiter. Bash reads them at the next newline,
    /// whatever parentheses are open.
    fn bodies(&mut self) {
        if self.heredocs.is_empty() {
            return;
        }
        for (delimiter, strip_tabs, literal) in std::mem::take(&mut self.heredocs) {
            let mut body = String::new();
            while self.pos < self.src.len() {
                let mut line = String::new();
                while let Some(c) = self.take() {
                    if c == '\n' {
                        break;
                    }
                    line.push(c);
                }
                let seen = if strip_tabs {
                    line.trim_start_matches('\t')
                } else {
                    line.as_str()
                };
                if seen == delimiter {
                    break;
                }
                body.push_str(&line);
                body.push('\n');
            }
            self.out.push(Tok::Heredoc(body, literal));
        }
    }

    fn double_quoted(&mut self) {
        while let Some(c) = self.take() {
            match c {
                '"' => break,
                '\\' => match self.peek() {
                    Some('\n') => self.pos += 1,
                    Some(n @ ('"' | '\\' | '$' | '`')) => {
                        self.pos += 1;
                        self.push(n, true);
                    }
                    _ => self.push('\\', true),
                },
                '$' => self.dollar(true),
                '`' => self.backtick(),
                c => self.push(c, true),
            }
        }
    }

    /// `$` and what follows it.
    fn dollar(&mut self, quoted: bool) {
        match self.peek() {
            // arithmetic: `$(( … ))` holds operators of its own
            Some('(') if self.peek_at(1) == Some('(') => {
                let body = self.arithmetic();
                self.push_str(&format!("$(({body}))"), quoted);
                for script in scripts_in(&body) {
                    self.script(script);
                }
            }
            Some('(') => {
                self.pos += 1;
                let body = self.until(')');
                self.script(body);
            }
            Some('{') => {
                self.pos += 1;
                let body = self.until('}');
                self.push_str(&format!("${{{body}}}"), quoted);
                for script in scripts_in(&body) {
                    self.script(script);
                }
            }
            Some('[') => {
                self.pos += 1;
                let body = self.until(']');
                self.push_str(&format!("$[{body}]"), quoted);
            }
            // `$'…'`
            Some('\'') => {
                self.pos += 1;
                self.ansi_c();
            }
            // `$"…"`
            Some('"') => {
                self.pos += 1;
                self.double_quoted();
            }
            Some(n) if n.is_alphanumeric() || n == '_' => {
                self.push('$', quoted);
                while let Some(n) = self.peek() {
                    if n.is_alphanumeric() || n == '_' {
                        self.pos += 1;
                        self.push(n, quoted);
                    } else {
                        break;
                    }
                }
            }
            _ => self.push('$', quoted),
        }
    }

    /// `$'…'`: the escapes are decoded, so the word is what the shell spells.
    fn ansi_c(&mut self) {
        while let Some(n) = self.take() {
            match n {
                '\'' => break,
                '\\' => match self.take() {
                    Some('n') => self.push('\n', true),
                    Some('t') => self.push('\t', true),
                    Some('r') => self.push('\r', true),
                    Some('a') => self.push('\x07', true),
                    Some('b') => self.push('\x08', true),
                    Some('f') => self.push('\x0c', true),
                    Some('v') => self.push('\x0b', true),
                    Some('e') => self.push('\x1b', true),
                    Some('x') => {
                        if let Some(c) = self.digits(2, 16).and_then(|v| u8::try_from(v).ok()) {
                            self.push(c as char, true);
                        }
                    }
                    Some('u') => {
                        if let Some(c) = self.digits(4, 16) {
                            self.push(c, true);
                        }
                    }
                    Some('U') => {
                        if let Some(c) = self.digits(8, 16) {
                            self.push(c, true);
                        }
                    }
                    Some(c @ '0'..='7') => {
                        let mut v = c.to_digit(8).unwrap_or(0);
                        for _ in 0..2 {
                            match self.peek().and_then(|c| c.to_digit(8)) {
                                Some(d) => {
                                    self.pos += 1;
                                    v = v * 8 + d;
                                }
                                None => break,
                            }
                        }
                        if let Ok(c) = u8::try_from(v) {
                            self.push(c as char, true);
                        }
                    }
                    Some(c) => self.push(c, true),
                    None => {}
                },
                n => self.push(n, true),
            }
        }
    }

    /// Up to `n` digits in `radix` from here, as a character.
    fn digits(&mut self, n: usize, radix: u32) -> Option<char> {
        let mut value = 0u32;
        for _ in 0..n {
            let digit = self.peek().and_then(|c| c.to_digit(radix))?;
            self.pos += 1;
            value = value * radix + digit;
        }
        char::from_u32(value)
    }

    fn backtick(&mut self) {
        let mut body = String::new();
        while let Some(c) = self.take() {
            match c {
                '`' => break,
                '\\' => {
                    if let Some(n) = self.take() {
                        body.push(n);
                    }
                }
                c => body.push(c),
            }
        }
        self.script(body);
    }

    /// `(( … ))`, arithmetic: the text between the parentheses.
    fn arithmetic(&mut self) -> String {
        self.pos += 2;
        let body = self.until(')');
        self.take_if(')');
        body
    }

    /// Up to the `close` that matches what was just read, past nested
    /// pairs, quoted text, and a `case` pattern's `)`.
    fn until(&mut self, close: char) -> String {
        let (body, end) = matching(&self.src[self.pos..], close);
        self.pos += end;
        body
    }
}

/// What a `(` (or `[`, `{`) that was just read holds, and how many
/// characters it spans, closing delimiter included. A `)` that ends a
/// `case` pattern closes nothing; a missing closer takes the rest.
fn matching(chars: &[char], close: char) -> (String, usize) {
    /// `case` opens a block whose patterns end in `)`; `esac` closes it.
    fn settle(word: &str, cases: &mut usize) {
        match word {
            "case" => *cases += 1,
            "esac" => *cases = cases.saturating_sub(1),
            _ => {}
        }
    }
    let open = match close {
        ')' => '(',
        ']' => '[',
        _ => '{',
    };
    let (mut depth, mut cases, mut out) = (0usize, 0usize, String::new());
    let mut word = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if matches!(c, '\'' | '"') {
            settle(&word, &mut cases);
            word.clear();
            out.push(c);
            i += 1;
            while i < chars.len() {
                out.push(chars[i]);
                let done = chars[i] == c;
                i += 1;
                if done {
                    break;
                }
            }
        } else if c.is_whitespace()
            || matches!(
                c,
                '(' | ')' | '{' | '}' | '[' | ']' | ';' | '|' | '&' | '<' | '>'
            )
        {
            settle(&word, &mut cases);
            word.clear();
            if c == open {
                depth += 1;
            } else if c == close && depth == 0 {
                // a `case` pattern's `)` closes nothing
                if !(close == ')' && cases > 0) {
                    return (out, i + 1);
                }
            } else if c == close {
                depth -= 1;
            }
            out.push(c);
            i += 1;
        } else if c == '\\' {
            word.clear();
            out.push(c);
            i += 1;
            if i < chars.len() {
                out.push(chars[i]);
                i += 1;
            }
        } else {
            word.push(c);
            out.push(c);
            i += 1;
        }
    }
    (out, i)
}

/// The command substitutions inside a piece of text: a heredoc's body, an
/// expansion, arithmetic.
fn scripts_in(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '$' if chars.get(i + 1) == Some(&'(') => {
                let (body, end) = matching(&chars[i + 1..], ')');
                out.push(body);
                i += 1 + end;
            }
            '`' => {
                let mut body = String::new();
                i += 1;
                while i < chars.len() && chars[i] != '`' {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        i += 1;
                    }
                    body.push(chars[i]);
                    i += 1;
                }
                out.push(body);
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// What a substitution prints when that can be read off its own text: an
/// `echo` of words it can spell, or a `printf` of a format it can spell
/// (a nested `echo` included). `None` for anything else: the output is not
/// known here.
fn static_output(body: &str, depth: u8, written: &HashMap<PathBuf, String>) -> Option<String> {
    if depth > 16 {
        return None;
    }
    let toks = lex(body);
    let words: Vec<Word> = toks
        .iter()
        .filter_map(|tok| match tok {
            Tok::Word(word) => Some(word.clone()),
            _ => None,
        })
        .collect();
    // `$(cat <<'E' … E)`: a heredoc printed as it is written
    if basename(&words.first()?.text()) == "cat"
        && let Some(body) = toks.iter().find_map(|tok| match tok {
            Tok::Heredoc(body, true) => Some(body.clone()),
            _ => None,
        })
    {
        return Some(body);
    }
    // `$(cat s.sh)`: what the command wrote to the file
    if words.len() == 2
        && basename(&words[0].text()) == "cat"
        && let Some((_, body)) = written
            .iter()
            .find(|(path, _)| path.ends_with(words[1].text()))
    {
        return Some(body.clone());
    }
    printed(&words, depth, written, &HashMap::new())
}

/// What an `echo` or a `printf` of these words prints; `None` for any
/// other command, or a word it cannot spell.
fn printed(
    words: &[Word],
    depth: u8,
    written: &HashMap<PathBuf, String>,
    vars: &HashMap<String, String>,
) -> Option<String> {
    if words.is_empty() {
        return None;
    }
    let texts: Vec<String> = words
        .iter()
        .map(|word| word_output(word, depth, written, vars))
        .collect::<Option<_>>()?;
    match basename(&texts[0]) {
        // `-n`, `-e`, `-E`, `--` are echo's own flags
        // `yes` prints its words over and over (`y` with none)
        "yes" => Some(if texts.len() > 1 {
            texts[1..].join(" ")
        } else {
            "y".to_string()
        }),
        "echo" => {
            // `-e` reads the escapes of what it prints
            let reads = texts[1..]
                .iter()
                .take_while(|t| t.starts_with('-') && *t != "--")
                .any(|f| f.chars().skip(1).all(|c| "neE".contains(c)) && f.contains('e'));
            let words = texts[1..]
                .iter()
                .filter(|t| {
                    !t.strip_prefix('-')
                        .is_some_and(|f| !f.is_empty() && f.chars().all(|c| "neE".contains(c)))
                })
                .map(|t| if reads { unescaped(t) } else { Some(t.clone()) })
                .collect::<Option<Vec<_>>>()?;
            Some(words.join(" "))
        }
        "printf" => {
            let (_, rest) = texts.split_first()?;
            let (format, args) = rest.split_first()?;
            let mut args = args.iter();
            let mut out = String::new();
            let mut chars = format.chars();
            while let Some(c) = chars.next() {
                match c {
                    '%' => {
                        // the flags, the width and the precision are layout
                        while matches!(
                            chars.clone().next(),
                            Some('-' | ' ' | '0' | '+' | '#' | '.' | '0'..='9')
                        ) {
                            chars.next();
                        }
                        match chars.next() {
                            Some('%') => out.push('%'),
                            Some('s') => out.push_str(args.next().map_or("", String::as_str)),
                            // `%b` reads the escapes of what it prints
                            Some('b') => out.push_str(&unescaped(args.next()?)?),
                            Some('d' | 'i' | 'u' | 'x' | 'X' | 'o') => {
                                let arg = args.next().map_or("", String::as_str);
                                if arg.chars().all(|c| c.is_ascii_digit() || c == '-') {
                                    out.push_str(arg);
                                } else {
                                    out.push('0');
                                }
                            }
                            Some('c') => {
                                args.next();
                            }
                            // a conversion the scan does not model
                            _ => return None,
                        }
                    }
                    '\\' => out.push(escaped(&mut chars)?),
                    c => out.push(c),
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// The character a backslash escape of `printf` or `echo -e` stands for
/// (`\\n`, `\\x73`, `\\163`); `None` for one the scan does not model.
fn escaped(chars: &mut std::str::Chars<'_>) -> Option<char> {
    // the value of `\xHH` or `\\NNN`: at most two digits follow the first
    fn value(chars: &mut std::str::Chars<'_>, radix: u32, first: Option<char>) -> Option<char> {
        let mut digits = String::new();
        digits.extend(first);
        digits.extend(
            chars
                .by_ref()
                .take_while(char::is_ascii_alphanumeric)
                .filter(|c| c.is_digit(radix))
                .take(2),
        );
        char::from_u32(u32::from_str_radix(&digits, radix).ok()?)
    }
    match chars.next()? {
        'n' => Some('\n'),
        't' => Some('\t'),
        'r' => Some('\r'),
        '\\' => Some('\\'),
        'x' => value(chars, 16, None),
        first @ '0'..='7' => value(chars, 8, Some(first)),
        _ => None,
    }
}

/// The text `echo -e` (or `printf`'s format) spells: its escapes read.
fn unescaped(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(escaped(&mut chars)?),
            c => out.push(c),
        }
    }
    Some(out)
}

/// A word as the shell spells a plain text.
fn plain_word(text: &str) -> Word {
    Word {
        parts: vec![Part::Text {
            text: text.to_string(),
            quoted: false,
        }],
        bare_start: true,
    }
}

/// What a word spells when all of it is static: its text, and what its
/// substitutions print.
fn word_output(
    word: &Word,
    depth: u8,
    written: &HashMap<PathBuf, String>,
    vars: &HashMap<String, String>,
) -> Option<String> {
    let mut out = String::new();
    for part in &word.parts {
        match part {
            // The shell expands `$NAME`/`${NAME}` in the printed word as it
            // prints it: `echo "cat ${P}" | sh` hands the shell the value.
            Part::Text { text, .. } => out.push_str(&expand_known(text, vars)),
            Part::Script(body) => out.push_str(&static_output(body, depth + 1, written)?),
        }
    }
    Some(out)
}

/// `text` with the `$NAME` and `${NAME}` references the scan knows a value
/// for replaced by it (`${NAME:start:len}` with literal bounds too). What
/// it cannot spell stays as written, as the shell leaves an unset name.
fn expand_known(text: &str, vars: &HashMap<String, String>) -> String {
    if !text.contains('$') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('$') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let (used, value) = match reference(after) {
            Ref::Name(name, len) => (len, vars.get(name).cloned()),
            Ref::Slice {
                name,
                start,
                take,
                len,
            } => {
                let sliced = vars.get(name).map(|value| {
                    let chars: Vec<char> = value.chars().collect();
                    let n = chars.len() as isize;
                    let from = if start < 0 {
                        (n + start).max(0) as usize
                    } else {
                        (start.min(n)) as usize
                    };
                    let to = match take {
                        Some(t) => from.saturating_add(t).min(chars.len()),
                        None => chars.len(),
                    };
                    if from <= to {
                        chars[from..to].iter().collect::<String>()
                    } else {
                        String::new()
                    }
                });
                (len, sliced)
            }
            Ref::Nothing(len) => (len.max(1), None),
            _ => (1, None),
        };
        match value {
            Some(v) => out.push_str(&v),
            None => out.push_str(&after[..used.max(1).min(after.len())]),
        }
        rest = &after[used.max(1).min(after.len())..];
    }
    out.push_str(rest);
    out
}

/// Whether the command of these words — behind `sudo`, `env`… and their
/// options — is a shell.
fn shell_ahead(toks: &[&Tok]) -> bool {
    let mut value_next = false;
    let mut takes_values = false;
    for tok in toks {
        let Tok::Word(word) = tok else {
            if matches!(tok, Tok::Op(Op::Open | Op::Close)) {
                return false;
            }
            continue;
        };
        let text = word.text();
        let base = basename(&text);
        if value_next {
            value_next = false;
            continue;
        }
        if text.starts_with('-') {
            value_next = takes_values && PREFIX_VALUE_FLAGS.contains(&text.as_str());
            continue;
        }
        if INTERPRETERS.contains(&base) {
            return true;
        }
        if base == "timeout" {
            // `timeout 5 bash`: the duration is a value
            value_next = true;
            continue;
        }
        if !PREFIXES.contains(&base) && !matches!(base, "busybox" | "toybox") {
            return false;
        }
        // a prefix: its options come, then the command — some take values
        takes_values = matches!(base, "sudo" | "doas" | "nice" | "env");
    }
    false
}

// ---------------------------------------------------------------- words

/// Flags whose value is a directory (`git -C`, `cp -t`, `tar -C`): the
/// word after them is a path whatever it looks like.
const DIR_FLAGS: [&str; 13] = [
    "-C",
    "-t",
    "-D",
    "--target-directory",
    "--directory",
    "--cache-dir",
    "--git-dir",
    "--work-tree",
    "--prefix",
    "--target-dir",
    "--directory-prefix",
    "--output-dir",
    "--build",
];

/// Flags whose value is a pattern for the program, never a file it opens.
const PATTERN_FLAGS: [&str; 5] = [
    "--exclude",
    "--exclude-dir",
    "--glob",
    "--iglob",
    "--filter",
];

/// Shells whose `-c` argument, and `eval`'s arguments, are commands.
/// Shells, and the programs that run their `-c` argument through one.
const INTERPRETERS: [&str; 12] = [
    "sh", "bash", "dash", "zsh", "ksh", "ash", "eval", "su", "runuser", "script", "source", ".",
];

/// Programs whose first operand is a command of its own.
const COMMAND_ARG: [&str; 2] = ["trap", "watch"];

/// The builtins whose input fills variables, a line at a time.
const READERS: [&str; 3] = ["read", "readarray", "mapfile"];

/// Programs that run on another machine or in a container: their operands
/// name files that are not here, save what they mount.
const REMOTE: [&str; 5] = ["ssh", "docker", "podman", "kubectl", "vagrant"];
const MOUNT_FLAGS: [&str; 5] = ["-v", "--volume", "--mount", "--env-file", "--file"];

/// Programs that stand in front of the command and take options of their own.
const PREFIXES: [&str; 8] = [
    "command", "builtin", "exec", "sudo", "doas", "nohup", "env", "nice",
];
const PREFIX_VALUE_FLAGS: [&str; 12] = [
    "-u", "-g", "-p", "-C", "-h", "-r", "-t", "-T", "-n", "-c", "-s", "-k",
];

/// Searchers whose first operand is the pattern, not a file, unless `-e`
/// or `-f` gave it.
const SEARCHERS: [&str; 6] = ["grep", "egrep", "fgrep", "rg", "ag", "ack"];

/// The package managers that install into a `node_modules` the command
/// never names.
const PKG_MANAGERS: [&str; 4] = ["npm", "pnpm", "yarn", "bun"];

/// Their subcommands that put, move or remove packages in the `node_modules`
/// the install writes, with the aliases npm and pnpm spell (`npm help
/// install` on npm 11, `pnpm help -a`, `yarn help`, `bun <command> --help`).
const PKG_WRITES: [&str; 46] = [
    "install",
    "add",
    "i",
    "in",
    "ins",
    "inst",
    "insta",
    "instal",
    "isnt",
    "isnta",
    "isntal",
    "isntall",
    "ci",
    "clean-install",
    "ic",
    "install-clean",
    "isntall-clean",
    "update",
    "u",
    "up",
    "upgrade",
    "udpate",
    "uninstall",
    "unlink",
    "remove",
    "rm",
    "r",
    "un",
    "install-test",
    "it",
    "install-ci-test",
    "cit",
    "clean-install-test",
    "sit",
    "link",
    "ln",
    "dedupe",
    "ddp",
    "prune",
    "rebuild",
    "rb",
    "upgrade-interactive",
    "autoclean",
    "fetch",
    "clean",
    "a",
];

/// The subcommands of theirs that write nothing there, aliases included:
/// what follows one is its own (`npm cache add x`, `npm run install`), never
/// a subcommand again.
const PKG_READONLY: [&str; 102] = [
    "access",
    "adduser",
    "approve-builds",
    "approve-scripts",
    "audit",
    "bin",
    "bugs",
    "build",
    "c",
    "cache",
    "cat-file",
    "cat-index",
    "check",
    "completion",
    "config",
    "create",
    "deny-scripts",
    "deploy",
    "diff",
    "dist-tag",
    "docs",
    "doctor",
    "dlx",
    "edit",
    "env",
    "exec",
    "explain",
    "explore",
    "feedback",
    "find",
    "find-dupes",
    "find-hash",
    "fund",
    "generate-lock-entry",
    "get",
    "help",
    "help-search",
    "ignored-builds",
    "import",
    "info",
    "init",
    "innit",
    "licenses",
    "list",
    "ll",
    "login",
    "logout",
    "ls",
    "node",
    "org",
    "outdated",
    "owner",
    "pack",
    "patch",
    "patch-commit",
    "patch-remove",
    "ping",
    "pkg",
    "policies",
    "prefix",
    "profile",
    "publish",
    "query",
    "repl",
    "repo",
    "restart",
    "root",
    "rt",
    "run",
    "run-script",
    "rum",
    "s",
    "sbom",
    "search",
    "se",
    "self-update",
    "set",
    "show",
    "shrinkwrap",
    "stage",
    "star",
    "stars",
    "start",
    "stop",
    "store",
    "t",
    "tag",
    "team",
    "test",
    "token",
    "trust",
    "undeprecate",
    "unpublish",
    "unstar",
    "urn",
    "v",
    "version",
    "versions",
    "view",
    "why",
    "workspaces",
    "x",
];

/// The letter a short-option cluster ends in when its value, glued or
/// apart, is a directory: `cp -rt dir`, `cmake -Bsecret`.
/// A directory option (`-C`, `--target-directory`), unabbreviated or as
/// far as written (`--target`).
fn is_dir_flag(text: &str, program: Option<&str>) -> bool {
    // a short one is a program's own (`xargs -t` traces, `cp -t` targets)
    if text.starts_with('-') && !text.starts_with("--") {
        return program.is_some_and(|p| {
            dir_flag_letters(p).contains(&text.trim_start_matches('-')) && text.len() == 2
        });
    }
    DIR_FLAGS.contains(&text)
        || (text.starts_with("--")
            && text.len() >= 5
            && DIR_FLAGS
                .iter()
                .any(|flag| flag.starts_with(text) && *flag != text))
}

/// Programs whose bare operand is a directory or a file of the workspace:
/// `ls secret`, `cp -r secret out/`, `tar -cf x.tar secret`.
const DIR_OPERANDS: [&str; 24] = [
    "ls", "cp", "mv", "rsync", "tar", "diff", "du", "rm", "rmdir", "chmod", "chown", "chgrp",
    "tree", "stat", "file", "df", "mkdir", "touch", "zip", "unzip", "scp", "cpio", "readlink",
    "realpath",
];

/// A word that may be a plain name: no blank, no slash, no expansion, no
/// assignment, no option.
fn is_bare_name(text: &str) -> bool {
    !text.is_empty()
        && !matches!(text, "." | "..")
        && !text.contains(['/', ' ', '\t', '$', '`', '='])
        && !text.starts_with(['-', '{', '}', '~', '@', '!', '#'])
}

fn dir_flag_letters(program: &str) -> &'static [&'static str] {
    match basename(program) {
        "cp" | "mv" | "ln" | "install" => &["t"],
        "git" | "make" | "tar" | "go" => &["C"],
        "unzip" | "pip" | "pip3" => &["d", "t", "w"],
        "wget" => &["P"],
        "cmake" => &["B", "S"],
        _ => &[],
    }
}

/// True when the word is path-shaped: absolute, home- or
/// dot-relative.
fn path_shaped(word: &str) -> bool {
    word.starts_with('/')
        || word.starts_with("~/")
        || word.starts_with("./")
        || word.starts_with("../")
}

/// True when a bare relative word names a path: a plain first component
/// followed by more (`secret/plan.txt`, `src/`). An option, an expansion,
/// a remote (`host:/x`, `user@host:/x`) and an assignment are not.
fn nested(word: &str) -> bool {
    match word.split_once('/') {
        Some((head, _)) => {
            !head.is_empty() && !head.starts_with(['-', '$', '~']) && !inside_brackets(head)
        }
        None => false,
    }
}

/// Whether the head of a path carries `:`, `@` or `=` outside its `[…]`
/// (a glob class, `[[:alpha:]]`, is part of the name).
fn inside_brackets(head: &str) -> bool {
    let mut depth = 0usize;
    for c in head.chars() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            ':' | '@' | '=' if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

// ---------------------------------------------------------------- scanner

struct Scan {
    home: Option<PathBuf>,
    out: Vec<BashPath>,
    /// The `NAME=value` words the command assigns, read later as `$NAME`.
    vars: HashMap<String, String>,
    /// The symlinks the command makes (`ln -s TARGET LINK`): the link,
    /// and what it points at.
    aliases: Vec<(PathBuf, PathBuf)>,
    depth: u8,
    /// The functions the command defines, by name: the tokens of each
    /// body, run where it is called.
    deferred: HashMap<String, Vec<Tok>>,
    /// The `read` each defined function holds: its input is the call's.
    deferred_reads: HashMap<String, Reader>,
    /// The functions whose body is being read: one never calls itself.
    active: Vec<String>,
    /// `declare -n r=d`: `r` names `d`.
    namerefs: HashMap<String, String>,
    /// Scripts the command writes, by the file it writes them to: what a
    /// shell is handed later from that file.
    written: HashMap<PathBuf, String>,
    /// The variables `export` marked: what a shell that is another
    /// process sees.
    exported: HashSet<String>,
    /// What the last run left: the directory before its last `cd`, and the
    /// stack of `pushd` — for `eval`, which runs in this shell.
    left_oldpwd: Option<PathBuf>,
    left_pushed: Vec<PathBuf>,
    /// A path spelling the scan cannot read (`~name/…`): the command is
    /// refused rather than guessed at.
    unreadable: Option<String>,
}

/// How deep scripts inside scripts go before the innermost is not read.
const MAX_DEPTH: u8 = 64;

impl Scan {
    /// The commands of one shell text, run in `cwd` of their own; the
    /// directory they leave.
    fn command(&mut self, src: &str, cwd: PathBuf) -> PathBuf {
        if self.depth >= MAX_DEPTH {
            return cwd;
        }
        self.depth += 1;
        let toks = lex(src);
        let left = Stream::new(self, &toks, cwd).run();
        self.depth -= 1;
        left
    }

    /// The commands of a substitution: a subshell — it sees every
    /// variable, and what it assigns stays inside.
    fn sub_command(&mut self, src: &str, cwd: PathBuf) -> PathBuf {
        let outer = self.vars.clone();
        let left = self.command(src, cwd);
        self.vars = outer;
        left
    }

    /// The commands of a text handed to a shell: in this shell (`source`,
    /// `eval`) with everything it knows; in another process (`bash -c`, a
    /// pipeline's right side) with the exported variables alone, and what
    /// it assigns stays inside it.
    fn shell_command(&mut self, src: &str, cwd: PathBuf, same_shell: bool) -> PathBuf {
        if same_shell {
            return self.command(src, cwd);
        }
        let outer = std::mem::take(&mut self.vars);
        self.vars = outer
            .iter()
            .filter(|(name, _)| {
                self.exported.contains(name.as_str())
                    || name.chars().all(|c| c.is_ascii_digit())
                    || matches!(name.as_str(), "@" | "*" | "PWD" | "HOME" | "OLDPWD")
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let left = self.command(src, cwd);
        self.vars = outer;
        left
    }

    /// A path spelled through the symlinks the command made before it.
    fn through_aliases(&self, path: PathBuf) -> PathBuf {
        let mut path = path;
        for _ in 0..4 {
            let Some((link, target)) = self.aliases.iter().find(|(link, _)| path.starts_with(link))
            else {
                break;
            };
            let rest = path.strip_prefix(link).unwrap_or(Path::new(""));
            path = target.join(rest);
        }
        path
    }
}

/// What the next word is.
#[derive(Clone, Copy, PartialEq)]
enum Operand {
    File,
    DupOrFile,
    Delimiter,
    HereString,
    DirFlag,
    Script,
}

/// A `cd` or `pushd` waiting for its target.
struct Cd {
    pushd: bool,
    /// `pushd -n` changes no directory.
    no_cd: bool,
    /// `cd -P`: the directory is followed through its links.
    physical: bool,
}

/// The value an option of a package manager takes: where it runs instead
/// of the directory in effect — exactly where it installs (`--prefix`) or
/// one whose nearest `package.json` decides (`--cwd`, `--dir`, `-C`) — or
/// the directory the packages land in itself (`--modules-folder`).
#[derive(Clone, Copy)]
enum PkgValue {
    Base { exact: bool },
    Modules,
}

/// A package manager's command: where its install lands, and whether this
/// one writes there.
struct Pkg {
    /// `npm`: its `-C` is its `--prefix`, and a global install behind one
    /// lands in it.
    npm: bool,
    /// The directory in effect where the command stands.
    cwd: PathBuf,
    /// The option read before takes the next word as its value.
    value: Option<PkgValue>,
    /// `--prefix DIR`, `-C DIR`, `--cwd DIR`, `--dir DIR`, as spelled: the
    /// install lands under it.
    base: Option<(String, bool)>,
    /// `--modules-folder DIR`, `--modules-dir DIR`, as spelled: the
    /// packages land in DIR itself.
    modules: Option<String>,
    /// A subcommand that writes there was read.
    writes: bool,
    /// `-g`, `--global`, or `yarn global`: the install lands in the
    /// manager's own directory.
    global: bool,
    /// `--dry-run`.
    dry_run: bool,
    /// `--package-lock-only`, `--lockfile-only`.
    lock_only: bool,
    /// `--` was read, or a subcommand that writes nothing there: what
    /// follows is its own, an option included.
    operands: bool,
}

/// Where a package manager's install lands from `dir`: the nearest
/// directory up from it holding a `package.json` or a `node_modules` —
/// npm's `prefix` — or `dir` itself.
fn install_root(dir: &Path) -> PathBuf {
    dir.ancestors()
        .find(|dir| {
            ["package.json", "node_modules"]
                .iter()
                .any(|name| std::fs::symlink_metadata(dir.join(name)).is_ok())
        })
        .map_or_else(|| dir.to_path_buf(), Path::to_path_buf)
}

impl Pkg {
    fn new(name: &str, cwd: PathBuf) -> Self {
        Self {
            npm: name == "npm",
            cwd,
            value: None,
            base: None,
            modules: None,
            writes: false,
            global: false,
            dry_run: false,
            lock_only: false,
            operands: false,
        }
    }

    /// What an option of the manager names: the directory it runs in, or
    /// the one the packages land in. npm's `-C` is its `--prefix`; for the
    /// others it changes the directory.
    fn kind(flag: &str, npm: bool) -> Option<PkgValue> {
        match flag {
            "--prefix" => Some(PkgValue::Base { exact: true }),
            "-C" => Some(PkgValue::Base { exact: npm }),
            "--cwd" | "--dir" => Some(PkgValue::Base { exact: false }),
            "--modules-folder" | "--modules-dir" => Some(PkgValue::Modules),
            _ => None,
        }
    }

    /// The value of `--prefix`, `-C`, `--cwd`, `--dir`, `--modules-folder`,
    /// `--modules-dir` is kept as spelled.
    fn set(&mut self, text: &str, value: PkgValue) {
        match value {
            PkgValue::Base { exact } => self.base = Some((text.to_string(), exact)),
            PkgValue::Modules => self.modules = Some(text.to_string()),
        }
    }

    /// An argument of the manager's: true when the word is read here and
    /// nowhere else. The manager's options are read wherever they stand,
    /// before or after the subcommand. Before the subcommand, a word that
    /// writes there is the subcommand; one that writes nothing ends the
    /// options too, what follows being its own; any other is an option's
    /// value, read no further here. Everything else falls through to the
    /// reading of any word.
    fn word(&mut self, s: &mut Stream, text: &str, next: usize) -> bool {
        if let Some(value) = self
            .value
            .take()
            .filter(|_| text != "-" && !text.starts_with('-'))
        {
            self.set(text, value);
            // apart, the directory is a path the command names, as any
            // directory flag's value is; glued, it is the install's alone
            s.spell(text, false);
            return true;
        }
        if self.operands {
            return false;
        }
        if text == "--" {
            self.operands = true;
            return true;
        }
        if text.starts_with('-') {
            // `--prefix=DIR`: the value names a path as any `--flag=value`
            // does, and the install lands under it
            if let Some((flag, value, _)) = assignment(text)
                && let Some(kind) = Self::kind(flag, self.npm)
            {
                self.set(value, kind);
                return false;
            }
            if let Some(rest) = text.strip_prefix("-C").filter(|rest| !rest.is_empty()) {
                self.set(rest, PkgValue::Base { exact: self.npm });
                return true;
            }
            match text {
                "-g" | "--global" => self.global = true,
                "--dry-run" => self.dry_run = true,
                "--package-lock-only" | "--lockfile-only" => self.lock_only = true,
                // a short cluster: `-Dg` is `--save-dev --global`
                cluster
                    if cluster.len() > 2
                        && cluster[1..].bytes().all(|b| b.is_ascii_alphabetic())
                        && cluster.contains('g') =>
                {
                    self.global = true
                }
                _ => {
                    return match Self::kind(text, self.npm) {
                        Some(value) => {
                            self.value = Some(value);
                            true
                        }
                        None => false,
                    };
                }
            }
            return true;
        }
        if !self.writes {
            if PKG_WRITES.contains(&text) {
                self.writes = true;
                return true;
            }
            // `yarn global add`: the install is the manager's own
            if text == "global" {
                self.global = true;
                return true;
            }
            // `npm audit fix`, `pnpm audit --fix`: an install in all but name
            if text == "audit"
                && matches!(s.toks.get(next), Some(Tok::Word(word)) if matches!(word.text().as_str(), "fix" | "--fix"))
            {
                self.writes = true;
            } else if PKG_READONLY.contains(&text) {
                self.operands = true;
            }
        }
        false
    }

    /// The command is over: the directory this one writes is spelled —
    /// `<where it installs>/node_modules`, or the directory the packages
    /// land in themselves — in every directory the command may run in. A
    /// global install, a dry run and a lockfile-only run write nothing
    /// there: a global one lands in the manager's own directory, which for
    /// npm is the prefix the command gave.
    fn written(self, s: &mut Stream) {
        if !self.writes || self.dry_run || self.lock_only {
            return;
        }
        let mut dirs = vec![self.cwd.clone()];
        for dir in s.alt.iter().chain(s.alts.iter()) {
            if !dirs.contains(dir) {
                dirs.push(dir.clone());
            }
        }
        let home = s.scan.home.clone();
        if self.global {
            let mut prefix = match self.base {
                Some((prefix, true)) => Some(prefix),
                _ => None,
            };
            // `npm_config_prefix=DIR npm i -g`: the assignment's value, as
            // the shell spells it
            if prefix.is_none()
                && self.npm
                && let Some(value) = ["npm_config_prefix", "NPM_CONFIG_PREFIX"]
                    .iter()
                    .find_map(|name| s.scan.vars.get(*name).cloned())
            {
                prefix = Some(s.expand(&value));
            }
            if let Some(prefix) = prefix {
                for dir in &dirs {
                    if let Some(path) = spelled_path(&prefix, dir, home.as_deref()) {
                        s.named(lexical(&path));
                    }
                }
            }
            return;
        }
        for dir in &dirs {
            if let Some(modules) = &self.modules {
                if let Some(path) = spelled_path(modules, dir, home.as_deref()) {
                    s.named(lexical(&path));
                }
                continue;
            }
            let root = match &self.base {
                Some((base, exact)) => {
                    // as spelled, against the directory in effect
                    spelled_path(base, dir, home.as_deref()).map(|base| {
                        let base = lexical(&base);
                        if *exact { base } else { install_root(&base) }
                    })
                }
                None => Some(install_root(dir)),
            };
            if let Some(root) = root {
                s.named(root.join("node_modules"));
            }
        }
    }
}

/// An `ln` collecting its operands.
#[derive(Default)]
struct Ln {
    symlink: bool,
    /// `-r`: the link stores the target as a path from itself, one that
    /// leads where the target spelled from here does.
    relative: bool,
    /// The directory `ln` runs in: its operands are spelled from here.
    cwd: PathBuf,
    operands: Vec<String>,
    /// `-t DIR`: every link lands in DIR, named after its target.
    dir: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum FrameKind {
    /// `( … )`: a subshell; its `cd` stays inside.
    Paren,
    /// `case … esac`: the words before a pattern's `)` are patterns.
    Case,
    /// `if`, `while`…: its lists are its own; its `cd` stays — it may not
    /// have run.
    Group,
    /// `{ … }`: it always runs; where its `cd` leaves is where the command
    /// stands.
    Brace,
}

/// A compound command or a subshell: what to restore when it closes.
struct Frame {
    kind: FrameKind,
    /// `while` (`Some(false)`) or `until` (`Some(true)`): a loop whose
    /// condition is a list of its own, run while it holds — or, for
    /// `until`, while it fails.
    until: Option<bool>,
    /// Where its opening token is.
    open_at: usize,
    /// A function definition: the name, and where its body's tokens begin.
    function: Option<(String, usize)>,
    /// What the scan had reported before it opened.
    out_len: usize,
    cur: PathBuf,
    list_start: PathBuf,
    pipe_start: PathBuf,
    piped: bool,
    /// How many alternative directories were known before it opens, and
    /// the variables assigned before it (a subshell's stay inside; a
    /// definition's are its body's), and whether `cdable_vars` was on.
    alts: usize,
    vars: Option<HashMap<String, String>>,
    cdable: bool,
    /// The functions defined before it opens.
    deferred: Option<HashMap<String, Vec<Tok>>>,
}

/// The names a `read`, `readarray` or `mapfile` takes, and how its input
/// fills them: `read` splits its line among them (`read -a arr`: every
/// word an element, the name stored as `arr[0]`); `readarray`/`mapfile`
/// takes every line as an element, the newline kept unless `-t`.
#[derive(Clone)]
struct Reader {
    names: Vec<String>,
    lines: Option<bool>,
}

/// A loop's `do`: where its body begins, the `read` of its condition, the
/// lines a pipeline handed that read, and its `for` list — the variable
/// and the words, an iteration each (a `select` runs until it is told to
/// stop, so its words are not counted).
struct Do {
    at: usize,
    condition: Option<Reader>,
    fed: Option<Feed>,
    list: Option<(String, Vec<String>)>,
    for_loop: bool,
}

/// What a pipeline hands a `read`: its lines, and whether they come behind
/// lines of a file `cat` reads first — then a loop reads them all or none.
#[derive(Clone)]
struct Feed {
    lines: Vec<String>,
    late: bool,
}

/// The compound that closed last: its tokens, and the `read` it holds —
/// a here-string, a heredoc or a substitution after its closing word is
/// what it reads.
struct Closed {
    /// Its tokens, read again once its read is fed.
    body: Vec<Tok>,
    /// Where its closing word is.
    end: usize,
    /// `Some(true)` for `until`: its body runs when its condition fails,
    /// so the read of its condition took nothing when it runs; `Some(false)`
    /// for `while`.
    until: Option<bool>,
    /// How many times a `for` with a static list runs, and the words it runs on.
    iterations: Option<usize>,
    list: Option<(String, Vec<String>)>,
    /// A `for` loop: with a list the scan cannot count, what its read left is unknown.
    for_loop: bool,
    reader: Option<Reader>,
    /// The read is the condition's own.
    condition: bool,
    /// A subshell: nothing of what it reads stands after it.
    paren: bool,
    /// A function's body, read again at a call: what its read left is not
    /// known to stand.
    function: bool,
}

struct Stream<'a> {
    scan: &'a mut Scan,
    toks: &'a [Tok],
    /// The directory in effect.
    cur: PathBuf,
    /// The directory when the current list of `&&`/`||` began: where the
    /// right side of `||` may run.
    list_start: PathBuf,
    /// The directory when the current pipeline began: a pipeline's `cd`
    /// stays inside it.
    pipe_start: PathBuf,
    piped: bool,
    /// The other directory the words of an alternative may be spelled in.
    alt: Option<PathBuf>,
    /// An `&&` joined a `cd` to what follows in this list: `cd x && cmd ||
    /// …` may run the alternative in `x`.
    joined: bool,
    frames: Vec<Frame>,
    /// The command word of the current simple command.
    program: Option<String>,
    operand: Option<Operand>,
    cd: Option<Cd>,
    /// The directory stack of `pushd`.
    pushed: Vec<PathBuf>,
    /// The directory before the last `cd`: what `$OLDPWD` and `cd -` name.
    oldpwd: Option<PathBuf>,
    /// 1 after `function`, 2 after the name that follows it.
    func: u8,
    /// `time` was read; its options may follow.
    time: bool,
    /// A shell (`sh`, `bash`…) was read; a `-c` hands it a script.
    interp: bool,
    /// The shell option just read takes a value (`-o pipefail`).
    interp_value: bool,
    /// `trap` was read: its first argument is a command, run later.
    script_arg: bool,
    /// The command-argument program's option took a value: the next word.
    script_value: bool,
    /// `eval` was read: the words that follow, run as one command.
    eval: Option<Vec<String>>,
    ln: Option<Ln>,
    /// `command`/`builtin` was read: its options may follow.
    builtin_prefix: bool,
    /// The prefix read (`command`, `time`…).
    prefix_name: Option<String>,
    /// `command -v NAME`: the names are looked up, not run.
    lookup_only: bool,
    /// `printf -v NAME`: the name comes, then the words it prints, which
    /// the variable takes.
    printf_v: bool,
    /// `declare -n` was read: the next assignment is a nameref.
    declare_n: bool,
    /// `set -a` was read: assignments export.
    export_all: bool,
    printf_name: Option<String>,
    printf_words: Vec<String>,
    /// `shopt -s cdable_vars`: a `cd` target may be a variable's name.
    cdable: bool,
    /// `shopt -s` was read.
    shopt_set: bool,
    /// `find`: its roots come first, then its expression.
    find_roots: bool,
    /// The `find` test whose pattern is the next word.
    find_test: Option<String>,
    /// An input process substitution that feeds a shell or a loop's
    /// `read`: where its words begin, and where it stands.
    proc_start: Option<usize>,
    proc_at: Option<usize>,
    /// Whether it feeds a shell, and whether that shell is `source`.
    proc_feeds_shell: bool,
    proc_same_shell: bool,
    /// Inside `[[ … ]]`: `<` and `>` compare, and a pattern after `==`
    /// names no file.
    in_test: bool,
    test_pattern: bool,
    /// The heredoc opened on this line feeds a shell: its body is a script.
    heredoc_shell: bool,
    /// A pattern option (`--exclude`) was read: its value names no file.
    pattern_next: bool,
    /// The tokens an array literal took, read with its assignment.
    skip: Option<(usize, usize)>,
    /// A `cd` behind `&&`, `||` or inside a compound may never run: the
    /// directory it would leave stays one to spell against.
    conditional: Option<PathBuf>,
    /// Directories the command may run in besides `cur`.
    alts: Vec<PathBuf>,
    /// The directory before the alternative of a `||`: where the command
    /// stands once the list is over.
    after_or: Option<PathBuf>,
    /// `echo`/`printf` feed a pipeline: their words may be read as names.
    echo_piped: bool,
    /// A function definition's body is next, the name it takes, and where
    /// its body's tokens begin.
    function_body: bool,
    fn_name: Option<String>,
    fn_body_at: Option<usize>,
    /// A `case` pattern is the next word.
    case_pattern_next: bool,
    /// `unset -f` was read: the names are functions.
    unset_f: bool,
    /// The variable a `for` loop assigns, whether a word was given for it,
    /// and whether its list is being read.
    loop_var: Option<String>,
    loop_next: bool,
    loop_set: bool,
    in_for_list: bool,
    /// A searcher's pattern was read: its operands are roots now.
    search_roots: bool,
    /// `-m` was read (before `venv`).
    saw_dash_m: bool,
    /// The `read` of the current command, and the last one read: a loop's
    /// here-string comes after its `done`.
    reader: Option<Reader>,
    last_reader: Option<Reader>,
    /// An option of `read` whose value is the next word, and whether that
    /// is `-a`: the value is an array's name.
    read_value: bool,
    read_array: bool,
    /// What a pipeline hands a `read` on its right.
    pipe_reads: Vec<Feed>,
    /// What a pipeline handed the `read` of a loop's condition: the loop
    /// reads it at its `done`.
    pending_fed: Option<Feed>,
    /// The file the last `>` of the command names, and whether a heredoc
    /// is still to come: its body may be written there.
    redirect_target: Option<PathBuf>,
    heredoc_pending: bool,
    /// The heredoc opened on this line follows a compound's closing word,
    /// or a `read`'s names: its body is what it reads.
    heredoc_loop: bool,
    heredoc_reader: Option<Reader>,
    /// Where each open loop's `do` is, and the compound that closed last:
    /// its here-string may follow its closing word.
    do_stack: Vec<Do>,
    /// The variable and the words of the `for` list being read, and
    /// whether the loop is a `select`, which runs until it is told to stop.
    for_var: Option<String>,
    for_words: Vec<String>,
    selecting: bool,
    last_loop: Option<Closed>,
    /// `set -- a b`: the positional parameters being assigned.
    set_args: Option<Vec<String>>,
    /// `cmake -E chdir DIR CMD`.
    cmake_e: bool,
    /// A prefix's option that takes a value was read.
    prefix_value: bool,
    /// The prefix is one whose options take values (`sudo -u user`).
    prefix_takes_value: bool,
    /// `ssh -o` was read: the value names files; `env -S` too: commands.
    ssh_option: bool,
    env_s: bool,
    /// `env -C`: the value is the directory the command runs in.
    prefix_dir: bool,
    /// A searcher's pattern: given by `-e`/`-f`, or still the next operand.
    pattern_given: bool,
    pattern_seen: bool,
    /// git's subcommand, and whether it names references rather than files.
    git_sub: Option<String>,
    git_refs: bool,
    /// A remote program's next word mounts a directory of this machine.
    mount_next: bool,
    /// `tar -cf x.tgz`: the archive came glued to the flag.
    archive_glued: bool,
    /// The subcommand `docker`/`podman` was given.
    docker_sub: Option<String>,
    /// An archive program (`tar`, `unzip`): whether it only lists or
    /// prints, whether its archive came glued to `-f`, and how many
    /// operands were read. The first is the archive; the rest are members,
    /// paths to read when it creates, patterns to write when it extracts.
    archive: Option<(bool, bool, usize)>,
    /// The command `xargs` runs, once read, and what it replaces with
    /// the names it reads (`-I{}`).
    xargs_cmd: Option<String>,
    xargs_replace: Option<String>,
    /// The command `find -exec` runs, until its `;` or `+`.
    exec_cmd: Option<String>,
    in_exec: bool,
    /// A context whose bare operands are directories (`cmake -E copy`,
    /// `python -m venv`, a searcher's roots, `git add`).
    bare_operands: bool,
    /// The variables as the current pipeline segment or list began: a
    /// segment's assignments stay inside it.
    seg_vars: HashMap<String, String>,
    /// The variables before a conditional's right side, and before a
    /// pipeline: what they assign is not known to stand.
    cond_vars: Option<HashMap<String, String>>,
    /// The last expansion had a part the scan does not model.
    expand_unknown: bool,
    /// A pipeline hands `xargs` text the scan spelled (`echo a b | xargs`).
    static_feed: bool,
    pipe_vars: Option<HashMap<String, String>>,
    /// `mkdir -p` was read.
    mkdir_p: bool,
    /// A message option (`-m`) was read: the next word is text.
    message_next: bool,
    /// The package manager whose command is being read, and whether this
    /// one writes its install.
    pkg: Option<Pkg>,
}

impl<'a> Stream<'a> {
    fn new(scan: &'a mut Scan, toks: &'a [Tok], cwd: PathBuf) -> Self {
        Self {
            scan,
            toks,
            cur: cwd.clone(),
            list_start: cwd.clone(),
            pipe_start: cwd,
            piped: false,
            alt: None,
            joined: false,
            frames: Vec::new(),
            program: None,
            operand: None,
            cd: None,
            pushed: Vec::new(),
            oldpwd: None,
            func: 0,
            time: false,
            interp: false,
            interp_value: false,
            script_arg: false,
            script_value: false,
            eval: None,
            seg_vars: HashMap::new(),
            cond_vars: None,
            expand_unknown: false,
            static_feed: false,
            pipe_vars: None,
            ln: None,
            builtin_prefix: false,
            prefix_name: None,
            lookup_only: false,
            printf_v: false,
            declare_n: false,
            export_all: false,
            printf_name: None,
            printf_words: Vec::new(),
            cdable: false,
            shopt_set: false,
            find_roots: false,
            find_test: None,
            proc_start: None,
            proc_at: None,
            proc_feeds_shell: false,
            proc_same_shell: false,
            in_test: false,
            test_pattern: false,
            heredoc_shell: false,
            pattern_next: false,
            skip: None,
            conditional: None,
            alts: Vec::new(),
            after_or: None,
            echo_piped: false,
            function_body: false,
            fn_name: None,
            fn_body_at: None,
            case_pattern_next: false,
            unset_f: false,
            loop_var: None,
            loop_next: false,
            loop_set: false,
            in_for_list: false,
            reader: None,
            last_reader: None,
            read_value: false,
            read_array: false,
            pipe_reads: Vec::new(),
            pending_fed: None,
            search_roots: false,
            saw_dash_m: false,
            redirect_target: None,
            heredoc_pending: false,
            heredoc_loop: false,
            heredoc_reader: None,
            do_stack: Vec::new(),
            for_var: None,
            for_words: Vec::new(),
            selecting: false,
            last_loop: None,
            set_args: None,
            cmake_e: false,
            prefix_value: false,
            prefix_takes_value: false,
            prefix_dir: false,
            ssh_option: false,
            env_s: false,
            pattern_given: false,
            pattern_seen: false,
            git_sub: None,
            git_refs: false,
            mount_next: false,
            archive: None,
            archive_glued: false,
            docker_sub: None,
            xargs_cmd: None,
            xargs_replace: None,
            exec_cmd: None,
            in_exec: false,
            bare_operands: false,
            mkdir_p: false,
            message_next: false,
            pkg: None,
        }
    }

    fn run(&mut self) -> PathBuf {
        let toks = self.toks;
        self.shell_in_pipeline();
        let mut i = 0;
        while let Some(tok) = toks.get(i) {
            i += 1;
            // the words of an array literal were read with its assignment
            if let Some((from, to)) = self.skip
                && from < i
                && i - 1 < to
            {
                if i == to {
                    self.skip = None;
                }
                continue;
            }
            match tok {
                Tok::Op(op) => self.op(*op, &mut i),
                Tok::Word(word) => self.word(word, i),
                // a heredoc's body: commands when it feeds a shell, otherwise
                // its substitutions alone (bash expands them, delimiter unquoted)
                Tok::Heredoc(body, literal) => {
                    self.heredoc_pending = false;
                    // `cat > s.sh <<'E'`: the file takes the body as written
                    if *literal && let Some(target) = self.redirect_target.take() {
                        self.scan.written.insert(target, body.clone());
                    }
                    if self.heredoc_shell {
                        let same = self
                            .program
                            .as_deref()
                            .is_some_and(|p| matches!(basename(p), "source" | "."));
                        self.scan.shell_command(body, self.cur.clone(), same);
                    } else if !literal {
                        for script in scripts_in(body) {
                            self.scan.sub_command(&script, self.cur.clone());
                        }
                    }
                    self.heredoc_shell = false;
                    // the heredoc is what a `read` reads: the read of this
                    // command, or the compound whose closing word it follows
                    if let Some(reader) = self.heredoc_reader.take() {
                        let lines: Vec<String> = body.lines().map(str::to_string).collect();
                        self.fill_read(&reader, &lines);
                    } else if std::mem::take(&mut self.heredoc_loop)
                        && let Some(loop_) = self.last_loop.take()
                        && let Some(reader) = loop_.reader.clone()
                    {
                        let lines: Vec<String> = body.lines().map(str::to_string).collect();
                        self.read_text(&reader, &lines, Some(&loop_), false);
                    }
                }
            }
        }
        self.end_list();
        self.scan.left_oldpwd = self.oldpwd.clone();
        self.scan.left_pushed = self.pushed.clone();
        self.cur.clone()
    }

    /// `echo 'cmd' | sh`, `cat <<'E' | bash`, `echo path | while read f`:
    /// the right side of a pipe reads what the left prints.
    fn shell_in_pipeline(&mut self) {
        let list_end = ends_list;
        let toks = self.toks;
        let mut left = 0usize;
        for i in 0..toks.len() {
            match toks[i] {
                Tok::Op(Op::Pipe | Op::PipeBoth) => {}
                Tok::Op(op) if list_end(&Tok::Op(op)) => {
                    left = i + 1;
                    continue;
                }
                _ => continue,
            }
            let right: Vec<&Tok> = toks[i + 1..]
                .iter()
                .take_while(|tok| {
                    !list_end(tok) && !matches!(tok, Tok::Op(Op::Pipe | Op::PipeBoth))
                })
                .collect();
            // the reader may be further down the pipeline, behind `tee`,
            // `cat`, a filter: the text flows through
            let downstream: Vec<&Tok> = toks[i + 1..]
                .iter()
                .take_while(|tok| !list_end(tok))
                .collect();
            let shell = shell_ahead(&right)
                || downstream
                    .iter()
                    .any(|tok| matches!(tok, Tok::Word(word) if INTERPRETERS.contains(&basename(&word.text()))));
            let reader = reader_ahead(&downstream);
            let reads = reader.is_some();
            // `echo a b | xargs …`: what xargs reads was spelled as the
            // echo's words
            if !shell
                && !reads
                && toks[left..i].iter().any(|tok| {
                    matches!(tok, Tok::Word(word) if matches!(
                        basename(&word.text()),
                        "echo" | "printf"
                    ))
                })
            {
                self.static_feed = true;
            }
            if !(shell || reads) {
                left = i + 1;
                continue;
            }
            let left_toks = &toks[left..i];
            // an `echo`/`printf` whose words expand prints what they spell
            // where it stands: the read is filled there
            let expands = left_toks
                .iter()
                .any(|tok| matches!(tok, Tok::Word(word) if word.text().contains('$')));
            // a heredoc opened on the left: its body comes at the line's end
            let heredoc = left_toks
                .iter()
                .any(|tok| matches!(tok, Tok::Op(Op::Heredoc { .. })))
                .then(|| {
                    toks[i + 1..].iter().take(40).find_map(|tok| match tok {
                        Tok::Heredoc(body, _) => Some(body.clone()),
                        _ => None,
                    })
                })
                .flatten();
            // `cat <<< 'cmd' | bash`: the here-string is the text
            let here_string = left_toks
                .iter()
                .position(|tok| matches!(tok, Tok::Op(Op::HereString)))
                .and_then(|at| match left_toks.get(at + 1) {
                    Some(Tok::Word(word)) if word.is_plain() => Some(word.text()),
                    _ => None,
                });
            // what the left prints: a heredoc's body, or an `echo`/`printf`
            let printed = heredoc.or(here_string).or_else(|| {
                let words: Vec<Word> = left_toks
                    .iter()
                    .filter_map(|tok| match tok {
                        Tok::Word(word) => Some(word.clone()),
                        _ => None,
                    })
                    .collect();
                printed(&words, 0, &self.scan.written, &self.scan.vars)
            });
            let Some(text) = printed else {
                left = i + 1;
                continue;
            };
            self.static_feed = true;
            // A left side whose words expand (`echo "cat ${P}" | sh`) is
            // read where the pipeline stands instead, once the variables
            // it names are assigned: `expands` above.
            if shell && !expands {
                self.scan.shell_command(&text, self.cur.clone(), false);
            }
            if let Some(ahead) = reader.filter(|_| !expands) {
                self.pipe_reads.push(Feed {
                    lines: fed_lines(&text, ahead.lines),
                    late: ahead.late,
                });
            }
            left = i + 1;
        }
    }

    /// Whether only redirects stand between the loop's `done` and the
    /// token at `from`: what follows is the loop's own input.
    fn redirects_since(&self, end: usize, from: usize) -> bool {
        let between = &self.toks[(end + 1).min(from)..from];
        between.iter().enumerate().all(|(k, tok)| match tok {
            Tok::Op(op) => op.is_redirect() || *op == Op::ToFile || *op == Op::DupOrFile,
            Tok::Word(_) => {
                k == 0
                    || matches!(between[k - 1], Tok::Op(op) if op.is_redirect() || op == Op::DupOrFile)
            }
            _ => false,
        })
    }

    /// `xargs` runs a command that only prints: what it hands on is text.
    fn xargs_text(&self) -> bool {
        self.xargs_cmd.as_deref().is_some_and(|c| {
            matches!(
                basename(c),
                "yes" | "echo" | "printf" | "true" | "false" | ":"
            )
        })
    }

    /// The command prints text (`echo`, `printf`): its words are no names.
    fn text_program(&self) -> bool {
        self.program
            .as_deref()
            .map(basename)
            .is_some_and(|p| matches!(p, "yes" | "echo" | "printf" | "true" | "false" | ":"))
    }

    /// A shell is the command here, or was named earlier in it.
    fn feeds_shell(&self) -> bool {
        self.interp
            || self.eval.is_some()
            || self
                .program
                .as_deref()
                .is_some_and(|p| INTERPRETERS.contains(&basename(p)))
    }

    /// The separator's effect on the directory in effect.
    fn op(&mut self, op: Op, i: &mut usize) {
        match op {
            Op::ToFile => self.operand = Some(Operand::File),
            Op::DupOrFile => self.operand = Some(Operand::DupOrFile),
            Op::Heredoc { .. } => {
                self.operand = Some(Operand::Delimiter);
                self.heredoc_pending = true;
                self.heredoc_shell = self.feeds_shell();
                // `done <<E`: the body is what the closed loop reads
                self.heredoc_loop = self
                    .last_loop
                    .as_ref()
                    .is_some_and(|closed| self.redirects_since(closed.end, *i - 1));
                // `read c <<E`: the body is what the read takes
                self.heredoc_reader = self.reader.take();
            }
            Op::HereString => self.operand = Some(Operand::HereString),
            // `bash < <(…)`, `source <(…)`: the shell runs what it prints
            Op::Process { input: true }
                if self.feeds_shell()
                    || self
                        .last_loop
                        .as_ref()
                        .is_some_and(|closed| self.redirects_since(closed.end, *i - 1)) =>
            {
                self.proc_start = Some(*i + 1);
                self.proc_at = Some(*i - 1);
                self.proc_feeds_shell = self.feeds_shell();
                self.proc_same_shell = self
                    .program
                    .as_deref()
                    .is_some_and(|p| matches!(basename(p), "source" | "."));
            }
            // inside `case … in`, `|` separates patterns of one arm
            Op::Pipe
                if self
                    .frames
                    .last()
                    .is_some_and(|f| f.kind == FrameKind::Case) =>
            {
                self.case_pattern_next = true
            }
            // each segment of a pipeline runs in a subshell
            Op::Pipe | Op::PipeBoth => {
                // `echo "$x" | while read c`, `echo "cat ${P}" | sh`: what
                // the echo prints, spelled now that its words are expanded
                if self.text_program()
                    && !self.printf_words.is_empty()
                    && self.printf_name.is_none()
                {
                    let downstream: Vec<&Tok> = self.toks[*i..]
                        .iter()
                        .take_while(|tok| !ends_list(tok))
                        .collect();
                    let right: Vec<&Tok> = downstream
                        .iter()
                        .copied()
                        .take_while(|tok| !matches!(tok, Tok::Op(Op::Pipe | Op::PipeBoth)))
                        .collect();
                    let shell = shell_ahead(&right)
                        || downstream.iter().any(|tok| {
                            matches!(tok, Tok::Word(word) if INTERPRETERS.contains(&basename(&word.text())))
                        });
                    let ahead = reader_ahead(&downstream).filter(|ahead| !ahead.late);
                    if shell || ahead.is_some() {
                        let words: Vec<Word> =
                            std::iter::once(plain_word(self.program.as_deref().unwrap_or("echo")))
                                .chain(self.printf_words.iter().map(|text| plain_word(text)))
                                .collect();
                        if let Some(out) =
                            printed(&words, 0, &self.scan.written.clone(), &self.scan.vars)
                        {
                            if shell {
                                self.scan.shell_command(&out, self.cur.clone(), false);
                            }
                            if let Some(ahead) = ahead {
                                self.pipe_reads.push(Feed {
                                    lines: fed_lines(&out, ahead.lines),
                                    late: false,
                                });
                            }
                        }
                    }
                }
                self.end_list();
                self.cur = self.pipe_start.clone();
                self.piped = true;
                self.scan.vars = std::mem::take(&mut self.seg_vars);
                self.seg_vars = self.scan.vars.clone();
                if self.pipe_vars.is_none() {
                    self.pipe_vars = Some(self.scan.vars.clone());
                }
            }
            // a background list runs in a subshell
            Op::Bg => {
                self.end_list();
                self.cur = self.list_start.clone();
                self.after_or = None;
                self.scan.vars = std::mem::take(&mut self.seg_vars);
                self.list_boundary();
            }
            Op::And => {
                self.end_list();
                self.cond_vars = Some(self.scan.vars.clone());
                if self.piped {
                    self.cur = self.pipe_start.clone();
                }
                self.piped = false;
                // past a `||` list, the right side runs where that list left it
                if let Some(taken) = self.after_or.take() {
                    self.cur = taken;
                    self.alt = None;
                }
                self.pipe_start = self.cur.clone();
                self.alt = None;
                self.joined |= self.cur != self.list_start;
                // what follows runs only if this side succeeded
                self.conditional = Some(self.cur.clone());
            }
            Op::Or => {
                self.end_list();
                self.cond_vars = Some(self.scan.vars.clone());
                if self.piped {
                    self.cur = self.pipe_start.clone();
                }
                self.piped = false;
                // the right side runs when the left failed: a `cd` may not have taken
                let taken = self.cur.clone();
                self.cur = self.list_start.clone();
                self.alt = (self.joined && taken != self.cur).then_some(taken.clone());
                self.after_or = Some(taken);
                self.pipe_start = self.cur.clone();
                self.conditional = Some(self.cur.clone());
            }
            Op::Semi | Op::Newline => {
                self.end_list();
                // what a conditional or a pipeline assigned may not stand
                if let Some(vars) = self.cond_vars.take() {
                    self.scan.vars = vars;
                } else if self.piped
                    && let Some(vars) = self.pipe_vars.take()
                {
                    self.scan.vars = vars;
                }
                if self.piped {
                    self.cur = self.pipe_start.clone();
                }
                // past a `||` list, the command stands where the left side left it
                if let Some(taken) = self.after_or.take() {
                    self.cur = taken;
                }
                self.list_boundary();
                // inside `case … in`, `;;` (or `;&`) ends an arm: a pattern
                // follows; a `;` alone separates its commands
                if matches!(self.toks.get(*i), Some(Tok::Op(Op::Semi | Op::Bg)))
                    && self
                        .frames
                        .last()
                        .is_some_and(|f| f.kind == FrameKind::Case)
                {
                    self.case_pattern_next = true;
                }
            }
            Op::Open => {
                // a `case` pattern may open with `(`: it opens nothing
                if self
                    .frames
                    .last()
                    .is_some_and(|f| f.kind == FrameKind::Case)
                    && matches!(
                        self.toks.get(i.wrapping_sub(2)),
                        Some(Tok::Word(word)) if word.text() == "in"
                    )
                    || self
                        .frames
                        .last()
                        .is_some_and(|f| f.kind == FrameKind::Case)
                        && self.case_pattern_next
                {
                    self.case_pattern_next = true;
                    return;
                }
                // `name ()`: a function definition's parentheses open nothing
                if self.func == 2 && matches!(self.toks.get(*i), Some(Tok::Op(Op::Close))) {
                    self.func = 0;
                    self.function_body = true;
                    *i += 1;
                    // the body opens with the `{` that follows
                    self.fn_body_at = Some(*i + 1);
                    return;
                }
                self.end_list();
                // `name() ( … )`: the body is a subshell, read at the call
                if self.function_body {
                    self.fn_body_at = Some(*i);
                }
                self.push_frame(FrameKind::Paren, None, *i - 1);
                self.list_boundary();
            }
            Op::Dup | Op::Process { .. } => {}
            Op::Close => {
                self.end_list();
                if let Some(start) = self.proc_start.take()
                    && start < *i
                {
                    let words: Vec<Word> = self.toks[start..*i - 1]
                        .iter()
                        .filter_map(|tok| match tok {
                            Tok::Word(word) => Some(word.clone()),
                            _ => None,
                        })
                        .collect();
                    let body = self.toks[start..*i - 1].iter().find_map(|tok| match tok {
                        Tok::Heredoc(body, true) => Some(body.clone()),
                        _ => None,
                    });
                    let proc_at = self.proc_at.take();
                    if let Some(out) =
                        body.or_else(|| printed(&words, 0, &self.scan.written, &self.scan.vars))
                    {
                        let same = self.proc_same_shell;
                        if self.proc_feeds_shell {
                            let left = self.scan.shell_command(&out, self.cur.clone(), same);
                            // `source` runs in this shell
                            if same {
                                self.cur = left;
                            }
                        } else if let Some(closed) = self.last_loop.take().filter(|closed| {
                            proc_at.is_some_and(|at| self.redirects_since(closed.end, at))
                        }) && let Some(reader) = closed.reader.clone()
                        {
                            // `while read f; do …; done < <(…)`: the loop's read
                            // takes what it prints; the body is read again
                            let lines: Vec<String> = out.lines().map(str::to_string).collect();
                            self.read_text(&reader, &lines, Some(&closed), false);
                        }
                    }
                }
                // a `case` pattern's `)` closes nothing
                if self
                    .frames
                    .last()
                    .is_some_and(|f| f.kind == FrameKind::Paren)
                    && let Some(frame) = self.frames.pop()
                {
                    self.cur = frame.cur;
                    self.list_start = frame.list_start;
                    self.pipe_start = frame.pipe_start;
                    self.piped = frame.piped;
                    // a subshell's directories, variables, options and
                    // functions stay inside it
                    self.alts.truncate(frame.alts);
                    self.cdable = frame.cdable;
                    self.scan.vars = frame.vars.unwrap_or_default();
                    self.scan.deferred = frame.deferred.unwrap_or_default();
                    let definition = frame.function.is_some();
                    if let Some((name, start)) = frame.function
                        && start < *i
                    {
                        self.scan.out.truncate(frame.out_len);
                        let body = self.toks[start..*i - 1].to_vec();
                        self.scan.deferred.insert(name, body);
                    }
                    // the subshell that closed, for the input that may follow its `)`
                    if !definition {
                        self.last_loop = self.last_reader.clone().map(|reader| Closed {
                            body: self.toks[frame.open_at + 1..*i - 1].to_vec(),
                            end: *i - 1,
                            until: None,
                            iterations: None,
                            list: None,
                            reader: Some(reader),
                            condition: false,
                            paren: true,
                            for_loop: false,
                            function: false,
                        });
                    }
                }
                self.list_boundary();
            }
        }
    }

    /// A new list of commands begins here.
    fn list_boundary(&mut self) {
        self.conditional = None;
        self.seg_vars = self.scan.vars.clone();
        self.piped = false;
        self.list_start = self.cur.clone();
        self.pipe_start = self.cur.clone();
        self.alt = None;
        self.joined = false;
    }

    /// One more directory the command may run in.
    fn maybe_alt(&mut self, dir: PathBuf) {
        if dir != self.cur && !self.alts.contains(&dir) {
            self.alts.push(dir);
        }
    }

    fn push_frame(&mut self, kind: FrameKind, until: Option<bool>, open_at: usize) {
        let function = std::mem::take(&mut self.function_body);
        self.frames.push(Frame {
            kind,
            until,
            open_at,
            function: function.then(|| {
                (
                    self.fn_name.take().unwrap_or_default(),
                    self.fn_body_at.take().unwrap_or(0),
                )
            }),
            out_len: self.scan.out.len(),
            cur: self.cur.clone(),
            list_start: self.list_start.clone(),
            pipe_start: self.pipe_start.clone(),
            piped: self.piped,
            alts: self.alts.len(),
            vars: Some(self.scan.vars.clone()),
            cdable: self.cdable,
            deferred: Some(self.scan.deferred.clone()),
        });
    }

    /// A separator: what the command left pending is settled — a `cd`
    /// alone goes home, an `ln -s` leaves its symlink, `eval` runs what it
    /// collected — and the next command word is awaited.
    fn end_list(&mut self) {
        if let Some(cd) = self.cd.take()
            && !cd.pushd
            && !cd.no_cd
            && let Some(home) = self.scan.home.clone()
        {
            self.cur = home;
        }
        if let Some(parts) = self.eval.take()
            && !parts.is_empty()
        {
            // `eval` runs in this shell: where its `cd` leaves is where the
            // command stands, and its stack is the stack
            self.cur = self.scan.command(&parts.join(" "), self.cur.clone());
            self.oldpwd = std::mem::take(&mut self.scan.left_oldpwd);
            self.pushed = std::mem::take(&mut self.scan.left_pushed);
        }
        if let Some(ln) = self.ln.take()
            && ln.symlink
            && (ln.operands.len() >= 2 || (ln.dir.is_some() && !ln.operands.is_empty()))
        {
            // `ln -s -t DIR TARGETS`: each link is DIR's, named after its target
            let pairs: Vec<(String, String)> = match &ln.dir {
                Some(dir) => ln
                    .operands
                    .iter()
                    .map(|target| (format!("{dir}/{}", basename(target)), target.clone()))
                    .collect(),
                None => {
                    let n = ln.operands.len();
                    vec![(ln.operands[n - 1].clone(), ln.operands[n - 2].clone())]
                }
            };
            for (link, target) in pairs {
                // a relative target is read from the link's directory, as the kernel reads it
                if let Some(link) = spelled_path(&link, &ln.cwd, self.scan.home.as_deref()) {
                    let link = lexical(&link);
                    let target = if Path::new(&target).is_absolute() {
                        PathBuf::from(target)
                    } else if ln.relative {
                        lexical(&ln.cwd.join(target))
                    } else {
                        lexical(&link.parent().unwrap_or(Path::new("")).join(target))
                    };
                    self.scan.aliases.push((link, target));
                }
            }
        }
        // a package manager's command is over: where it installs is spelled
        if let Some(pkg) = self.pkg.take() {
            pkg.written(self);
        }
        self.program = None;
        self.operand = None;
        self.time = false;
        self.interp = false;
        self.interp_value = false;
        self.script_arg = false;
        self.script_value = false;
        self.builtin_prefix = false;
        self.prefix_name = None;
        self.lookup_only = false;
        // what `printf -v d …` assigns, and what `echo '…' > s.sh` writes:
        // a shell handed that file later runs it
        if !self.printf_words.is_empty() {
            let words: Vec<Word> = std::iter::once(plain_word("printf"))
                .chain(self.printf_words.drain(..).map(|text| plain_word(&text)))
                .collect();
            if let Some(out) = printed(&words, 0, &self.scan.written.clone(), &self.scan.vars) {
                match self.printf_name.take() {
                    Some(name) => self.remember(&name, &out, false),
                    None => {
                        if let Some(target) = self.redirect_target.take() {
                            self.scan.written.insert(target, out);
                        }
                    }
                }
            }
        }
        self.printf_words.clear();
        if !self.heredoc_pending {
            self.redirect_target = None;
        }
        // `set -- a b`: the positional parameters
        if let Some(args) = self.set_args.take() {
            for (n, arg) in args.iter().enumerate() {
                self.remember(&format!("{}", n + 1), arg, false);
            }
            self.remember("@", &args.join("\n"), false);
            self.remember("*", &args.join(" "), false);
        }
        self.printf_v = false;
        self.declare_n = false;
        self.shopt_set = false;
        self.find_roots = false;
        self.prefix_value = false;
        self.prefix_takes_value = false;
        self.prefix_dir = false;
        self.ssh_option = false;
        self.env_s = false;
        self.pattern_next = false;
        self.in_for_list = false;
        self.echo_piped = false;
        // a `read` fed by a pipeline: its names are known now, and the lines
        // stay for the loop whose condition the read is
        self.pending_fed = None;
        if let Some(reader) = self.reader.take() {
            self.last_reader = Some(reader.clone());
            // behind a file's lines, the read takes the file's: nothing known
            if let Some(feed) = self.pipe_reads.first().cloned() {
                self.pipe_reads.remove(0);
                if feed.late {
                    self.forget(&reader);
                } else {
                    self.fill_read(&reader, &feed.lines);
                }
                self.pending_fed = Some(feed);
            }
        }
        self.read_value = false;
        self.search_roots = false;
        self.saw_dash_m = false;
        self.in_exec = false;
        self.cmake_e = false;
        self.pattern_given = false;
        self.pattern_seen = false;
        self.git_sub = None;
        self.git_refs = false;
        self.mount_next = false;
        self.archive = None;
        self.docker_sub = None;
        self.xargs_cmd = None;
        self.xargs_replace = None;
        self.exec_cmd = None;
        self.in_exec = false;
        self.bare_operands = false;
        self.mkdir_p = false;
        self.message_next = false;
    }

    /// `{`, `if`, `while`…: the lists inside are its own; its `cd` stays
    /// in this shell.
    fn open_compound(&mut self, until: Option<bool>, open_at: usize) {
        self.open_kind(FrameKind::Group, until, open_at);
    }

    fn open_kind(&mut self, kind: FrameKind, until: Option<bool>, open_at: usize) {
        self.end_list();
        self.push_frame(kind, until, open_at);
        self.list_boundary();
        // the body may never run — a brace group's always does
        if kind != FrameKind::Brace {
            self.conditional = Some(self.cur.clone());
        }
    }

    /// `}` ends a body that begins at `end`: the tokens before it are a
    /// definition's body.
    fn close_compound(&mut self, end: usize) {
        self.unset_f = false;
        self.end_list();
        let do_ = if matches!(self.toks.get(end), Some(Tok::Word(word)) if word.text() == "done") {
            self.do_stack.pop()
        } else {
            None
        };
        // the compound that closes, for the input that may follow its closing word
        let closed = self
            .frames
            .last()
            .filter(|f| f.kind != FrameKind::Paren)
            .map(|frame| {
                let list = do_
                    .as_ref()
                    .and_then(|d| d.list.clone())
                    .filter(|(_, words)| !words.iter().any(|word| has_glob(word)));
                Closed {
                    body: self.toks[do_.as_ref().map_or(frame.open_at + 1, |d| d.at + 1)..end]
                        .to_vec(),
                    end,
                    until: frame.until,
                    iterations: list.as_ref().map(|(_, words)| words.len()),
                    list,
                    for_loop: do_.as_ref().is_some_and(|d| d.for_loop),
                    reader: do_
                        .as_ref()
                        .and_then(|d| d.condition.clone())
                        .or_else(|| self.last_reader.clone()),
                    condition: do_.as_ref().is_some_and(|d| d.condition.is_some()),
                    paren: false,
                    function: false,
                }
            });
        if let Some(do_) = do_ {
            // the other words of a `for` list: the body is read for each
            if let Some((var, words)) = do_.list.clone().filter(|(_, words)| words.len() > 1) {
                let body = self.toks[do_.at + 1..end].to_vec();
                let outer = self.scan.vars.clone();
                for word in words.iter().skip(1) {
                    self.remember(&var, word, false);
                    let _ = Stream::new(self.scan, &body, self.cur.clone()).run();
                }
                self.scan.vars = outer;
            }
            // a pipeline feeds the `read` of the condition, and no redirect
            // of the loop's own follows: those lines are its input
            let redirected = matches!(
                self.toks.get(end + 1),
                Some(Tok::Op(op)) if op.is_redirect()
                    || matches!(op, Op::ToFile | Op::DupOrFile | Op::HereString | Op::Process { .. })
            );
            let fed = do_.fed.filter(|_| !redirected);
            if let (Some(feed), Some(closed)) = (fed, closed.as_ref())
                && let Some(reader) = closed.reader.clone()
            {
                self.read_text(&reader, &feed.lines, Some(closed), feed.late);
                self.last_loop = None;
            } else {
                self.last_loop = closed;
            }
        } else {
            self.last_loop = closed;
        }
        if self
            .frames
            .last()
            .is_some_and(|f| f.kind != FrameKind::Paren)
            && let Some(frame) = self.frames.pop()
        {
            self.list_start = frame.list_start;
            self.pipe_start = frame.pipe_start;
            self.piped = frame.piped;
            self.alt = None;
            self.conditional = None;
            // a definition's body did not run: what its reading seemed to
            // touch is kept for a call, and its variables wait for one too
            let inside = std::mem::replace(&mut self.cur, frame.cur);
            if let Some((name, start)) = frame.function {
                self.scan.out.truncate(frame.out_len);
                self.alts.truncate(frame.alts);
                self.scan.vars = frame.vars.clone().unwrap_or_default();
                self.scan.deferred = frame.deferred.clone().unwrap_or_default();
                let body = self.toks[start..end.min(self.toks.len())].to_vec();
                // the read its body holds: a call's here-string is its input
                if let Some(reader) = self.last_reader.clone() {
                    self.scan.deferred_reads.insert(name.clone(), reader);
                }
                self.scan.deferred.insert(name, body);
            } else if frame.kind == FrameKind::Brace {
                // a brace group always runs: the command stands where it left
                self.cur = inside;
                self.alts.truncate(frame.alts);
            } else {
                // any other body may not have run: the command stands
                // either where it began or where the body left, and what it
                // assigned is not known to stand
                self.maybe_alt(inside);
                self.scan.vars = frame.vars.unwrap_or_default();
                self.scan.deferred = frame.deferred.unwrap_or_default();
            }
        }
    }

    /// `NAME=value`, and `NAME+=value`: what `$NAME` spells from now on.
    fn remember(&mut self, name: &str, value: &str, append: bool) {
        let joined = if append {
            format!(
                "{}{value}",
                self.scan.vars.get(name).cloned().unwrap_or_default()
            )
        } else {
            value.to_string()
        };
        self.scan.vars.insert(name.to_string(), joined);
    }

    fn word(&mut self, word: &Word, next: usize) {
        // `~name/…` unquoted: the shell expands it through the passwd
        // database, and the scan cannot know the directory it names.
        if let Some(Part::Text {
            text: run,
            quoted: false,
        }) = word.parts.first()
            && let Some(name) = run.strip_prefix('~')
            && name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            self.scan
                .unreadable
                .get_or_insert_with(|| run.split('/').next().unwrap_or(run).to_string());
        }
        for script in word.scripts() {
            self.scan.sub_command(script, self.cur.clone());
        }
        // `$(pwd)`, `` `pwd` `` and what an `echo` prints are spelled into the word;
        // a word that is only a substitution hands what it prints to word splitting
        let mut pieces: Vec<(String, bool)> = Vec::new();
        let mut unknown = false;
        let printed = word.parts.len() == 1 && matches!(word.parts[0], Part::Script(_));
        for part in &word.parts {
            match part {
                Part::Text { text: run, quoted } => pieces.push((run.clone(), *quoted)),
                Part::Script(body) => match static_output(body, 0, &self.scan.written) {
                    Some(out) => {
                        if printed && !self.text_program() {
                            self.scan.command(&out, self.cur.clone());
                        }
                        pieces.push((out, true));
                    }
                    None if is_pwd(body) => pieces.push(("$PWD".to_string(), true)),
                    None => unknown = true,
                },
            }
        }
        self.expand_unknown = false;
        let (text, fields) = self.expand_word(&pieces);
        let unknown = unknown || self.expand_unknown;
        // `${PWD:0:$(…)}\/secret\/x`: the part the scan cannot spell is any
        // directory; what follows it is read
        if unknown
            && text.contains("PWD")
            && let Some((_, tail)) = text.split_once('/')
            && nested(&format!("x/{tail}"))
        {
            self.spell(&format!("*/{tail}"), false);
        }
        // `find`: an option, a paren or a `!` begins its expression — the
        // options `-L`, `-H`, `-O…` and `-D…` come before the roots
        if self.program.as_deref() == Some("find")
            && text.starts_with(['-', '(', '!'])
            && !matches!(text.as_str(), "-L" | "-H")
            && !text.starts_with("-O")
            && !text.starts_with("-D")
        {
            self.find_roots = false;
        }
        if let Some(operand) = self.operand.take() {
            match operand {
                Operand::File if !text.is_empty() && !self.in_test => {
                    self.spell(&text, false);
                    self.redirect_target =
                        spelled_path(&text, &self.cur, self.scan.home.as_deref())
                            .map(|p| lexical(&p));
                }
                Operand::DupOrFile if !is_fd(&text) && !self.in_test => self.spell(&text, false),
                Operand::DirFlag if text == "-" || !text.starts_with('-') => {
                    self.spell(&text, false);
                    if let Some(ln) = self.ln.as_mut() {
                        ln.dir = Some(text.clone());
                    }
                }
                Operand::Script if text == "--" => self.operand = Some(Operand::Script),
                Operand::Script => {
                    self.scan.shell_command(&text, self.cur.clone(), false);
                    // `xargs -I{} sh -c 'cat {}/x'`: the names fill the script
                    if let Some(replace) = self.xargs_replace.clone() {
                        let filled = text.replace(&replace, "*");
                        self.scan.shell_command(&filled, self.cur.clone(), false);
                    }
                }
                Operand::HereString => {
                    if self.feeds_shell() {
                        let same = self
                            .program
                            .as_deref()
                            .is_some_and(|p| matches!(basename(p), "source" | "."));
                        self.scan.shell_command(&text, self.cur.clone(), same);
                    } else if self
                        .program
                        .as_deref()
                        .is_some_and(|p| basename(p) == "xargs")
                        && !self.xargs_text()
                    {
                        // `xargs cat <<< "$d"`: the text is the names it reads
                        for name in
                            path_names(&text, word, self.program.as_deref(), &self.cur, false)
                        {
                            self.spell(&name, word.glob_is_quoted());
                        }
                    } else {
                        // the text is what a `read` reads: the one of this
                        // command, or the one of the compound whose closing
                        // word only redirects precede — its body is read again
                        let closeable = self
                            .last_loop
                            .as_ref()
                            .is_some_and(|closed| self.redirects_since(closed.end, next - 2));
                        let closed = if closeable {
                            self.last_loop.take()
                        } else {
                            None
                        };
                        let reader = self
                            .reader
                            .take()
                            .or_else(|| closed.as_ref().and_then(|closed| closed.reader.clone()));
                        let lines: Vec<String> = text.lines().map(str::to_string).collect();
                        if let Some(reader) = reader {
                            match closed {
                                Some(closed) => {
                                    self.read_text(&reader, &lines, Some(&closed), false)
                                }
                                None => self.fill_read(&reader, &lines),
                            }
                        }
                    }
                }
                Operand::File | Operand::DupOrFile | Operand::DirFlag | Operand::Delimiter => {}
            }
            return;
        }
        // `2>`, `0<`: the descriptor number before a redirect names nothing
        if !text.is_empty()
            && text.bytes().all(|b| b.is_ascii_digit())
            && matches!(self.toks.get(next), Some(Tok::Op(op)) if op.is_redirect())
        {
            return;
        }
        // the target of a `cd`
        if let Some(state) = self.cd.as_mut() {
            if text.starts_with('-') && text.len() > 1 {
                if state.pushd && text.contains('n') {
                    state.no_cd = true;
                }
                if text.contains('P') {
                    state.physical = true;
                }
                return;
            }
            let Some(state) = self.cd.take() else {
                return;
            };
            if !state.no_cd {
                self.change_dir(&text, state.pushd, state.physical, unknown);
            }
            return;
        }
        // a `case` pattern: compared, never opened
        if self.case_pattern_next && text != "esac" {
            self.case_pattern_next = false;
            return;
        }
        if self.func == 1 {
            self.func = 2;
            self.fn_name = Some(text.clone());
            return;
        }
        if self.func == 2 && text == "{" {
            self.func = 0;
            self.function_body = true;
            self.fn_body_at = Some(next);
            self.open_compound(None, next - 1);
            return;
        }
        self.func = 0;
        // `time -p cmd`, `sudo -u user cmd`
        if (self.time || self.builtin_prefix) && text.starts_with('-') {
            if self.prefix_takes_value && PREFIX_VALUE_FLAGS.contains(&text.as_str()) {
                self.prefix_value = true;
                self.prefix_dir = self.prefix_name.as_deref() == Some("env") && text == "-C";
            }
            if self.prefix_name.as_deref() == Some("env") && text == "-S" {
                self.env_s = true;
            }
            // `env --chdir=DIR`: the command runs in DIR
            if self.prefix_name.as_deref() == Some("env")
                && let Some((flag, value, _)) = assignment(&text)
                && flag == "--chdir"
            {
                self.change_dir(value, false, false, false);
            }
            // `command -v cd`: looked up, not run
            if self.prefix_name.as_deref() == Some("command")
                && !text.starts_with("--")
                && text[1..].contains(['v', 'V'])
            {
                self.lookup_only = true;
            }
            return;
        }
        if std::mem::take(&mut self.env_s) {
            self.scan.shell_command(&text, self.cur.clone(), false);
            self.program = Some(text.clone());
            return;
        }
        if self.prefix_value {
            self.prefix_value = false;
            if std::mem::take(&mut self.prefix_dir) {
                self.change_dir(&text, false, false, false);
            }
            return;
        }
        self.time = false;
        self.builtin_prefix = false;
        if self.lookup_only {
            self.lookup_only = false;
            self.program = Some(text.clone());
            return;
        }
        // `$c` with `c='cat secret/x'`: the whitespace an unquoted expansion
        // brings makes fields of the word, each a word of its own (an
        // assignment keeps its value whole, a comparison splits nothing)
        if fields.len() > 1
            && !self.in_test
            && !self.script_arg
            && !(word.bare_start && assignment(&word.text()).is_some())
        {
            for field in fields {
                self.word(&plain_word(&field), next);
            }
            return;
        }
        // the command word, behind the words that precede it
        if self.program.is_none() {
            match text.as_str() {
                "function" => self.func = 1,
                "time" => self.time = true,
                "for" => {
                    self.open_compound(None, next - 1);
                    self.loop_next = true;
                }
                "select" => {
                    self.open_compound(None, next - 1);
                    self.loop_next = true;
                    self.selecting = true;
                }
                "{" => self.open_kind(FrameKind::Brace, None, next - 1),
                "if" => self.open_compound(None, next - 1),
                "while" => self.open_compound(Some(false), next - 1),
                "until" => self.open_compound(Some(true), next - 1),
                "case" => self.open_kind(FrameKind::Case, None, next - 1),
                "}" | "done" | "esac" | "fi" => self.close_compound(next - 1),
                prefix if PREFIXES.contains(&prefix) => {
                    self.builtin_prefix = true;
                    self.prefix_name = Some(text.clone());
                    self.prefix_takes_value = matches!(prefix, "sudo" | "doas" | "nice" | "env");
                }
                "do" => {
                    self.loop_var = None;
                    self.in_for_list = false;
                    // a `for`: the words of its list, an iteration each
                    let for_loop = self.for_var.is_some() && !self.selecting;
                    let list = self
                        .for_var
                        .take()
                        .filter(|_| for_loop)
                        .map(|var| (var, std::mem::take(&mut self.for_words)));
                    self.selecting = false;
                    // a pipeline fed the read of the condition: the lines are
                    // the loop's, read at its `done` — the body is read again
                    let fed = self.pending_fed.take();
                    if fed.is_some()
                        && let Some(reader) = self.last_reader.clone()
                    {
                        self.forget(&reader);
                    }
                    self.do_stack.push(Do {
                        at: next - 1,
                        condition: self.last_reader.clone(),
                        fed,
                        list,
                        for_loop,
                    });
                    self.for_words.clear();
                }
                "!" | "]]" | "then" | "elif" | "else" | "in" | "coproc" => {}
                _ => {
                    // `./s.sh`, `. s.sh`: a script the command wrote runs as written
                    self.run_written(&text, text == "." || text == "source");
                    // the variable a `for` loop assigns
                    if self.loop_next {
                        self.loop_next = false;
                        self.loop_var = Some(text.clone());
                        self.loop_set = false;
                        self.program = Some(text.clone());
                        return;
                    }
                    // `name ()`: a function definition names no command
                    if matches!(self.toks.get(next), Some(Tok::Op(Op::Open)))
                        && matches!(self.toks.get(next + 1), Some(Tok::Op(Op::Close)))
                    {
                        self.func = 2;
                        self.fn_name = Some(text.clone());
                        return;
                    }
                    // a function defined here runs its body where it is called,
                    // with the words that follow as its positional parameters
                    let child = self.builtin_prefix
                        && matches!(
                            self.prefix_name.as_deref(),
                            Some("sudo" | "doas" | "env" | "nohup" | "nice")
                        );
                    if !child
                        && !self.scan.active.contains(&text)
                        && let Some(body) = self.scan.deferred.get(&text).cloned()
                    {
                        self.program = Some(text.clone());
                        let from = self.cur.clone();
                        let same_shell =
                            !self.piped && !self.frames.iter().any(|f| f.kind == FrameKind::Paren);
                        let outer = self.scan.vars.clone();
                        let args: Vec<String> = self.toks[next..]
                            .iter()
                            .take_while(|tok| {
                                !matches!(
                                    tok,
                                    Tok::Op(
                                        Op::Semi
                                            | Op::Newline
                                            | Op::And
                                            | Op::Or
                                            | Op::Bg
                                            | Op::Pipe
                                            | Op::PipeBoth
                                            | Op::Open
                                            | Op::Close
                                    )
                                )
                            })
                            .filter_map(|tok| match tok {
                                Tok::Word(word) if !word.text().starts_with('-') => {
                                    Some(word.text())
                                }
                                _ => None,
                            })
                            .collect();
                        for (n, arg) in args.iter().enumerate() {
                            self.remember(&format!("{}", n + 1), arg, false);
                        }
                        // `"$@"` is each argument, `"$*"` them joined
                        self.remember("@", &args.join("\n"), false);
                        self.remember("*", &args.join(" "), false);
                        self.scan.active.push(text.clone());
                        let left = Stream::new(self.scan, &body, from).run();
                        self.scan.active.pop();
                        // a call in a pipeline or the background runs in a subshell
                        if same_shell {
                            self.cur = left;
                            self.oldpwd = std::mem::take(&mut self.scan.left_oldpwd);
                            self.pushed = std::mem::take(&mut self.scan.left_pushed);
                        } else {
                            self.scan.vars = outer;
                        }
                        // a here-string after the call is the function's input:
                        // its body is read again for it
                        if let Some(reader) = self.scan.deferred_reads.get(&text).cloned() {
                            self.last_loop = Some(Closed {
                                body,
                                end: next - 1,
                                until: None,
                                iterations: None,
                                list: None,
                                for_loop: false,
                                reader: Some(reader),
                                condition: false,
                                paren: false,
                                function: true,
                            });
                        }
                        return;
                    }
                    // `NAME=(a b)`: an array; its first element is what `$NAME` spells
                    if word.bare_start
                        && let Some((name, _, _)) = assignment(&text)
                        && text.ends_with('=')
                        && matches!(self.toks.get(next), Some(Tok::Op(Op::Open)))
                    {
                        let (elements, end) = array_elements(self.toks, next);
                        let first = elements.first().cloned().unwrap_or_default();
                        self.scan.vars.insert(name.to_string(), first.clone());
                        self.scan.vars.insert(format!("{name}[0]"), first);
                        // the elements, one per line: `${NAME[2]}` finds its own
                        self.scan
                            .vars
                            .insert(format!("{name}[@]"), elements.join("\n"));
                        for element in &elements {
                            for spelled in value_names(element, false, None) {
                                self.spell(&spelled, false);
                            }
                        }
                        self.skip = Some((next, end));
                        return;
                    }
                    // `NAME=value cmd`: the value may name a path, and `$NAME` spells it later
                    if word.bare_start
                        && let Some((name, value, append)) = assignment(&text)
                    {
                        self.remember(name, value, append);
                        return;
                    }
                    // a command spelled with a directory is a file too
                    if path_shaped(&text) || nested(&text) {
                        self.spell(&text, word.glob_is_quoted());
                    }
                    self.start_program(&text, next);
                }
            }
            return;
        }
        // an argument
        // a package manager reads its options and its subcommand here first
        if let Some(mut pkg) = self.pkg.take() {
            let read = pkg.word(self, &text, next);
            self.pkg = Some(pkg);
            if read {
                return;
            }
        }
        if self.in_test {
            if text == "]]" {
                self.in_test = false;
                self.test_pattern = false;
                return;
            }
            if self.test_pattern {
                self.test_pattern = false;
                return;
            }
            if matches!(text.as_str(), "==" | "!=" | "=~") {
                self.test_pattern = true;
                return;
            }
            // `[[ a < b ]]`: the left side of a comparison is no file either
            if matches!(self.toks.get(next), Some(Tok::Op(Op::ToFile))) {
                return;
            }
        }
        if self.script_arg {
            // `watch -n 2 '…'`: the interval is a value, not the command
            if self
                .program
                .as_deref()
                .is_some_and(|p| basename(p) == "watch")
                && matches!(text.as_str(), "-n" | "--interval")
            {
                self.script_value = true;
                return;
            }
            if text.starts_with('-') {
                return;
            }
            if std::mem::take(&mut self.script_value) {
                return;
            }
            self.script_arg = false;
            self.scan.command(&text, self.cur.clone());
            return;
        }
        if let Some(parts) = self.eval.as_mut() {
            parts.push(text.clone());
            return;
        }
        if self.interp_value {
            self.interp_value = false;
            return;
        }
        // `bash s.sh`: a non-option word of a shell is the script it runs —
        // one the command wrote runs as written
        if self.interp
            && !text.starts_with(['-', '+'])
            && !matches!(
                self.program.as_deref().map(basename),
                Some("su" | "runuser")
            )
        {
            self.run_written(&text, false);
        }
        let program = self.program.as_deref().map(basename);
        // `git restore --source REV`: the value is a reference
        if program == Some("git")
            && GIT_REF_FLAGS.contains(&text.as_str())
            && self.git_sub.as_deref() == Some("restore")
        {
            self.pattern_next = true;
            return;
        }
        // `pip -w DIR`, `ssh -o Opt=VALUE`: a directory, or a file in the value
        if program.is_some_and(|p| matches!(p, "pip" | "pip3"))
            && matches!(text.as_str(), "-w" | "--wheel-dir")
        {
            self.operand = Some(Operand::DirFlag);
            return;
        }
        if program == Some("ssh") && matches!(text.as_str(), "-F" | "-i") {
            self.operand = Some(Operand::File);
            return;
        }
        if program == Some("ssh") && text == "-o" {
            self.ssh_option = true;
            return;
        }
        if program == Some("ssh") && std::mem::take(&mut self.ssh_option) {
            if let Some((_, value, _)) = assignment(&text) {
                for name in value_names(value, false, program) {
                    self.spell(&name, false);
                }
            }
            return;
        }
        // another machine or a container: what it mounts is here, the rest is not
        if program.is_some_and(|p| REMOTE.contains(&p)) {
            let container = program.is_some_and(|p| matches!(p, "docker" | "podman"));
            if container && self.operand.is_none() {
                // its subcommand, then the options of `run`/`exec` that are here
                if self.docker_sub.is_none() && !text.starts_with('-') {
                    self.docker_sub = Some(text.clone());
                    return;
                }
                if matches!(
                    self.docker_sub.as_deref(),
                    Some("run" | "exec" | "create" | "cp")
                ) {
                    if text == "-c" && self.docker_sub.as_deref() != Some("cp") {
                        self.operand = Some(Operand::Script);
                        return;
                    }
                    if matches!(text.as_str(), "-o" | "--output") {
                        self.operand = Some(Operand::File);
                        return;
                    }
                    // `docker cp secret/a.txt app:/tmp/`: the side without a container
                    if self.docker_sub.as_deref() == Some("cp") && !text.contains(':') {
                        for name in path_names(&text, word, Some("cp"), &self.cur, false) {
                            self.spell(&name, word.glob_is_quoted());
                        }
                        if is_bare_name(&text) {
                            self.spell(&text, false);
                        }
                        return;
                    }
                }
            }
            if MOUNT_FLAGS.contains(&text.as_str()) {
                self.mount_next = true;
            } else if self.mount_next
                || assignment(&text).is_some_and(|(f, _, _)| MOUNT_FLAGS.contains(&f))
            {
                // `docker run -v "$PWD/secret":/x`, `--mount type=bind,src=…`:
                // the host side, spelled as the shell would
                self.mount_next = false;
                let value = assignment(&text).map_or(text.as_str(), |(_, value, _)| value);
                let host = value
                    .split_once(':')
                    .map_or(value, |(host, _)| host)
                    .to_string();
                let host = self.expand(&host);
                for name in value_names(&host, word.glob_is_quoted(), None) {
                    self.spell(&name, word.glob_is_quoted());
                }
                let mut rest = value;
                while let Some(at) = rest.find("src=") {
                    let after = &rest[at + 4..];
                    let src: String = after.chars().take_while(|c| *c != ',').collect();
                    let src = self.expand(&src);
                    for name in value_names(&src, false, None) {
                        self.spell(&name, false);
                    }
                    rest = after;
                }
            }
            return;
        }
        if self.interp {
            if text.starts_with(['-', '+']) {
                let bare = text.trim_start_matches(['-', '+']);
                // an option that takes a value: the value is no script
                if matches!(text.as_str(), "-o" | "+o" | "-O" | "+O")
                    || matches!(
                        bare,
                        "rcfile" | "init-file" | "t" | "T" | "u" | "user" | "w"
                    )
                {
                    self.interp_value = true;
                } else if !text.starts_with("--") && text.contains('c') {
                    self.operand = Some(Operand::Script);
                }
                return;
            }
            // a non-option word ends the options — for `su` it is the user,
            // and `-c` may still follow
            if !matches!(
                self.program.as_deref().map(basename),
                Some("su" | "runuser")
            ) {
                self.interp = false;
            } else {
                return;
            }
        }
        // a shell named anywhere (`sudo sh -c`, `find -exec sh -c`) takes a
        // script — `.` is the `source` builtin only as the command itself
        // a shell's name that spells a file (`pip wheel ./sh`, `cp -r dash
        // dist/`) is the file: it hands no script
        if INTERPRETERS.contains(&basename(&text))
            && program.is_some()
            && (path_shaped(&text) || nested(&text))
        {
            for name in path_names(&text, word, program, &self.cur, false) {
                self.spell(&name, word.glob_is_quoted());
            }
            return;
        }
        if INTERPRETERS.contains(&basename(&text)) && !(text == "." && program.is_some()) {
            if basename(&text) == "eval" {
                self.eval = Some(Vec::new());
            } else {
                self.interp = true;
            }
            // behind another command, the name may be a path it reads
            // (`cp -a secret/. out/`, `cp -r dash out/`)
            if program.is_some() {
                for name in path_names(&text, word, program, &self.cur, false) {
                    self.spell(&name, word.glob_is_quoted());
                }
            }
            return;
        }
        if program == Some("cmake") {
            if text == "-E" {
                self.cmake_e = true;
                return;
            }
            if self.cmake_e && text == "chdir" {
                self.cmake_e = false;
                self.cd = Some(Cd {
                    pushd: false,
                    no_cd: false,
                    physical: false,
                });
                self.program = None;
                return;
            }
        }
        // git names references (`git branch build/ci`), which are no files
        if program == Some("git") {
            if self.git_sub.is_none() && !text.starts_with('-') {
                self.git_sub = Some(text.clone());
                if GIT_REFS.contains(&text.as_str()) {
                    self.git_refs = true;
                }
                // `git add .`, `git rm -r dir`: paths, bare ones included
                if matches!(
                    text.as_str(),
                    "add" | "rm" | "mv" | "clean" | "init" | "restore" | "apply" | "archive"
                ) {
                    self.git_refs = true;
                }
                return;
            } else if matches!(text.as_str(), "-b" | "-B" | "-c" | "-C")
                && matches!(
                    self.git_sub.as_deref(),
                    Some("checkout" | "switch" | "worktree")
                )
            {
                self.git_refs = true;
            }
        }
        // `for f in a b`: the words are what `$f` spells in the body, which
        // decides whether they are paths; they name none by themselves
        if self.in_for_list {
            if !self.loop_set
                && let Some(var) = self.loop_var.clone()
            {
                self.loop_set = true;
                self.remember(&var, &text, false);
                self.for_var = Some(var);
            }
            self.for_words.push(text.clone());
            return;
        }
        if self.loop_var.is_some() && text == "in" {
            self.in_for_list = true;
            return;
        }
        // the command `xargs` runs, and what it replaces with the names it reads
        if program == Some("xargs") && self.operand.is_none() && text.starts_with('-') {
            // `-a file` is read; the options that take a value skip it
            if text == "-a" || text == "--arg-file" {
                self.operand = Some(Operand::File);
            } else if let Some(rest) = text.strip_prefix("-I").filter(|r| !r.is_empty()) {
                self.xargs_replace = Some(rest.to_string());
            } else if matches!(
                text.as_str(),
                "-d" | "-E" | "-L" | "-n" | "-P" | "-s" | "-S" | "--delimiter" | "--max-args"
            ) {
                self.pattern_next = true;
            }
            return;
        }
        if program == Some("xargs")
            && self.xargs_cmd.is_none()
            && !text.starts_with('-')
            && self.operand.is_none()
            && !self.pattern_next
        {
            self.xargs_cmd = Some(text.clone());
            return;
        }
        // `find … -exec CMD … ;`: the words are CMD's, until `;` or `+`
        if program == Some("find") && self.operand.is_none() {
            if matches!(text.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
                self.in_exec = true;
                self.exec_cmd = None;
                return;
            }
            if self.in_exec {
                if matches!(text.as_str(), ";" | "+" | "\\;") || text.ends_with(";") {
                    self.in_exec = false;
                    self.exec_cmd = None;
                    return;
                }
                if self.exec_cmd.is_none() {
                    self.exec_cmd = Some(text.clone());
                }
            }
        }
        // `python -m venv DIR`, `cmake -E copy A B`: directories
        if self.operand.is_none() && !text.starts_with('-') {
            if text == "venv" && program.is_some_and(|p| p.starts_with("python")) && self.saw_dash_m
            {
                self.bare_operands = true;
                return;
            }
            if self.cmake_e
                && matches!(
                    text.as_str(),
                    "copy"
                        | "copy_directory"
                        | "rename"
                        | "remove"
                        | "remove_directory"
                        | "make_directory"
                        | "symlink"
                        | "create_symlink"
                        | "create_hardlink"
                        | "compare_files"
                        | "chdir"
                        | "rm"
                        | "echo"
                        | "env"
                )
            {
                self.bare_operands = true;
                self.cmake_e = false;
                if text != "env" {
                    return;
                }
            }
        }
        if text == "-m" {
            self.saw_dash_m = true;
        }
        // a searcher's first operand is its pattern, not a file
        if program.is_some_and(|p| SEARCHERS.contains(&p)) {
            if text.starts_with('-') {
                let rg = matches!(program, Some("rg" | "ag" | "ack"));
                if matches!(text.as_str(), "-e" | "--regexp")
                    || text
                        .strip_prefix('-')
                        .is_some_and(|bare| !bare.starts_with('-') && bare.contains('e'))
                    || (rg && matches!(text.as_str(), "-g" | "-t" | "--type"))
                {
                    // the pattern (or the type) is the next word
                    self.pattern_given = true;
                    self.pattern_next = true;
                } else if matches!(text.as_str(), "-f" | "--file")
                    || (text
                        .strip_prefix('-')
                        .is_some_and(|bare| !bare.starts_with('-') && bare.contains('f'))
                        && !rg)
                {
                    self.pattern_given = true;
                }
                return;
            }
            if !self.pattern_given && !self.pattern_seen {
                self.pattern_seen = true;
                self.search_roots = true;
                return;
            }
            self.search_roots = true;
        }
        // `export d=…`, `local d=…`: the assignment is remembered like a bare one
        if matches!(
            program,
            Some("export" | "declare" | "readonly" | "local" | "typeset")
        ) {
            // `declare -n r=d`: `r` names `d`
            if text == "-n" || text == "--nameref" {
                self.declare_n = true;
                return;
            }
            if word.bare_start
                && let Some((name, value, append)) = assignment(&text)
            {
                if std::mem::take(&mut self.declare_n) {
                    self.scan
                        .namerefs
                        .insert(name.to_string(), value.to_string());
                } else {
                    let exporting = program == Some("export") || self.export_all;
                    self.remember(name, value, append);
                    if exporting {
                        self.scan.exported.insert(name.to_string());
                    }
                }
                return;
            }
            // `export d`: marked, whatever its value
            if program == Some("export") && !text.starts_with('-') && self.operand.is_none() {
                self.scan.exported.insert(text.clone());
                return;
            }
        }
        // `read d`, `read -a arr`, `mapfile -t lines`: the variables the
        // input fills, arrays by their first element
        if matches!(program, Some("read" | "readarray" | "mapfile")) {
            let mapfile = program != Some("read");
            if text.starts_with('-') && text.len() > 1 {
                self.read_value = matches!(
                    text.as_str(),
                    "-a" | "-p" | "-d" | "-n" | "-N" | "-t" | "-u" | "-i" | "-O" | "-S" | "-c"
                ) && !(mapfile && matches!(text.as_str(), "-t" | "-c"));
                self.read_array = text == "-a";
                // `mapfile -t`: the newline is taken off every line
                if mapfile
                    && text == "-t"
                    && let Some(reader) = self.reader.as_mut()
                {
                    reader.lines = Some(true);
                }
                return;
            }
            let array = if self.read_value {
                self.read_value = false;
                // `-a arr`: the value is the array's name; any other
                // option's value is a prompt, a size, a delimiter
                if !self.read_array {
                    return;
                }
                self.read_array = false;
                true
            } else {
                mapfile
            };
            let Some(reader) = self.reader.as_mut() else {
                return;
            };
            reader.names.push(if array {
                format!("{text}[0]")
            } else {
                text.clone()
            });
            self.last_reader = self.reader.clone();
            return;
        }
        // `echo`, `printf`: what they print is text, unless a pipeline reads
        // it; `printf -v d …` assigns it; `echo '…' > s.sh` writes it
        if matches!(program, Some("yes" | "echo" | "printf")) {
            if program == Some("printf") && text == "-v" {
                self.printf_v = true;
            } else if program == Some("printf") && self.printf_v {
                self.printf_v = false;
                self.printf_name = Some(text.clone());
            } else {
                let flag = text.starts_with('-')
                    && !(program == Some("printf") && self.printf_name.is_none());
                if !flag {
                    self.printf_words.push(text.clone());
                }
                if !flag && self.echo_piped {
                    self.spell(&text, false);
                }
            }
            return;
        }
        // `unset d`: the variable names nothing from here on; `unset -f f`
        // forgets a function
        if program == Some("unset") && text.starts_with('-') && text.contains('f') {
            self.unset_f = true;
            return;
        }
        if program == Some("unset") && !text.starts_with('-') && self.operand.is_none() {
            if std::mem::take(&mut self.unset_f) {
                self.scan.deferred.remove(&text);
            }
            self.scan.vars.remove(&text);
            self.scan.vars.remove(&format!("{text}[0]"));
            self.scan.vars.remove(&format!("{text}[@]"));
            return;
        }
        // `-m "text"`: a message, not a name
        if self.operand.is_none()
            && matches!(text.as_str(), "-m" | "--message" | "-msg" | "--msg")
            && !matches!(
                program,
                Some("scp" | "mv" | "mkdir" | "stat" | "file" | "df" | "du")
            )
        {
            self.message_next = true;
            return;
        }
        if program == Some("mkdir") && text.starts_with('-') && text.contains('p') {
            self.mkdir_p = true;
        }
        if program == Some("set") {
            // `set -- a b`: the positional parameters, none of them a path
            if text == "--" {
                self.set_args = Some(Vec::new());
                return;
            }
            if let Some(args) = self.set_args.as_mut()
                && !text.starts_with('-')
            {
                args.push(text.clone());
                return;
            }
            if text == "-a" {
                self.export_all = true;
                return;
            }
        }
        // `touch -d DATE`: the value is a date
        if program == Some("touch") && matches!(text.as_str(), "-d" | "--date") {
            self.pattern_next = true;
            return;
        }
        if program.is_some_and(|p| matches!(p, "ls" | "tree" | "du" | "diff" | "zip" | "rsync"))
            && matches!(text.as_str(), "--hide")
        {
            self.pattern_next = true;
            return;
        }
        // `shopt -s cdable_vars`
        if program == Some("shopt") && text == "-s" && self.operand.is_none() {
            self.shopt_set = true;
            return;
        }
        if program == Some("shopt") && text == "-u" && self.operand.is_none() {
            self.shopt_set = false;
            return;
        }
        if program == Some("shopt") && text == "cdable_vars" && self.operand.is_none() {
            self.cdable = self.shopt_set;
            return;
        }
        if matches!(program, Some("true" | "false" | ":")) {
            return;
        }
        // `--exclude`, `--glob`, `ls -I`, `diff -x`: a pattern for the
        // program, not a file
        if PATTERN_FLAGS.contains(&text.as_str())
            || program.is_some_and(|p| {
                matches!(p, "ls" | "tree" | "du" | "diff" | "zip" | "rsync")
                    && matches!(text.as_str(), "-I" | "-x" | "-g" | "--ignore" | "--include")
            })
        {
            self.pattern_next = true;
            self.find_roots = false;
            return;
        }
        if self.pattern_next {
            self.pattern_next = false;
            return;
        }
        // inside `case … in`: a word before `)` or `|` is a pattern, compared
        // and never opened
        if self
            .frames
            .last()
            .is_some_and(|f| f.kind == FrameKind::Case)
            && (text == "in" || matches!(self.toks.get(next), Some(Tok::Op(Op::Close | Op::Pipe))))
        {
            return;
        }
        // `ln -s TARGET LINK`
        if let Some(ln) = self.ln.as_mut() {
            if text.starts_with('-') && text.len() > 1 {
                if text.contains('s') {
                    ln.symlink = true;
                }
                if text.trim_start_matches('-') == "relative" || text.contains('r') {
                    ln.relative = true;
                }
                // `ln -t DIR`: the links land in the directory
                if text.trim_start_matches('-') == "t" {
                    self.operand = Some(Operand::DirFlag);
                }
                return;
            }
            ln.operands.push(text.clone());
        }
        // a program's own short directory flag, apart (`cmake -B dir`, `unzip -d dir`)
        if program.is_some_and(|p| dir_flag_letters(p).contains(&text.trim_start_matches('-'))) {
            self.operand = Some(Operand::DirFlag);
            return;
        }
        // a short-option cluster with a directory flag in it (`cp -rt`, `cp -rtsecret`):
        // the directory is glued to the flag, or is the next word
        if let Some(program) = program
            && let Some(rest) = text.strip_prefix('-').filter(|r| !r.starts_with('-'))
            && rest.len() > 1
            && rest.bytes().all(|b| b.is_ascii_alphabetic())
        {
            let letters = dir_flag_letters(program);
            if let Some(i) =
                (1..rest.len()).find(|&i| letters.iter().any(|l| rest[..i].ends_with(l)))
            {
                self.spell(&rest[i..], false);
                return;
            }
            if letters.iter().any(|l| rest.ends_with(l)) {
                self.operand = Some(Operand::DirFlag);
                return;
            }
        }
        if is_dir_flag(&text, program) {
            self.operand = Some(Operand::DirFlag);
            return;
        }
        // a git reference is no file: one spelled as a reference, or a name
        // nothing on disk answers to
        if self.git_refs
            && !self.git_sub.as_deref().is_some_and(|s| {
                matches!(
                    s,
                    "add" | "rm" | "mv" | "clean" | "init" | "restore" | "apply" | "archive"
                )
            })
            && !text.starts_with(':')
            && (!path_shaped(&text) || !std::fs::symlink_metadata(self.cur.join(&text)).is_ok())
        {
            return;
        }
        // `find secret -name x`: its roots are paths, bare ones included;
        // its expression is read like any word
        if program == Some("find") && self.find_roots {
            for name in path_names(&text, word, program, &self.cur, false) {
                self.spell(&name, word.glob_is_quoted());
            }
            if is_bare_name(&text) {
                self.spell(&text, false);
            }
            return;
        }
        // `find . -name x -exec …`: every entry of that name, at any depth,
        // is acted on; `-path` is read as written. A pattern that only
        // selects (`-prune`, `-print`) reaches nothing
        if program == Some("find")
            && let Some(test) = self.find_test.take()
        {
            if self.toks[next..]
                .iter()
                .take_while(|tok| {
                    !matches!(
                        tok,
                        Tok::Op(Op::Semi | Op::Newline | Op::And | Op::Or | Op::Bg | Op::Open | Op::Close)
                    )
                })
                .any(|tok| {
                    matches!(tok, Tok::Word(word) if matches!(
                        word.text().as_str(),
                        "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fprint" | "-fprint0" | "-fls"
                    ))
                })
                || (self.piped_ahead(next) && !self.xargs_runs_text(next))
            {
                match test.as_str() {
                    "-name" | "-iname" => self.spell(&format!("**/{text}"), false),
                    "-path" | "-ipath" | "-wholename" | "-iwholename" => self.spell(&text, false),
                    _ => {}
                }
            }
            return;
        }
        if program == Some("find")
            && matches!(
                text.as_str(),
                "-name"
                    | "-iname"
                    | "-path"
                    | "-ipath"
                    | "-wholename"
                    | "-iwholename"
                    | "-regex"
                    | "-iregex"
            )
        {
            self.find_test = Some(text.clone());
            return;
        }
        // `mkdir -p dist` on a directory there: nothing is written
        if program == Some("mkdir")
            && self.mkdir_p
            && is_bare_name(&text)
            && !path_names(&text, word, program, &self.cur, false).is_empty()
            && std::fs::symlink_metadata(self.cur.join(&text)).is_ok_and(|m| m.is_dir())
        {
            return;
        }
        // `tar`, `unzip`: the archive, then members — read when it creates,
        // written when it extracts, nothing to spell when it only lists
        if let Some((mut listing, _, mut operands)) = self.archive
            && self.operand.is_none()
        {
            let tar = program == Some("tar");
            if text.starts_with('-') && text.len() > 1 {
                if tar {
                    let bare = text.trim_start_matches('-');
                    if bare.contains(['t', 'O']) {
                        listing = true;
                    }
                    if let Some((_, after)) = bare.split_once('f')
                        && !after.is_empty()
                    {
                        self.archive_glued = true;
                    }
                } else if text[1..].chars().any(|c| "lptvZ1".contains(c)) {
                    listing = true;
                }
            } else {
                operands += 1;
                let member = if tar {
                    operands > usize::from(!self.archive_glued)
                } else {
                    operands > 1
                };
                if member {
                    if !listing && !matches!(text.as_str(), "." | "..") {
                        self.spell(&text, false);
                    }
                    self.archive = Some((listing, true, operands));
                    return;
                }
            }
            self.archive = Some((listing, self.archive_glued, operands));
        }
        // whose operands these are: the command's, or the one `xargs` or
        // `find -exec` runs
        let runner = self
            .exec_cmd
            .as_deref()
            .or(self.xargs_cmd.as_deref())
            .or(program);
        let bare = self.bare_operands
            || (self.search_roots && program.is_some_and(|p| SEARCHERS.contains(&p)))
            || (self.git_sub.as_deref().is_some_and(|s| {
                matches!(
                    s,
                    "add" | "rm" | "mv" | "clean" | "init" | "restore" | "apply" | "archive"
                )
            }) && self.git_refs);
        let names = path_names(&text, word, runner, &self.cur, self.message_next);
        self.message_next = false;
        for name in names {
            self.spell(&name, word.glob_is_quoted());
        }
        if bare && is_bare_name(&text) {
            self.spell(&text, false);
        }
        // `xargs -I{} cat {}/x`: the names it reads fill the operand — unless
        // what it reads was spelled already (an `echo`'s words)
        if let Some(replace) = self.xargs_replace.as_deref()
            && text.contains(replace)
            && !self.static_feed
            && !self.xargs_text()
        {
            self.spell(&text.replace(replace, "*"), false);
        }
    }

    /// What the command word brings with it.
    fn start_program(&mut self, text: &str, next: usize) {
        self.program = Some(text.to_string());
        self.shopt_set = false;
        // a `read` names its variables later; `read` alone fills `REPLY`
        if READERS.contains(&basename(text)) {
            self.reader = Some(Reader {
                names: Vec::new(),
                lines: (basename(text) != "read").then_some(false),
            });
        }
        self.find_roots = basename(text) == "find";
        self.archive = matches!(basename(text), "tar" | "unzip").then(|| (false, false, 0));
        self.archive_glued = false;
        let base = basename(text);
        self.pkg = PKG_MANAGERS
            .contains(&base)
            .then(|| Pkg::new(base, self.cur.clone()));
        match base {
            "cd" => {
                self.cd = Some(Cd {
                    pushd: false,
                    no_cd: false,
                    physical: false,
                })
            }
            "pushd" => {
                self.cd = Some(Cd {
                    pushd: true,
                    no_cd: false,
                    physical: false,
                })
            }
            "popd" => {
                if let Some(dir) = self.pushed.pop() {
                    self.cur = dir;
                }
            }
            "ln" => {
                self.ln = Some(Ln {
                    cwd: self.cur.clone(),
                    ..Ln::default()
                })
            }
            "eval" => self.eval = Some(Vec::new()),
            "[[" => self.in_test = true,
            command if COMMAND_ARG.contains(&command) => self.script_arg = true,
            base if INTERPRETERS.contains(&base) => self.interp = true,
            "yes" | "echo" | "printf" => {
                self.echo_piped = self.piped_ahead(next);
                if self.echo_piped {
                    // what it hands on is names, spelled as it prints them
                    let words: Vec<Word> = self.toks[next - 1..]
                        .iter()
                        .take_while(|tok| {
                            !matches!(
                                tok,
                                Tok::Op(
                                    Op::Pipe
                                        | Op::PipeBoth
                                        | Op::Semi
                                        | Op::Newline
                                        | Op::And
                                        | Op::Or
                                        | Op::Bg
                                )
                            )
                        })
                        .filter_map(|tok| match tok {
                            Tok::Word(word) => Some(word.clone()),
                            _ => None,
                        })
                        .collect();
                    if let Some(out) = printed(&words, 0, &self.scan.written, &self.scan.vars) {
                        for name in out.split_whitespace() {
                            self.spell(name, false);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// The command `xargs` runs in the pipeline that follows: a program
    /// that only prints makes its input text.
    fn xargs_runs_text(&self, from: usize) -> bool {
        let toks: Vec<&Tok> = self.toks[from..]
            .iter()
            .take_while(|tok| {
                !matches!(
                    tok,
                    Tok::Op(
                        Op::Semi | Op::Newline | Op::And | Op::Or | Op::Bg | Op::Open | Op::Close
                    )
                )
            })
            .collect();
        let Some(at) = toks
            .iter()
            .position(|tok| matches!(tok, Tok::Word(w) if basename(&w.text()) == "xargs"))
        else {
            return false;
        };
        toks[at + 1..]
            .iter()
            .find_map(|tok| match tok {
                Tok::Word(w) if !w.text().starts_with('-') => Some(basename(&w.text()).to_string()),
                _ => None,
            })
            .is_some_and(|c| matches!(c.as_str(), "echo" | "printf" | "true" | "false" | ":"))
    }

    /// Whether `xargs` reads what this command prints, before its list ends.
    fn piped_ahead(&self, from: usize) -> bool {
        let found = self.toks[from..]
            .iter()
            .take_while(|tok| {
                !matches!(
                    tok,
                    Tok::Op(
                        Op::Semi | Op::Newline | Op::And | Op::Or | Op::Bg | Op::Open | Op::Close
                    )
                )
            })
            .any(|tok| matches!(tok, Tok::Word(word) if basename(&word.text()) == "xargs"))
            || self.toks[from..].iter().take(40).any(|tok| {
                matches!(tok, Tok::Word(word) if matches!(
                    word.text().as_str(),
                    "-T" | "--files-from" | "--from-file"
                ) || word.text().starts_with("--files-from="))
            });
        found && !self.xargs_runs_text(from)
    }

    /// A `cd` target: the directory is reported itself, and it becomes the
    /// directory in effect when it is one — as bash's `cd` lands on it,
    /// the logical way (`l/..` is the spelling's parent, not the link
    /// target's); the physical landing is reported too, for `cd -P`. A
    /// `cd` that fails leaves the directory as it was. `-` is the previous
    /// directory, and an expansion the command does not spell (`$X` never
    /// assigned, a substitution) lands who knows where: nothing changes.
    fn change_dir(&mut self, text: &str, pushd: bool, physical: bool, unknown: bool) {
        // `shopt -s cdable_vars`: a target naming a variable is its value
        let named = self.cdable.then(|| self.known(text)).flatten();
        let text = named.as_deref().unwrap_or(text);
        if unknown || text.contains('`') || text.starts_with('$') {
            return;
        }
        let back = text == "-";
        let target: String = if back {
            match &self.oldpwd {
                Some(dir) => dir.to_string_lossy().into_owned(),
                None => return,
            }
        } else {
            text.to_string()
        };
        self.alt = None;
        let from = self.cur.clone();
        if target == "~" {
            if let Some(home) = self.scan.home.clone() {
                self.scan.out.push(BashPath {
                    path: home.clone(),
                    cd: true,
                    pattern: false,
                });
                if pushd {
                    self.pushed.push(from.clone());
                }
                self.oldpwd = Some(from);
                self.cur = home;
                if let Some(left) = self.conditional.take() {
                    self.maybe_alt(left);
                }
            }
            return;
        }
        // `~user`, a `~N` of an empty stack: not known here
        if target.starts_with('~') && !target.starts_with("~/") {
            return;
        }
        let mut landed = None;
        for alt in alternatives(&target) {
            let Some(spelled) = spelled_path(&alt, &self.cur, self.scan.home.as_deref()) else {
                continue;
            };
            let logical = lexical(&spelled);
            if has_glob(&alt) {
                let path = self.scan.through_aliases(logical);
                self.scan.out.push(BashPath {
                    path,
                    cd: true,
                    pattern: true,
                });
                continue;
            }
            // a symlink the command made itself is followed as made
            let through = self.scan.through_aliases(logical.clone());
            let lands = resolve(&through);
            self.scan.out.push(BashPath {
                path: lands.clone(),
                cd: true,
                pattern: false,
            });
            if physical {
                let real = resolve(&spelled);
                if real != lands {
                    self.scan.out.push(BashPath {
                        path: real.clone(),
                        cd: true,
                        pattern: false,
                    });
                }
                if real.is_dir() && landed.is_none() {
                    landed = Some(logical.clone());
                }
            }
            if landed.is_none() && (through != logical || logical.is_dir()) {
                landed = Some(logical);
            }
        }
        if let Some(dir) = landed {
            if pushd {
                self.pushed.push(from.clone());
            }
            self.oldpwd = Some(from);
            self.cur = dir;
            // a `cd` that may never have run leaves the other directory possible
            if let Some(left) = self.conditional.take() {
                self.maybe_alt(left);
            }
        } else {
            self.conditional = None;
        }
    }

    /// A directory the command names outright: through the symlinks it
    /// made before.
    fn named(&mut self, path: PathBuf) {
        let path = self.scan.through_aliases(path);
        self.scan.out.push(BashPath {
            path,
            cd: false,
            pattern: false,
        });
    }

    /// A path the command names, spelled against the directory in effect,
    /// and against every other directory the command may run in.
    fn spell(&mut self, name: &str, quoted_glob: bool) {
        let mut others = self.alt.iter().cloned().collect::<Vec<_>>();
        for dir in &self.alts {
            if !others.contains(dir) && *dir != self.cur {
                others.push(dir.clone());
            }
        }
        for alt in brace_expand(name) {
            let pattern = has_glob(&alt) && !quoted_glob;
            if let Some(spelled) = spelled_path(&alt, &self.cur, self.scan.home.as_deref()) {
                let path = self.scan.through_aliases(spelled);
                self.scan.out.push(BashPath {
                    path,
                    cd: false,
                    pattern,
                });
            }
            if path_shaped(&alt) {
                continue;
            }
            for base in &others {
                if let Some(spelled) = spelled_path(&alt, base, self.scan.home.as_deref()) {
                    let path = self.scan.through_aliases(spelled);
                    self.scan.out.push(BashPath {
                        path,
                        cd: false,
                        pattern,
                    });
                }
            }
        }
    }

    /// `$NAME`, `${NAME}` and `${NAME:-word}` for what the command spells:
    /// the directory in effect and the one before the last `cd`, `HOME`,
    /// and the variables the command assigned. A leading `~+`, `~-` or
    /// `~N` is the directory stack. An unknown one stays as written, and
    /// the word is no path.
    fn expand(&mut self, text: &str) -> String {
        self.expand_at(text, 0)
    }

    fn expand_at(&mut self, text: &str, depth: u8) -> String {
        if depth > 8 {
            return text.to_string();
        }
        let expanded = self.references(text, depth, &mut |_, _, _| {});
        self.spelled_at(expanded)
    }

    /// A word's pieces (its text, and whether each is quoted) expanded:
    /// the text it spells, and its fields — the whitespace an unquoted
    /// expansion brings separates them, and so does every element of an
    /// array expansion; the rest of the word stays glued to the first
    /// field and the last.
    fn expand_word(&mut self, pieces: &[(String, bool)]) -> (String, Vec<String>) {
        let mut whole = String::new();
        let mut fields: Vec<String> = Vec::new();
        let mut field = String::new();
        for (run, quoted) in pieces {
            self.references(run, 0, &mut |value, form, elements| {
                whole.push_str(value);
                // `"${d[*]}"`: the elements joined by a blank
                let joined = form.is_some_and(|form| {
                    matches!(
                        reference(form),
                        Ref::Name(name, _) | Ref::Slice { name, .. } if name == "*" || name.ends_with("[*]")
                    )
                });
                let value = if joined && *quoted && !elements {
                    value.replace('\n', " ")
                } else {
                    value.to_string()
                };
                // `${x:-"a b"}`: a word quoted inside the expansion splits nothing
                let quoted = *quoted
                    || matches!(
                        form.map(reference),
                        Some(Ref::Default { word, .. }) if word.contains(['"', '\''])
                    );
                let separators: &[char] = if form.is_some() && !quoted {
                    // unquoted: the whitespace the expansion brings splits it
                    &[' ', '\t', '\n']
                } else if elements {
                    // `"$@"`, `"${d[@]}"`: every element a word, whatever it holds
                    &['\n']
                } else {
                    field.push_str(&value);
                    return;
                };
                // what follows a separator is a field of its own
                for (k, piece) in value.split(separators).enumerate() {
                    if k > 0 {
                        fields.push(std::mem::take(&mut field));
                    }
                    field.push_str(piece);
                }
            });
        }
        fields.push(field);
        while fields.len() > 1 && fields.last().is_some_and(|f| f.is_empty()) {
            fields.pop();
        }
        fields[0] = self.spelled_at(std::mem::take(&mut fields[0]));
        if fields.len() == 1 {
            let only = fields[0].clone();
            return (only, fields);
        }
        (self.spelled_at(whole), fields)
    }

    /// `/proc/self/cwd` is whoever reads it: for the shell, this directory;
    /// a leading `~+`, `~-` or `~N` is the directory stack.
    fn spelled_at(&mut self, text: String) -> String {
        for prefix in ["/proc/self/cwd", "/proc/$$/cwd", "/proc/thread-self/cwd"] {
            if let Some(rest) = text.strip_prefix(prefix)
                && (rest.is_empty() || rest.starts_with('/'))
            {
                return format!("{}{}", self.cur.display(), rest);
            }
        }
        // `/proc/se?f/cwd`: a glob that spells `self` or `thread-self`
        if let Some(rest) = text.strip_prefix("/proc/")
            && let Some((who, tail)) = rest.split_once('/')
            && has_glob(who)
            && (tail.starts_with("cwd/") || tail == "cwd")
            && ["self", "thread-self"]
                .iter()
                .any(|name| glob_match(who.as_bytes(), name.as_bytes()))
        {
            return format!("{}{}", self.cur.display(), &tail[3..]);
        }
        if let Some(stack) = text.strip_prefix('~').filter(|r| !r.starts_with('/'))
            && !stack.is_empty()
        {
            let (sign, digits) = match stack.as_bytes().first() {
                Some(b'+') => (1isize, &stack[1..]),
                Some(b'-') => (-1, &stack[1..]),
                _ => (0, stack),
            };
            let n = digits.bytes().take_while(u8::is_ascii_digit).count();
            let number: usize = digits[..n].parse().unwrap_or(0);
            if let Some(dir) = self.stack_dir(sign, number) {
                return format!("{}{}", dir.display(), &digits[n..]);
            }
        }
        text
    }

    /// The `$` references of `text` expanded one after the other: `take`
    /// sees each one's value, the reference it came from, and whether it
    /// is every element of an array (`$@`, `${NAME[@]}`), and the literal
    /// runs between them.
    fn references(
        &mut self,
        text: &str,
        depth: u8,
        take: &mut dyn FnMut(&str, Option<&str>, bool),
    ) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find('$') {
            let (before, from) = rest.split_at(at);
            take(before, None, false);
            out.push_str(before);
            let mark = out.len();
            let mut elements = false;
            let len = match reference(from) {
                Ref::Name(name, len) => {
                    elements = self.every(name);
                    let nested = &from[..len];
                    // a command substitution the scan does not model inside
                    // the reference (`${PWD:0:$(…)}`): the word stays unknown
                    if (nested.contains("$(") && !nested.contains("$((")) || nested.contains('`') {
                        self.expand_unknown = true;
                        out.push_str(nested);
                    } else {
                        match self.known(name) {
                            Some(value) => out.push_str(&value),
                            None => out.push_str(&from[..len]),
                        }
                    }
                    len
                }
                Ref::Default {
                    name,
                    word,
                    form,
                    len,
                } => {
                    match self.default(name, word, form, depth) {
                        Some(value) => out.push_str(&value),
                        None => out.push_str(&from[..len]),
                    }
                    len
                }
                Ref::Case {
                    name,
                    upper,
                    all,
                    len,
                } => {
                    let cased = self.known(name).map(|value| {
                        let mut chars = value.chars();
                        let Some(first) = chars.next() else {
                            return String::new();
                        };
                        let first = if upper {
                            first.to_uppercase().collect::<String>()
                        } else {
                            first.to_lowercase().collect::<String>()
                        };
                        let rest = chars.as_str();
                        let rest = match (all, upper) {
                            (true, true) => rest.to_uppercase(),
                            (true, false) => rest.to_lowercase(),
                            (false, _) => rest.to_string(),
                        };
                        format!("{first}{rest}")
                    });
                    match cased {
                        Some(value) => out.push_str(&value),
                        None => out.push_str(&from[..len]),
                    }
                    len
                }
                Ref::Strip {
                    name,
                    pattern,
                    from_end,
                    longest,
                    len,
                } => {
                    let stripped = self
                        .known(name)
                        .map(|value| strip(&value, pattern, from_end, longest).to_string());
                    match stripped {
                        Some(value) => out.push_str(&value),
                        None => out.push_str(&from[..len]),
                    }
                    len
                }
                Ref::Slice {
                    name,
                    start,
                    take,
                    len,
                } => {
                    elements = self.every(name);
                    // an array's slice is of its elements (`[*]` too: with an
                    // offset it stands for them one by one)
                    let sliced = self.known(name).map(|value| {
                        if self.every(name) || name.ends_with("[*]") {
                            let items: Vec<&str> = value.split('\n').collect();
                            let from = if start < 0 {
                                items.len().saturating_sub((-start) as usize)
                            } else {
                                (start as usize).min(items.len())
                            };
                            items
                                .into_iter()
                                .skip(from)
                                .take(take.unwrap_or(usize::MAX))
                                .collect::<Vec<_>>()
                                // every element of an array stays one of its own
                                .join(if self.every(name) { "\n" } else { " " })
                        } else {
                            let count = value.chars().count();
                            let from = if start < 0 {
                                count.saturating_sub((-start) as usize)
                            } else {
                                (start as usize).min(count)
                            };
                            value
                                .chars()
                                .skip(from)
                                .take(take.unwrap_or(usize::MAX))
                                .collect::<String>()
                        }
                    });
                    match sliced {
                        Some(value) => out.push_str(&value),
                        None => out.push_str(&from[..len]),
                    }
                    len
                }
                Ref::Replace {
                    name,
                    pattern,
                    replacement,
                    all,
                    anchor,
                    len,
                } => {
                    let replaced = self
                        .known(name)
                        .map(|value| replaced(&value, pattern, replacement, all, anchor));
                    match replaced {
                        Some(value) => out.push_str(&value),
                        None => out.push_str(&from[..len]),
                    }
                    len
                }
                Ref::Nothing(len) => {
                    // one with a part the scan does not model (`${PWD:0:$(…)}`)
                    if from[..len].contains("$(") || from[..len].contains('`') {
                        self.expand_unknown = true;
                    }
                    out.push_str(&from[..len]);
                    len
                }
            };
            take(&out[mark..], Some(&from[..len]), elements);
            rest = &from[len..];
        }
        take(rest, None, false);
        out.push_str(rest);
        out
    }

    /// Whether `$@` or `${NAME[@]}` is every element of an array the
    /// command assigned (a scalar named as an array is its one value).
    fn every(&self, name: &str) -> bool {
        (name == "@" || name.ends_with("[@]")) && self.scan.vars.contains_key(name)
    }

    fn known(&self, name: &str) -> Option<String> {
        let spelled = |p: &Path| Some(p.to_string_lossy().into_owned());
        // through a nameref (`declare -n r=d`) or an indirection (`${!e}`),
        // to what it names
        let mut current = name.to_string();
        for _ in 0..4 {
            let next = self.scan.namerefs.get(&current).cloned().or_else(|| {
                current
                    .strip_prefix('!')
                    .and_then(|base| self.scan.vars.get(base))
                    .cloned()
            });
            match next {
                Some(next) => current = next,
                None => break,
            }
        }
        let name = current.as_str();
        // `arr[2]`, `arr[-1]`, `arr[1+0]`, `arr[i]`: an element of an array
        // the command assigned, at an index read as arithmetic (a negative
        // one counts from the end)
        if let Some((base, index)) = name.split_once('[')
            && let Some(index) = index.strip_suffix(']')
            && let Some(elements) = self
                .scan
                .vars
                .get(&format!("{base}[@]"))
                .map(|all| all.split('\n').collect::<Vec<_>>())
            && let Some(at) = arith(index, 4, &|n| self.known(n))
            && let Some(at) = usize::try_from(at)
                .ok()
                .or_else(|| elements.len().checked_sub(at.unsigned_abs()))
            && at > 0
        {
            return elements.get(at).map(|element| element.to_string());
        }
        match name {
            "PWD" => spelled(&self.cur),
            "OLDPWD" => self.oldpwd.as_deref().and_then(spelled),
            "HOME" => self.scan.home.as_deref().and_then(spelled),
            // a scalar named as an array: `${NAME[@]}`, `${NAME[*]}` and
            // `${NAME[0]}` are its value; an array's `[*]` is its elements
            other => self.scan.vars.get(other).cloned().or_else(|| {
                if let Some(base) = other.strip_suffix("[*]")
                    && let Some(all) = self.scan.vars.get(&format!("{base}[@]"))
                {
                    return Some(all.clone());
                }
                let base = other
                    .strip_suffix("[@]")
                    .or_else(|| other.strip_suffix("[*]"))
                    .or_else(|| other.strip_suffix("[0]"))?;
                self.known(base)
            }),
        }
    }

    /// A shell handed a file the command wrote: its content is commands;
    /// `source` runs them in this shell.
    fn run_written(&mut self, text: &str, same_shell: bool) {
        let Some(path) = spelled_path(text, &self.cur, self.scan.home.as_deref()) else {
            return;
        };
        let Some(body) = self.scan.written.get(&lexical(&path)).cloned() else {
            return;
        };
        let left = self.scan.shell_command(&body, self.cur.clone(), same_shell);
        if same_shell {
            self.cur = left;
        }
    }

    /// What a `read` takes from the lines it is given: `read` splits the
    /// first among its names — the first name the first word, the last one
    /// the rest (`read -a arr`: every word an element; no name: `REPLY`
    /// takes the line) — and `mapfile` every line an element.
    fn fill_read(&mut self, reader: &Reader, lines: &[String]) {
        // `mapfile` without `-t` keeps the newline on every line: no element is a path
        if reader.lines == Some(false) {
            return;
        }
        if let Some(trim) = reader.lines {
            let elements: Vec<String> = lines
                .iter()
                .map(|line| {
                    if trim {
                        line.clone()
                    } else {
                        format!("{line}\n")
                    }
                })
                .collect();
            let first = elements.first().cloned().unwrap_or_default();
            if let Some(base) = reader
                .names
                .first()
                .and_then(|name| name.strip_suffix("[0]"))
            {
                self.remember(base, &first, false);
                self.remember(&format!("{base}[0]"), &first, false);
                self.scan
                    .vars
                    .insert(format!("{base}[@]"), elements.join("\n"));
            }
            return;
        }
        let words = fields(lines.first().map_or("", String::as_str), &self.ifs());
        if let Some(base) = reader
            .names
            .first()
            .and_then(|name| name.strip_suffix("[0]"))
        {
            // `read -a arr`: every word an element
            let first = words.first().copied().unwrap_or_default();
            self.remember(base, first, false);
            self.remember(&format!("{base}[0]"), first, false);
            self.scan
                .vars
                .insert(format!("{base}[@]"), words.join("\n"));
            return;
        }
        let names: Vec<&str> = if reader.names.is_empty() {
            vec!["REPLY"]
        } else {
            reader.names.iter().map(String::as_str).collect()
        };
        for (k, name) in names.iter().enumerate() {
            let value = if k + 1 == names.len() {
                words[k.min(words.len())..].join(" ")
            } else {
                words.get(k).copied().unwrap_or_default().to_string()
            };
            self.remember(name, &value, false);
        }
    }

    /// The names of a read name nothing from here on: what a loop left in
    /// them is not known to stand.
    fn forget(&mut self, reader: &Reader) {
        if reader.names.is_empty() {
            self.scan.vars.remove("REPLY");
        }
        for name in &reader.names {
            self.scan.vars.remove(name);
            if let Some(base) = name.strip_suffix("[0]") {
                self.scan.vars.remove(base);
                self.scan.vars.remove(&format!("{base}[@]"));
            }
        }
    }

    /// The characters a line splits at: `IFS` when the command assigned
    /// it, the blanks otherwise.
    fn ifs(&self) -> String {
        self.known("IFS").unwrap_or_else(|| " \t\n".to_string())
    }

    /// Text the command spells reaches a `read`: its names take the lines,
    /// and the compound that reads them is read again, a line at a time,
    /// keeping what its body assigns: a `while` once per line (the first
    /// alone when its body breaks: the ones after may never be read), a
    /// `for` once per word of its list, any other the first. `until` runs
    /// its body only when its condition fails, so the read of its condition
    /// hands it nothing. What the names hold once it is over follows bash:
    /// a `while` ends at the end of its input, which empties them — unless
    /// its body breaks, and then they keep the line it stopped at (the
    /// first: a `break` behind a condition may stop at any line); `until`'s
    /// condition keeps the first line; a `for` with a static list keeps the
    /// line of its last iteration, empty past the last line; a function's
    /// body, or a `for` whose list the scan cannot count, leaves them
    /// unknown.
    fn read_text(
        &mut self,
        reader: &Reader,
        lines: &[String],
        closed: Option<&Closed>,
        late: bool,
    ) {
        let first = lines.first().map_or(&[][..], std::slice::from_ref);
        let Some(closed) = closed else {
            self.fill_read(reader, lines);
            return;
        };
        if closed.until == Some(true) && closed.condition {
            self.fill_read(reader, first);
            return;
        }
        let body = &closed.body;
        let broke = breaks(body);
        let every = closed.until == Some(false) && !broke;
        // behind a file's lines: only a `while` that runs them all reads them
        if late && !every {
            self.forget(reader);
            return;
        }
        let rounds = closed
            .list
            .as_ref()
            .map_or(if every { lines.len() } else { 1 }, |(_, words)| {
                words.len()
            })
            .max(1);
        let empty = String::new();
        let outer = self.scan.vars.clone();
        for k in 0..rounds {
            if let Some((var, words)) = &closed.list
                && let Some(word) = words.get(k)
            {
                self.remember(var, word, false);
            }
            self.fill_read(reader, std::slice::from_ref(lines.get(k).unwrap_or(&empty)));
            // the body ran: where its `cd` left is a directory to spell against
            let left = Stream::new(self.scan, body, self.cur.clone()).run();
            self.maybe_alt(left);
        }
        if closed.paren {
            self.scan.vars = outer;
            return;
        }
        match closed.until {
            Some(false) => self.fill_read(reader, if broke { first } else { &[] }),
            Some(true) => self.fill_read(reader, first),
            None => match closed.iterations {
                Some(_) if broke => self.fill_read(reader, first),
                Some(n) if n <= lines.len() => self.fill_read(reader, &lines[n - 1..]),
                Some(_) => self.fill_read(reader, &[]),
                None if closed.function || (closed.for_loop && !broke) => self.forget(reader),
                None => self.fill_read(reader, first),
            },
        }
    }

    /// `${NAME:-word}`: the value, or the word, as the form and what is
    /// known of `NAME` decide. `None` when it cannot be told.
    fn default(&mut self, name: &str, word: &str, form: Form, depth: u8) -> Option<String> {
        let value = self.known(name);
        // the variable counts as set for `-`…, as set and filled for `:-`…
        let filled = match form {
            Form::Unset(_) => value.is_some(),
            Form::Empty(_) => value.as_ref().is_some_and(|v| !v.is_empty()),
        };
        let kind = match form {
            Form::Unset(kind) | Form::Empty(kind) => kind,
        };
        let use_word = match kind {
            Default::Word | Default::Assign | Default::Ask => !filled,
            Default::Plus => filled,
        };
        let out = if use_word {
            word.to_string()
        } else if matches!(kind, Default::Plus) {
            String::new()
        } else {
            value.unwrap_or_default()
        };
        let out = self.expand_at(&out, depth + 1);
        // `=` and `:=` assign the word
        if matches!(kind, Default::Assign) && !filled {
            self.remember(name, &out, false);
        }
        Some(out)
    }

    /// `~0` is the directory in effect, `~1` the one before it on the
    /// stack of `pushd`; `~-` the one before the last `cd`.
    fn stack_dir(&self, sign: isize, number: usize) -> Option<PathBuf> {
        match (sign, number) {
            (1, 0) | (0, 0) => Some(self.cur.clone()),
            (-1, 0) => self.oldpwd.clone(),
            (_, n) => {
                let n = n.checked_sub(1)?;
                self.pushed
                    .len()
                    .checked_sub(1 + n)
                    .and_then(|i| self.pushed.get(i).cloned())
            }
        }
    }
}

/// `token` as the shell would spell it: `~` through `home`, relative
/// against `base`, absolute as is. `None` for a home-relative name with no
/// `HOME`.
fn spelled_path(token: &str, base: &Path, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(rest) = token.strip_prefix("~/") {
        return home.map(|h| h.join(rest));
    }
    // `~name` is a user's home, not a relative name; the scan does not
    // guess whose (the caller refuses the command).
    if let Some(name) = token.strip_prefix('~')
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    {
        return None;
    }
    let path = Path::new(token);
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    })
}

/// Whether the first component of a relative name is something the
/// directory in effect holds.
fn head_exists(value: &str, cur: &Path) -> bool {
    match value.split_once('/') {
        Some((head, _)) if !head.is_empty() => std::fs::symlink_metadata(cur.join(head)).is_ok(),
        _ => false,
    }
}

/// The paths a word may name.
fn path_names(
    text: &str,
    word: &Word,
    program: Option<&str>,
    cur: &Path,
    message: bool,
) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    // xargs fills `#{}` with what it reads: any word
    let text = &if program == Some("xargs") {
        text.replace("{}", "*")
    } else {
        text.to_string()
    };
    // a quoted glob is the program's pattern — git expands its pathspecs itself
    let quoted = word.glob_is_quoted() && program != Some("git");
    // git's pathspec magic (`:/path`, `:(top)path`) and index paths (`:path`)
    if let Some(rest) = text.strip_prefix(":/") {
        return value_names(rest, quoted, program);
    }
    if let Some(rest) = text.strip_prefix(":(")
        && let Some(end) = rest.find(')')
    {
        return value_names(&rest[end + 1..], quoted, program);
    }
    if let Some(rest) = text.strip_prefix(':')
        && (path_shaped(rest) || nested(rest))
    {
        return value_names(rest, quoted, program);
    }
    // an assignment or an option with a value: the value is what may name a path
    if let Some((flag, value, _)) = assignment(text) {
        if PATTERN_FLAGS.contains(&flag) || GIT_REF_FLAGS.contains(&flag) {
            return Vec::new();
        }
        if is_dir_flag(flag, program) && !value.is_empty() {
            return vec![value.to_string()];
        }
        return value_names(value, quoted, program);
    }
    if message {
        return Vec::new();
    }
    if text.starts_with("--") || !text.starts_with('-') {
        let mut out = plain_names(text, quoted, program);
        // `ls secret`, `cp -r secret out/`: a bare word is a path of theirs
        if program.is_some_and(|p| DIR_OPERANDS.contains(&basename(p))) {
            for alt in alternatives(text) {
                if is_bare_name(&alt) && !out.contains(&alt) {
                    out.push(alt);
                }
            }
        }
        return out;
    }
    // a short option, clustered (`-rt`) or glued to its value (`-Csecret`,
    // `-czfsecret/out.tgz`): every split of flags and value is read
    let rest = &text[1..];
    let mut out = Vec::new();
    for i in 1..rest.len() {
        let (flags, value) = rest.split_at(i);
        if !flags.bytes().all(|b| b.is_ascii_alphabetic()) || value.is_empty() {
            break;
        }
        // the value is read when the shell could spell it: behind the flag
        // alone, dot-spelled, or with a first component the directory holds
        let dot_spelled =
            value.starts_with("./") || value.starts_with("../") || value.starts_with("~/");
        if !(i == 1 || dot_spelled || head_exists(value, cur)) {
            continue;
        }
        out.extend(value_names(value, quoted, program));
        if program.is_some_and(|p| dir_flag_letters(p).iter().any(|l| flags.ends_with(l))) {
            out.push(value.to_string());
        }
    }
    out.retain(|name| !name.is_empty());
    out
}

/// The paths a value may name, read like a bare word. A comma-separated
/// list of `key=value` pairs (`--opt=a=1,src=/x`) names each pair's value.
fn value_names(value: &str, quoted: bool, program: Option<&str>) -> Vec<String> {
    if value.contains("://") {
        return Vec::new();
    }
    let mut out = plain_names(value, quoted, program);
    for pair in value.split(',').skip(1) {
        if let Some((_, inner, _)) = assignment(pair).filter(|(name, _, _)| !name.starts_with('-'))
        {
            out.extend(plain_names(inner, quoted, program));
        }
    }
    out
}

/// A text read like a bare word: path-shaped, or a bare name with a
/// directory in it — a quoted glob left to the program.
fn plain_names(text: &str, quoted: bool, program: Option<&str>) -> Vec<String> {
    let spellings = if quoted {
        vec![text.to_string()]
    } else {
        alternatives(text)
    };
    spellings
        .into_iter()
        // `@file` (curl's `-d @file`) is the file
        // `@file` (curl's `-d @file`) is the file
        .map(|alt| {
            if program == Some("curl") && alt.starts_with('@') {
                alt[1..].to_string()
            } else {
                alt
            }
        })
        // what a text program prints may be prose that begins with a
        // directory (`"build/ is up to date"`, `"build/ci passed"`): no name
        .filter(|alt| {
            let prose = matches!(
                program,
                Some("yes" | "echo" | "printf" | "true" | "false" | ":")
            ) && alt
                .split_once([' ', '\t'])
                .is_some_and(|(first, _)| !path_shaped(first) && first.contains('/'));
            !prose
                && !matches!(alt.as_str(), "." | "./")
                && (path_shaped(alt) || (nested(alt) && !(quoted && has_glob(alt))))
        })
        .collect()
}

/// What a `NAME=value` or `NAME+=value` word assigns: the name, the
/// value, and whether it appends.
fn assignment(word: &str) -> Option<(&str, &str, bool)> {
    let (name, value) = word.split_once('=')?;
    let bare = name.trim_start_matches('-');
    let (bare, append) = bare.strip_suffix('+').map_or((bare, false), |n| (n, true));
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let kebab = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let valid = if name.starts_with("--") {
        bare.starts_with(|c: char| c.is_ascii_alphabetic()) && bare.chars().all(kebab)
    } else if name.starts_with('-') {
        (bare.len() == 1 && bare.chars().all(plain))
            || (bare.starts_with(|c: char| c.is_ascii_alphabetic())
                && bare
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.'))
    } else {
        bare.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && bare.chars().all(plain)
    };
    valid.then_some((&name[..name.len() - usize::from(append)], value, append))
}

/// What a `$` reference is, and how many bytes it spans.
#[derive(Debug, PartialEq)]
enum Ref<'a> {
    /// `$NAME` or `${NAME}`.
    Name(&'a str, usize),
    /// `${NAME:-word}`, `${NAME-word}`, `${NAME:=word}`, `${NAME=word}`,
    /// `${NAME:+word}`, `${NAME+word}`, `${NAME:?word}`, `${NAME?word}`.
    Default {
        name: &'a str,
        word: &'a str,
        form: Form,
        len: usize,
    },
    /// `${NAME^}`, `${NAME,,}`…: the value upper- or lower-cased (every
    /// character, for the doubled sign).
    Case {
        name: &'a str,
        upper: bool,
        all: bool,
        len: usize,
    },
    /// `${NAME%pattern}`, `${NAME#pattern}`: the value with a suffix or a
    /// prefix taken off (the longest one, for `%%` and `##`).
    Strip {
        name: &'a str,
        pattern: &'a str,
        from_end: bool,
        longest: bool,
        len: usize,
    },
    /// `${NAME:offset}`, `${NAME:offset:length}`: a slice of the value (a
    /// negative offset counts from the end).
    Slice {
        name: &'a str,
        start: isize,
        take: Option<usize>,
        len: usize,
    },
    /// `${NAME/pat/rep}`, `${NAME//pat/rep}`: the value with the parts
    /// matching a literal `pat` replaced (the first, or every one; at the
    /// start for `/#`, at the end for `/%`).
    Replace {
        name: &'a str,
        pattern: &'a str,
        replacement: &'a str,
        all: bool,
        anchor: Anchor,
        len: usize,
    },
    /// `$`, `$1`, `${x^}`, anything else: names nothing.
    Nothing(usize),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Anchor {
    Prefix,
    Suffix,
    Anywhere,
}

/// An array index as arithmetic: a number (decimal, `0x` hexadecimal, a
/// leading `0` octal), `$NAME` or a bare `NAME` whose value the command
/// assigned (read as arithmetic in its turn), `+`, `-`, `*`, `/`, `%` and
/// parentheses. `None` when a name is not known or the rest is not read.
fn arith(src: &str, depth: u8, value: &dyn Fn(&str) -> Option<String>) -> Option<isize> {
    let mut parser = Arith {
        src,
        at: 0,
        depth,
        value,
    };
    let out = parser.sum()?;
    parser.blank();
    (parser.at == src.len()).then_some(out)
}

struct Arith<'a> {
    src: &'a str,
    at: usize,
    depth: u8,
    value: &'a dyn Fn(&str) -> Option<String>,
}

impl Arith<'_> {
    fn blank(&mut self) {
        while self.src[self.at..].starts_with([' ', '\t']) {
            self.at += 1;
        }
    }

    fn peek(&self) -> Option<char> {
        self.src[self.at..].chars().next()
    }

    fn sum(&mut self) -> Option<isize> {
        let mut out = self.product()?;
        loop {
            self.blank();
            match self.peek() {
                Some('+') => {
                    self.at += 1;
                    out = out.checked_add(self.product()?)?;
                }
                Some('-') => {
                    self.at += 1;
                    out = out.checked_sub(self.product()?)?;
                }
                _ => return Some(out),
            }
        }
    }

    fn product(&mut self) -> Option<isize> {
        let mut out = self.unit()?;
        loop {
            self.blank();
            match self.peek() {
                Some('*') => {
                    self.at += 1;
                    out = out.checked_mul(self.unit()?)?;
                }
                Some('/') => {
                    self.at += 1;
                    out = out.checked_div(self.unit()?)?;
                }
                Some('%') => {
                    self.at += 1;
                    out = out.checked_rem(self.unit()?)?;
                }
                _ => return Some(out),
            }
        }
    }

    fn unit(&mut self) -> Option<isize> {
        self.blank();
        match self.peek()? {
            '+' => {
                self.at += 1;
                self.unit()
            }
            '-' => {
                self.at += 1;
                Some(-self.unit()?)
            }
            '(' => {
                self.at += 1;
                let out = self.sum()?;
                self.blank();
                if self.peek() != Some(')') {
                    return None;
                }
                self.at += 1;
                Some(out)
            }
            '$' => {
                self.at += 1;
                self.name()
            }
            c if c.is_ascii_digit() => self.number(),
            c if c.is_ascii_alphabetic() || c == '_' => self.name(),
            _ => None,
        }
    }

    fn number(&mut self) -> Option<isize> {
        let digits: String = self.src[self.at..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        self.at += digits.len();
        if let Some(hex) = digits.strip_prefix("0x") {
            isize::from_str_radix(hex, 16).ok()
        } else if digits.len() > 1 && digits.starts_with('0') {
            isize::from_str_radix(&digits[1..], 8).ok()
        } else {
            digits.parse().ok()
        }
    }

    fn name(&mut self) -> Option<isize> {
        let name = &self.src[self.at..];
        let n = name
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .count();
        self.at += n;
        if n == 0 || self.depth == 0 {
            return None;
        }
        arith(&(self.value)(&name[..n])?, self.depth - 1, self.value)
    }
}

/// Whether the token ends the list of commands a pipeline belongs to.
fn ends_list(tok: &Tok) -> bool {
    matches!(
        tok,
        Tok::Op(Op::Semi | Op::Newline | Op::And | Op::Or | Op::Bg)
    )
}

/// What stands between a pipeline's text and the `read` that takes it:
/// whether the text comes behind lines of a file `cat` reads first, and
/// how many of its lines reach the read (`head -n 2`).
struct Ahead {
    late: bool,
    lines: Option<usize>,
}

/// Whether a pipeline's right side reads what it is handed, and what
/// stands between (`cat notes -`: the text comes behind a file's lines,
/// then only a `while` reads it, every line or none). A `read` in command
/// position reads, behind `tee`, `cat` or `head` — they hand the lines on.
fn reader_ahead(downstream: &[&Tok]) -> Option<Ahead> {
    let mut from = 0;
    let mut ahead = Ahead {
        late: false,
        lines: None,
    };
    while from < downstream.len() {
        let to = downstream[from..]
            .iter()
            .position(|tok| matches!(tok, Tok::Op(Op::Pipe | Op::PipeBoth)))
            .map_or(downstream.len(), |at| from + at);
        let segment = &downstream[from..to];
        let reads = segment.iter().enumerate().any(|(k, tok)| {
            match tok {
                Tok::Word(word) if READERS.contains(&basename(&word.text())) => k == 0 || matches!(
                    segment[k - 1],
                    Tok::Word(before) if matches!(
                        before.text().as_str(),
                        "while" | "until" | "if" | "then" | "elif" | "else" | "do" | "{" | "!" | "time" | "coproc"
                    )
                ) || matches!(
                    segment[k - 1],
                    Tok::Op(Op::Semi | Op::And | Op::Or | Op::Bg | Op::Open)
                ),
                _ => false,
            }
        });
        if reads {
            return Some(ahead);
        }
        let words: Vec<String> = segment
            .iter()
            .filter_map(|tok| match tok {
                Tok::Word(word) => Some(word.text()),
                _ => None,
            })
            .collect();
        let rest = &words[1..];
        let hands_on = match words.first().map(String::as_str).map(basename) {
            Some("tee") => true,
            // `cat`: its stdin as it is; behind a file's lines, still read by a `while`
            Some("cat") => {
                let operands: Vec<&str> = rest
                    .iter()
                    .map(String::as_str)
                    .filter(|word| *word == "-" || !word.starts_with('-'))
                    .collect();
                match operands.first().copied() {
                    Some("-") => true,
                    Some(_) if operands.contains(&"-") => {
                        ahead.late = true;
                        true
                    }
                    None => true,
                    Some(_) => false,
                }
            }
            Some("head") => match head_lines(rest) {
                Some(n) => {
                    ahead.lines = Some(ahead.lines.map_or(n, |m| m.min(n)));
                    true
                }
                None => false,
            },
            _ => false,
        };
        if !hands_on {
            return None;
        }
        from = to + 1;
    }
    None
}

/// The lines a text hands a `read`, cut to what reaches it.
fn fed_lines(text: &str, limit: Option<usize>) -> Vec<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    if let Some(limit) = limit {
        lines.truncate(limit);
    }
    lines
}

/// `head` handing on the first lines of what it is given: how many (ten
/// by default). `None` when it changes them — a count in bytes, lines
/// other than counted from the start, a file of its own.
fn head_lines(words: &[String]) -> Option<usize> {
    // a count of lines; `+2` and `-1` count from elsewhere
    let count_of = |text: &str| {
        (!text.starts_with(['+', '-']))
            .then(|| text.parse().ok())
            .flatten()
    };
    let mut count = 10usize;
    let mut value = false;
    for word in words {
        if value {
            value = false;
            count = count_of(word)?;
        } else if matches!(word.as_str(), "-n" | "--lines") {
            value = true;
        } else if let Some(n) = word.strip_prefix("--lines=") {
            count = count_of(n)?;
        } else if let Some(n) = word.strip_prefix("-n") {
            count = count_of(n)?;
        } else {
            // a file of its own, without the dash
            let flags = word.strip_prefix('-')?;
            // `-q` and `-v` change nothing; a bare number is a line count;
            // anything else (`-c`, `-z`) changes the lines
            if !flags.is_empty() && !flags.bytes().all(|b| b"qv".contains(&b)) {
                count = count_of(flags)?;
            }
        }
    }
    (!value).then_some(count)
}

/// The words a line splits into at `ifs` (the default blanks: runs
/// collapse, and the ends are trimmed).
fn fields<'a>(line: &'a str, ifs: &str) -> Vec<&'a str> {
    if ifs.is_empty() {
        return vec![line];
    }
    line.split(|c| ifs.contains(c))
        .filter(|word| !word.is_empty())
        .collect()
}

/// Whether a loop's body breaks out of it: the lines after the first may
/// never be read.
fn breaks(body: &[Tok]) -> bool {
    body.iter()
        .any(|tok| matches!(tok, Tok::Word(word) if word.text() == "break"))
}

/// What `${NAME:offset}` or `${NAME:offset:length}` takes.
fn slice_of(op: &str) -> Option<(isize, Option<usize>)> {
    let rest = op.strip_prefix(':')?.trim_start();
    let mut parts = rest.split(':');
    let start = parts.next()?.trim_start().parse::<isize>().ok()?;
    let take = match parts.next() {
        Some(take) => Some(take.trim_start().parse::<usize>().ok()?),
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((start, take))
}

/// `${NAME/pat/rep}`: the parts of the value matching `pat` (a glob, or
/// literal) replaced — the first, or every one; at the start for `/#`, at
/// the end for `/%`. `&` in the replacement is what matched.
fn replaced(value: &str, pattern: &str, replacement: &str, all: bool, anchor: Anchor) -> String {
    let literal = !has_glob(pattern);
    // the leftmost, longest match in `text`: its byte range
    let find = |text: &str| -> Option<(usize, usize)> {
        let bounds: Vec<usize> = text
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(text.len()))
            .collect();
        for (si, &start) in bounds.iter().enumerate() {
            if anchor == Anchor::Prefix && start != 0 {
                break;
            }
            for &end in bounds[si + 1..].iter().rev() {
                if anchor == Anchor::Suffix && end != text.len() {
                    continue;
                }
                let part = &text[start..end];
                let hits = if literal {
                    part == pattern
                } else {
                    glob_match(pattern.as_bytes(), part.as_bytes())
                };
                if hits && !(part.is_empty() && !literal) {
                    return Some((start, end));
                }
            }
        }
        None
    };
    let spell = |matched: &str| -> String {
        let mut out = String::new();
        let mut chars = replacement.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => out.extend(chars.next()),
                '&' if !literal => out.push_str(matched),
                c => out.push(c),
            }
        }
        out
    };
    let mut out = String::new();
    let mut rest = value;
    while let Some((start, end)) = find(rest) {
        out.push_str(&rest[..start]);
        out.push_str(&spell(&rest[start..end]));
        rest = &rest[end..];
        if !all {
            break;
        }
    }
    out.push_str(rest);
    out
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Form {
    /// `-`, `=`, `+`, `?`: for a variable that is not set.
    Unset(Default),
    /// `:-`, `:=`, `:+`, `:?`: for one that is not set or empty.
    Empty(Default),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Default {
    Word,
    Assign,
    Plus,
    Ask,
}

fn reference(s: &str) -> Ref<'_> {
    let body = &s[1..];
    let Some(inner) = body.strip_prefix('{') else {
        // `$@`, `$*`: every positional parameter
        if matches!(body.chars().next(), Some('@' | '*')) {
            return Ref::Name(&body[..1], 2);
        }
        let len = body
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .count();
        return Ref::Name(&body[..len], len + 1);
    };
    let (mut depth, mut end) = (0usize, None);
    for (i, c) in inner.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                if depth == 0 {
                    end = Some(i);
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    let Some(end) = end else {
        return Ref::Nothing(1);
    };
    let inner = &inner[..end];
    let n = inner
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .count();
    let (name, op) = inner.split_at(n);
    let len = end + 3;
    // `${NAME[0]}`, `${NAME[@]}`: an element of an array the command assigned,
    // sliced too
    if op.starts_with('[')
        && !name.is_empty()
        && let Some(close) = op.find(']')
    {
        let rest = &op[close + 1..];
        if rest.is_empty() {
            return Ref::Name(inner, len);
        }
        if let Some((start, take)) = slice_of(rest) {
            return Ref::Slice {
                name: &inner[..n + close + 1],
                start,
                take,
                len,
            };
        }
        return Ref::Nothing(len);
    }
    // `${NAME^}`, `${NAME^^}`, `${NAME,}`, `${NAME,,}`: the value in another case
    if let Some((upper, all)) = [
        ("^^", true, true),
        ("^", true, false),
        (",,", false, true),
        (",", false, false),
    ]
    .into_iter()
    .find_map(|(sign, upper, all)| op.strip_prefix(sign).map(|_| (upper, all)))
        && !name.is_empty()
    {
        return Ref::Case {
            name,
            upper,
            all,
            len,
        };
    }
    // `${NAME%pat}`, `${NAME#pat}` (twice: the longest match): a strip of the value
    let strip = [
        ("%%", true, true),
        ("%", true, false),
        ("##", false, true),
        ("#", false, false),
    ]
    .into_iter()
    .find_map(|(sign, from_end, longest)| {
        op.strip_prefix(sign).map(|pat| (from_end, longest, pat))
    });
    if let Some((from_end, longest, pattern)) = strip
        && !name.is_empty()
        && !pattern.contains('$')
    {
        return Ref::Strip {
            name,
            pattern,
            from_end,
            longest,
            len,
        };
    }
    // `${NAME/pat/rep}`…: a part of the value replaced, when `pat` is literal
    if !name.is_empty()
        && let Some((all, rest)) = op
            .strip_prefix("//")
            .map(|rest| (true, rest))
            .or_else(|| op.strip_prefix('/').map(|rest| (false, rest)))
    {
        let (anchor, rest) = match rest.strip_prefix('#') {
            Some(rest) => (Anchor::Prefix, rest),
            None => match rest.strip_prefix('%') {
                Some(rest) => (Anchor::Suffix, rest),
                None => (Anchor::Anywhere, rest),
            },
        };
        let (pattern, replacement) = rest.split_once('/').unwrap_or((rest, ""));
        if !pattern.is_empty() && !pattern.contains('$') && !replacement.contains('$') {
            return Ref::Replace {
                name,
                pattern,
                replacement,
                all,
                anchor,
                len,
            };
        }
    }
    // `${NAME:5}`, `${NAME:5:2}`: a slice of the value
    if let Some((start, take)) = slice_of(op)
        && !name.is_empty()
    {
        return Ref::Slice {
            name,
            start,
            take,
            len,
        };
    }
    // `${!NAME}`: the value of the variable `NAME` names, sliced too
    if name.is_empty()
        && let Some(target) = op.strip_prefix('!')
    {
        let n = target
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .count();
        if n > 0 {
            let whole = &inner[..n + 1];
            let rest = &target[n..];
            if rest.is_empty() {
                return Ref::Name(whole, len);
            }
            if let Some((start, take)) = slice_of(rest) {
                return Ref::Slice {
                    name: whole,
                    start,
                    take,
                    len,
                };
            }
            return Ref::Name(whole, len);
        }
    }
    let found = [
        (":-", Form::Empty(Default::Word)),
        ("-", Form::Unset(Default::Word)),
        (":=", Form::Empty(Default::Assign)),
        ("=", Form::Unset(Default::Assign)),
        (":+", Form::Empty(Default::Plus)),
        ("+", Form::Unset(Default::Plus)),
        (":?", Form::Empty(Default::Ask)),
        ("?", Form::Unset(Default::Ask)),
    ]
    .into_iter()
    .find_map(|(sign, form)| op.strip_prefix(sign).map(|word| (form, word)));
    let Some((form, word)) = found else {
        // An operator this scan does not read (`${P:0:$((${#P}-5))}`,
        // `${P@Q}`): the whole value is read rather than nothing.
        return if name.is_empty() {
            Ref::Nothing(len)
        } else {
            Ref::Name(name, len)
        };
    };
    if name.is_empty() {
        return Ref::Nothing(len);
    }
    Ref::Default {
        name,
        word,
        form,
        len,
    }
}

/// The words an array literal holds from the `(` at `open`, and the index
/// after its `)`.
fn array_elements(toks: &[Tok], open: usize) -> (Vec<String>, usize) {
    let mut depth = 0usize;
    let mut elements = Vec::new();
    for (i, tok) in toks.iter().enumerate().skip(open) {
        match tok {
            Tok::Op(Op::Open) => depth += 1,
            Tok::Op(Op::Close) => {
                depth -= 1;
                if depth == 0 {
                    return (elements, i + 1);
                }
            }
            Tok::Word(word) if depth == 1 && word.is_plain() => elements.push(word.text()),
            _ => {}
        }
    }
    (elements, toks.len())
}

/// git subcommands whose operands are references.
const GIT_REFS: [&str; 22] = [
    "branch",
    "rev-parse",
    "merge",
    "rebase",
    "tag",
    "describe",
    "switch",
    "cherry-pick",
    "revert",
    "log",
    "diff",
    "show",
    "fetch",
    "push",
    "pull",
    "ls-tree",
    "cat-file",
    "rev-list",
    "merge-base",
    "range-diff",
    "shortlog",
    "worktree",
];

/// git options whose value is a reference (`git restore --source x`).
const GIT_REF_FLAGS: [&str; 3] = ["--source", "-s", "--onto"];

/// `pwd`, with whatever flags: the directory in effect.
fn is_pwd(body: &str) -> bool {
    body.split_whitespace().next() == Some("pwd")
}

/// The value with the shortest (or longest) suffix or prefix that matches
/// `pattern` taken off; the value itself when nothing matches.
fn strip<'a>(value: &'a str, pattern: &str, from_end: bool, longest: bool) -> &'a str {
    let matches = |part: &str| glob_match(pattern.as_bytes(), part.as_bytes());
    let parts: Vec<&str> = value
        .char_indices()
        .map(|(i, _)| &value[i..])
        .chain(std::iter::once(""))
        .collect();
    if from_end {
        let suffixes = parts.into_iter().filter(|part| matches(part));
        match if longest {
            suffixes.max_by_key(|part| part.len())
        } else {
            suffixes.min_by_key(|part| part.len())
        } {
            Some(suffix) => &value[..value.len() - suffix.len()],
            None => value,
        }
    } else {
        let prefixes: Vec<&str> = value
            .char_indices()
            .map(|(i, _)| &value[..i + value[i..].chars().next().map_or(0, char::len_utf8)])
            .chain(std::iter::once(""))
            .collect();
        let prefixes = prefixes.into_iter().filter(|part| matches(part));
        match if longest {
            prefixes.max_by_key(|part| part.len())
        } else {
            prefixes.min_by_key(|part| part.len())
        } {
            Some(prefix) => &value[prefix.len()..],
            None => value,
        }
    }
}

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// `>&2`, `<&-`: a descriptor, not a file.
fn is_fd(word: &str) -> bool {
    word == "-" || (!word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()))
}

fn has_glob(word: &str) -> bool {
    word.contains(['*', '?', '['])
}

/// Every spelling a word may expand to: the `{a,b}` alternatives, and an
/// extended glob's (`@(a|b)`, read as alternation; `!(…)` as anything).
fn alternatives(word: &str) -> Vec<String> {
    let mut text = word.to_string();
    while let Some(open) = ["@(", "?(", "+(", "*(", "!("]
        .iter()
        .filter_map(|m| text.find(m))
        .min()
    {
        let (before, from) = text.split_at(open);
        let (inner, end) = matching(&from[2..].chars().collect::<Vec<_>>(), ')');
        // `end` counts characters: what follows the closer is read so
        let after: String = from[2..].chars().skip(end).collect();
        if from.starts_with("!(") {
            text = format!("{before}*{after}");
            continue;
        }
        // `?(x)` stands for `x` or nothing; `@(a|b)` for `a` or `b`: a
        // brace's alternatives, by its commas
        let inner = match &from[..2] {
            "?(" | "*(" => format!("|{inner}").replace('|', ","),
            "@(" => inner.replace('|', ","),
            _ => inner,
        };
        // one alternative is the text itself; several are a brace's
        text = if inner.contains(',') {
            format!("{before}{{{inner}}}{after}")
        } else {
            format!("{before}{inner}{after}")
        };
    }
    brace_expand(&text)
}

/// `*`, `?` and `[…]` (with `[:class:]`), over bytes.
fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    match pat.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => {
            glob_match(rest, text) || text.split_first().is_some_and(|(_, t)| glob_match(pat, t))
        }
        Some((b'?', rest)) => text.split_first().is_some_and(|(_, t)| glob_match(rest, t)),
        Some((b'[', rest)) => {
            let Some((negated, set, after)) = bracket(rest) else {
                return false;
            };
            let Some((&first, t)) = text.split_first() else {
                return false;
            };
            in_set(first, set) != negated && glob_match(after, t)
        }
        Some((&p, rest)) => text
            .split_first()
            .is_some_and(|(&t, tr)| p == t && glob_match(rest, tr)),
    }
}

/// `[`…`]`: whether the set is negated, the set, and what follows it.
fn bracket(pat: &[u8]) -> Option<(bool, &[u8], &[u8])> {
    let (negated, pat) = match pat.split_first() {
        Some((b'!' | b'^', rest)) => (true, rest),
        _ => (false, pat),
    };
    // a `]` first in the set is a literal member
    let start = usize::from(pat.first() == Some(&b']'));
    let end = start + pat[start..].iter().position(|&b| b == b']')?;
    let set = &pat[..end];
    let mut after = &pat[end + 1..];
    // `[:alpha:]`: the class is the set, and its own `]` closes the bracket
    if set.starts_with(b"[:") && after.first() == Some(&b']') {
        after = &after[1..];
    }
    Some((negated, set, after))
}

fn in_set(c: u8, set: &[u8]) -> bool {
    if let Some(class) = set.strip_prefix(b"[:").and_then(|s| s.strip_suffix(b":")) {
        return match class {
            b"alpha" => c.is_ascii_alphabetic(),
            b"digit" => c.is_ascii_digit(),
            b"alnum" => c.is_ascii_alphanumeric(),
            b"upper" => c.is_ascii_uppercase(),
            b"lower" => c.is_ascii_lowercase(),
            b"space" => c.is_ascii_whitespace(),
            b"punct" => c.is_ascii_punctuation(),
            b"word" => c.is_ascii_alphanumeric() || c == b'_',
            b"blank" => matches!(c, b' ' | b'\t'),
            b"xdigit" => c.is_ascii_hexdigit(),
            b"graph" | b"print" => c.is_ascii_graphic(),
            b"cntrl" => c.is_ascii_control(),
            _ => false,
        };
    }
    let mut i = 0;
    while i < set.len() {
        if i + 2 < set.len() && set[i + 1] == b'-' {
            if set[i] <= c && c <= set[i + 2] {
                return true;
            }
            i += 3;
        } else if set[i] == c {
            return true;
        } else {
            i += 1;
        }
    }
    false
}

/// The `{a,b}` alternatives of a word.
fn brace_expand(word: &str) -> Vec<String> {
    let Some(open) = word.find('{') else {
        return vec![word.to_string()];
    };
    let mut depth = 0usize;
    let mut alternatives = 1usize;
    let mut close = None;
    for (i, b) in word.bytes().enumerate().skip(open + 1) {
        match b {
            b'{' => depth += 1,
            b'}' => {
                if depth == 0 {
                    close = Some(i);
                    break;
                }
                depth -= 1;
            }
            b',' if depth == 0 => alternatives += 1,
            _ => {}
        }
    }
    let Some(close) = close else {
        return vec![word.to_string()];
    };
    let inner = &word[open + 1..close];
    // `{a}` without a comma is literal
    if alternatives < 2 {
        return vec![word.to_string()];
    }
    let mut out = Vec::new();
    for part in split_alternatives(inner) {
        let joined = format!("{}{part}{}", &word[..open], &word[close + 1..]);
        out.extend(brace_expand(&joined));
        if out.len() > 1024 {
            break;
        }
    }
    out
}

/// The alternatives of `a,b,c` at the top level (nested braces keep their
/// commas).
fn split_alternatives(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    /// A real scratch tree, so a `cd` lands where bash's would: `<root>/ws`
    /// with `secret/`, `a/b/`, `src/`, `sub/` and `nota.md`, and `HOME =
    /// <root>/home/u` (with `tmp/`). Paths are shown from `<root>`.
    fn ws() -> &'static Path {
        static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        ROOT.get_or_init(|| {
            let root = std::env::temp_dir().join(format!("ka-scan-unit-{}", std::process::id()));
            for dir in [
                "ws/secret/sub",
                "ws/a/b",
                "ws/src/a",
                "ws/sub",
                "home/u/tmp",
            ] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            // `l` and `l2` are links, so a `cd` through them can be followed
            std::os::unix::fs::symlink("src/a", root.join("ws/l")).unwrap();
            std::os::unix::fs::symlink("secret/sub", root.join("ws/l2")).unwrap();
            std::fs::write(root.join("ws/nota.md"), "NOTA\n").unwrap();
            root
        })
    }

    fn paths(command: &str) -> Vec<BashPath> {
        bash_paths(command, &ws().join("ws"), Some(&ws().join("home/u")))
    }

    #[test]
    fn a_variable_in_text_handed_to_a_shell_by_a_pipe_is_read() {
        let has = |cmd: &str, needle: &str| {
            paths(cmd)
                .iter()
                .any(|p| p.path.display().to_string().contains(needle))
        };
        for cmd in [
            "P=/abs/deny/secret.txt; echo \"cat ${P}\" | sh",
            "P=/abs/deny/secret.txt; echo \"cat ${P}\" | bash",
            "P=/abs/deny/secret.txt; printf 'cat %s\\n' \"${P}\" | sh",
            "P=/abs/deny/secret.txt; printf 'cat %s\\n' \"${P}\" | sh",
            "P=/abs/deny/secret.txt; Q=$P; echo \"cat ${Q}\" | sh",
        ] {
            assert!(has(cmd, "/abs/deny/secret.txt"), "{cmd}: {:?}", paths(cmd));
        }
        // A variable nobody assigned stays unknown, as the shell leaves it
        assert!(paths("echo \"cat ${NOPE}\" | sh").is_empty());
    }

    #[test]
    fn a_slice_or_operator_the_scan_cannot_spell_reads_the_whole_value() {
        let has = |cmd: &str, needle: &str| {
            paths(cmd)
                .iter()
                .any(|p| p.path.display().to_string().contains(needle))
        };
        for cmd in [
            "P=/abs/deny/secret.txt; cat \"${P:0:$((${#P}-5))}\"",
            "P=/abs/deny/secret.txt; cat \"${P@Q}\"",
            "P=/abs/deny/secret.txt; e=P; cat \"${!e}\"",
            "P=/abs/deny/secret.txt; cat \"${P:0:${#P}}\"",
        ] {
            assert!(has(cmd, "/abs/deny"), "{cmd}: {:?}", paths(cmd));
        }
    }

    #[test]
    fn a_named_user_home_is_refused_not_guessed() {
        let cwd = ws().join("ws");
        let home = ws().join("home/u");
        for cmd in [
            "cat ~root/.ka-agent/x",
            "cd ~root && cat x",
            "ls ~postgres/data",
        ] {
            assert!(
                unreadable_path(cmd, &cwd, Some(&home)).is_some(),
                "{cmd} names a user's home"
            );
        }
        // quoted: a literal name in the workspace, never a home
        assert_eq!(unreadable_path("cat \"~root/x\"", &cwd, Some(&home)), None);
        // `~/`, `~+`, `~-` and a plain command are read as before
        for cmd in ["cat ~/x", "cd ~+ && ls", "ls -la", "cat ~"] {
            assert_eq!(unreadable_path(cmd, &cwd, Some(&home)), None, "{cmd}");
        }
    }

    /// The path as it reads from the scratch tree: from the workspace when
    /// it is inside it, else from the tree's root.
    fn shown(path: &Path) -> String {
        let spelled = path.display().to_string();
        let root = ws().display().to_string();
        let workspace = format!("{root}/ws");
        if let Some(rel) = spelled.strip_prefix(&format!("{workspace}/")) {
            return rel.to_string();
        }
        if spelled == workspace {
            return "/ws".to_string();
        }
        spelled
            .strip_prefix(&root)
            .map_or_else(|| spelled.clone(), |rest| rest.to_string())
    }

    /// The paths a command names, as they read from the workspace.
    fn rels(command: &str) -> Vec<String> {
        paths(command).iter().map(|p| shown(&p.path)).collect()
    }

    /// The reason the hook gives for a path that lands in `hit`.
    fn deny(hit: &Path, cd: bool) -> String {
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

    fn secret() -> PathBuf {
        ws().join("ws/secret")
    }

    /// The paths of `command` that land in `dir`, as they read from the
    /// scratch tree's root.
    fn into(command: &str, dir: &Path) -> Vec<String> {
        let dirs = [dir.to_path_buf()];
        paths(command)
            .into_iter()
            .filter(|p| {
                lands(
                    &resolve(&p.path),
                    p.pattern.then_some(p.path.as_path()),
                    &dirs,
                )
                .is_some()
            })
            .map(|p| shown(&p.path))
            .collect()
    }

    #[test]
    fn paths_are_spelled_against_the_command_cwd() {
        // absolute ones as they are; a bare name is no path by itself, and a
        // bare name after a `cd` is covered by the `cd`
        assert_eq!(rels("cat /etc/app.conf"), ["/etc/app.conf"]);
        assert_eq!(rels("ls /etc/"), ["/etc/"]);
        assert_eq!(rels("cd /etc && cat app.conf"), ["/etc"]);
        // the hook's cwd: a relative path lands there
        let named: Vec<String> = bash_paths("ls src/", Path::new("/opt"), None)
            .iter()
            .map(|p| p.path.display().to_string())
            .collect();
        assert_eq!(named, ["/opt/src/"]);
        // words that are not paths and redirects without targets never appear
        assert!(rels("echo hi && ls -la").is_empty());
        // quotes are dropped, so a quoted path is one word
        assert_eq!(rels("rm '/root/secret'"), ["/root/secret"]);
        assert_eq!(rels("rm '/root/secret file'"), ["/root/secret file"]);
        assert_eq!(rels("echo x > 'my file.txt'"), ["my file.txt"]);
    }

    #[test]
    fn redirect_targets_are_paths_however_they_are_spelled() {
        for command in [
            "cat nota.md > secret/out.txt",
            "cat nota.md >>secret/out.txt",
            "cat nota.md 2> secret/err.txt",
            "cat nota.md &> secret/all.txt",
            "cat nota.md > secret/new.txt 2>&1",
            "cat nota.md 1>secret/one.txt",
            "cat nota.md >| secret/clobber.txt",
            "cat nota.md <> secret/rw.txt",
            "echo hi > \"secret/q.txt\"",
            "echo hi > ./secret/dot.txt",
            "echo hi >secret/glued.txt",
        ] {
            assert!(!into(command, &secret()).is_empty(), "{command}");
        }
        // a descriptor copy, a here-string, a missing target: no file
        assert!(into("cat nota.md 2>&1", &secret()).is_empty());
        assert!(into("cat <<< secret/plan.txt", &secret()).is_empty());
    }

    #[test]
    fn a_cd_is_followed_through_the_command() {
        // a `cd` names its target; a bare name after it is covered by it
        for command in [
            "cd secret && cat plan.txt",
            "cd secret; cat plan.txt",
            "cd secret\ncat plan.txt",
            "cd secret && ls",
        ] {
            assert_eq!(into(command, &secret()), ["secret"], "{command}");
        }
        // what follows a `cd` and spells a directory is read from there
        assert_eq!(
            into("cd secret && cat ./plan.txt", &secret()),
            ["secret", "secret/./plan.txt"]
        );
        // a `cd` that may not have run: both directories are read
        let named = into("false && cd secret; cat plan.txt", &secret());
        assert_eq!(named, ["secret"]);
        // `pushd` and `cd -` through the directory stack
        let named = into("pushd secret; popd; cat plan.txt", &secret());
        assert!(named.contains(&"secret".to_string()), "{named:?}");
    }

    #[test]
    fn a_cd_stays_inside_its_subshell_pipeline_or_background_job() {
        // the `cd` and the write in one segment of a pipeline, a subshell or
        // a background list: the write lands where the `cd` put it
        for command in [
            "(cd secret && echo no > y.txt)",
            "cd secret && echo no > y.txt | cat",
            "{ cd secret && echo no > y.txt; } &",
            "cd secret && echo no > y.txt &",
            "(cd secret && echo no > y.txt) &",
        ] {
            assert_eq!(
                into(command, &secret()),
                ["secret", "secret/y.txt"],
                "{command}"
            );
        }
        // a compound command that is no pipeline keeps its `cd`, as the shell
        // does; a brace group always runs, so the one directory is read
        assert_eq!(rels("{ cd a; }; echo > out.txt"), ["a", "a/out.txt"]);
        assert_eq!(
            rels("if true; then cd a; fi; echo > out.txt"),
            ["a", "out.txt", "a/out.txt"]
        );
        // the directory stack: `pushd` remembers where it came from, `popd` returns there
        assert_eq!(
            rels("pushd secret && echo no > w.txt; popd; echo > o.txt"),
            ["secret", "secret/w.txt", "o.txt"]
        );
        // `pushd -n` changes no directory: the write lands where it stood
        assert_eq!(rels("pushd -n secret && echo no > w.txt"), ["w.txt"]);
    }

    #[test]
    fn the_cd_is_found_behind_every_prefix() {
        for command in [
            "FOO=1 cd secret && echo no > w.txt",
            "`cd secret && echo no > w.txt`",
            "time -p cd secret && echo no > w.txt",
            "time --quiet cd secret && echo no > w.txt",
            "x=$(true) cd secret && echo no > w.txt",
            "command cd secret && echo no > w.txt",
        ] {
            assert_eq!(rels(command), ["secret", "secret/w.txt"], "{command}");
        }
        // inside a compound or a definition the write is read where the `cd`
        // put it, and where the body began (the body may never run)
        // a body that may not run still writes behind its `cd` only, when
        // it runs: read there, and nowhere else
        for command in [
            "if true; then cd secret && echo no > w.txt; fi",
            "case $x in a) cd secret && echo no > w.txt;; esac",
            "case $x in a) :; cd secret && echo no > w.txt;; esac",
        ] {
            assert_eq!(rels(command), ["secret", "secret/w.txt"], "{command}");
        }
        // a brace group always runs: read where its `cd` put it
        assert_eq!(
            rels("{ cd secret && echo no > w.txt; }"),
            ["secret", "secret/w.txt"]
        );
        // a definition's body runs where it is called: read there, and only
        // when something calls it
        for command in [
            "function f { cd secret && echo no > w.txt; }; f",
            "f() { cd secret && echo no > w.txt; }; f",
            "function f() { cd secret && echo no > w.txt; }; f",
        ] {
            assert_eq!(rels(command), ["secret", "secret/w.txt"], "{command}");
        }
        for command in [
            "function f { cd secret && echo no > w.txt; }; echo done",
            "f() { cd secret && echo no > w.txt; }",
        ] {
            assert!(rels(command).is_empty(), "{command}");
        }
        // a redirect names its file wherever it stands; the command word and the `cd` follow it
        assert_eq!(
            rels("cd 2>/dev/null secret && echo no > w.txt"),
            ["/dev/null", "secret", "secret/w.txt"]
        );
        assert_eq!(
            rels("</dev/null cd secret && echo no > w.txt"),
            ["/dev/null", "secret", "secret/w.txt"]
        );
        assert_eq!(
            rels("2>/dev/null cd secret && echo no > w.txt"),
            ["/dev/null", "secret", "secret/w.txt"]
        );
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
            rels("cat <<E > notes.md\nsecret/x.txt\nE\ncd secret && cat ./x.txt"),
            ["notes.md", "secret", "secret/./x.txt"]
        );
        // `<<-` strips leading tabs; two heredocs on one line; an unterminated one
        assert!(rels("cat <<-EOF\n\tbody secret/x.txt\n\tEOF").is_empty());
        assert!(rels("cat <<A <<B\nsecret/x.txt\nA\n/y.txt\nB").is_empty());
        assert!(rels("cat <<EOF\nsecret/x.txt").is_empty());
        // every opener: a quoted or separated delimiter, a descriptor before it, glued to the command
        for opener in [
            "<< \"EOF\"",
            "<< EOF",
            "<< 'EOF'",
            "<<- 'EOF'",
            "0<<EOF",
            "<<EOF",
        ] {
            assert_eq!(
                rels(&format!("cat {opener} > notes.md\nsecret/x.txt\nEOF")),
                ["notes.md"]
            );
        }
        assert_eq!(
            rels("cat<<EOF > notes.md\nsee secret/plan.txt\nEOF"),
            ["notes.md"]
        );
        // a here-string is text, not a file
        assert!(rels("cat <<<secret/x.txt").is_empty());
        assert!(rels("cat <<< secret/plan.txt").is_empty());
    }

    #[test]
    fn a_quoted_heredoc_lookalike_opens_nothing() {
        // the quoted word is an argument; the next line is a command
        assert_eq!(
            rels("echo '<<EOF'\ncd secret && echo no > w1.txt\nEOF"),
            ["secret", "secret/w1.txt"]
        );
        assert_eq!(
            rels("echo '<<X'\ncat secret/plan.txt > copied.txt"),
            ["secret/plan.txt", "copied.txt"]
        );
        assert_eq!(
            rels("echo \"<<X\" \\\n\ncat secret/plan.txt > copy.txt\nX"),
            ["secret/plan.txt", "copy.txt"]
        );
        // arithmetic shifts
        assert_eq!(
            rels("echo $(( 1<<2 ))\ncat secret/y.txt\n2"),
            ["secret/y.txt"]
        );
        assert_eq!(rels("(( 1<<2 ))\ncat secret/y.txt\n2"), ["secret/y.txt"]);
        // `let x=1<<2`: the shell too reads a heredoc there, and the next lines are its body
        assert!(rels("let x=1<<2\ncat nota.md\n2").is_empty());
    }

    #[test]
    fn comments_are_not_read() {
        assert!(rels("echo hi # see secret/plan.txt").is_empty());
        assert!(rels("# secret/ is denied so keep out of it\ncargo --version").is_empty());
        assert!(
            rels("cat secret/plan.txt # read it").starts_with(&["secret/plan.txt".to_string()])
        );
        // a `#` inside a word is part of it
        assert_eq!(rels("cat a#b/x"), ["a#b/x"]);
    }

    #[test]
    fn a_line_continuation_joins_the_word() {
        for command in [
            "cat \\\nsecret/plan.txt",
            "cat sec\\\nret/plan.txt",
            "cd se\\\ncret && cat plan.txt",
        ] {
            assert!(!into(command, &secret()).is_empty(), "{command:?}");
        }
    }

    #[test]
    fn a_quoted_parenthesis_opens_no_subshell() {
        // `echo`'s own argument is text; the write that follows is read against the workspace
        assert_eq!(
            rels("echo \"(\" cd /tmp; echo no > secret/y.txt"),
            ["secret/y.txt"]
        );
    }

    #[test]
    fn a_cd_that_cannot_be_followed_is_read_as_a_no_op() {
        // `-` is the previous directory, `$D` an expansion: the names after it are read against the last known one
        assert_eq!(rels("cd - && echo > out.txt"), ["out.txt"]);
        assert_eq!(
            rels("cd $D && echo > out.txt && cat /etc/hosts"),
            ["out.txt", "/etc/hosts"]
        );
        assert_eq!(
            // the expansion of `cd $(…)/x` is not known: what follows stays where it was
            rels("cd $(ls secret/b.txt)/x && echo > out.txt"),
            ["secret/b.txt", "out.txt"]
        );
        // `$PWD` is the directory in effect
        assert_eq!(
            rels("cd $PWD && echo no > secret/y.txt"),
            ["/ws", "secret/y.txt"]
        );
        assert_eq!(
            rels("cd \"$PWD/secret\" && echo no > w.txt"),
            ["secret", "secret/w.txt"]
        );
        // a glob target is read as what it may match; where it lands is not known, so nothing changes
        assert_eq!(rels("cd secre* && echo > w.txt"), ["secre*", "w.txt"]);
    }

    #[test]
    fn scripts_handed_to_a_shell_are_commands() {
        for command in [
            "bash -c \"cd secret && echo no > w.txt\"",
            "sh -c 'cd secret && echo no > w.txt'",
            "bash -lc 'cd secret && echo no > w.txt'",
            "sudo bash -c 'cat secret/plan.txt'",
            "find . -exec sh -c 'cat secret/plan.txt' \\;",
            "echo \"$(cd secret && cat plan.txt)\"",
            "echo `cd secret && cat plan.txt`",
            "eval \"cd secret && echo no > w.txt\"",
            "eval cd secret '&&' cat plan.txt",
            "cat <(cat secret/plan.txt)",
            "cat >(cat secret/plan.txt)",
            "echo $(( $(cat secret/plan.txt) ))",
        ] {
            assert!(!into(command, &secret()).is_empty(), "{command}");
        }
        // other programs read their arguments themselves
        assert!(rels("python3 -c \"import os; print(os.getcwd())\"").is_empty());
        // `sh script.sh`: the file is a path like any other
        assert_eq!(rels("bash secret/run.sh"), ["secret/run.sh"]);
    }

    #[test]
    fn directory_flags_and_the_directory_stack() {
        assert_eq!(rels("git -C secret status"), ["secret"]);
        assert_eq!(
            rels("tar -czf /tmp/x.tgz -C secret ."),
            ["/tmp/x.tgz", "secret"]
        );
        for command in ["cp a.txt -t secret", "cp --tar=secret a.txt"] {
            let mut named = rels(command);
            named.sort();
            assert_eq!(named, ["a.txt", "secret"], "{command}");
        }
        let mut named = rels("cp --target-directory=secret a.txt");
        named.sort();
        assert_eq!(named, ["a.txt", "secret"]);
        // a shell's name behind another command is still a path it reads
        assert!(rels("cp -r dash out/").iter().any(|n| n == "dash"));
        // glued to the short flag, or the program's own
        for command in [
            "git -Csecret status",
            "make -Csecret",
            "tar -Csecret -cf x.tar .",
            "cp -tsecret a.txt",
            "unzip x.zip -dsecret",
        ] {
            // the directory glued to the flag is read (so is, for some, a
            // bare operand of theirs)
            assert!(rels(command).iter().any(|n| n == "secret"), "{command}");
        }
        // a flag glued to a path: the path is read
        assert_eq!(rels("tar -c -fsecret/out.tgz ."), ["secret/out.tgz"]);
        assert_eq!(
            rels("touch -rsecret/plan.txt y.txt"),
            ["secret/plan.txt", "y.txt"]
        );
        // a short flag is the program's own: `sort -t :` separates fields
        assert!(rels("sort -t : notes.csv").is_empty());
        assert_eq!(rels("xargs -t cat secret/plan.txt"), ["secret/plan.txt"]);
    }

    #[test]
    fn assigned_values_are_read_kebab_flags_included() {
        assert_eq!(
            rels("rsync -ab --backup-dir=$PWD/secret/bak a/ b/"),
            ["secret/bak", "a/", "b/"]
        );
        assert_eq!(
            rels("curl --output-dir=secret/dl https://h/x"),
            ["secret/dl"]
        );
        assert_eq!(
            rels("wget --directory-prefix=secret/dl https://h/x"),
            ["secret/dl"]
        );
        assert_eq!(
            rels("curl --log-file=secret/log.txt https://h/x"),
            ["secret/log.txt"]
        );
        assert_eq!(
            rels("dd if=/dev/zero of=secret/y.txt bs=1"),
            ["/dev/zero", "secret/y.txt"]
        );
        assert_eq!(rels("tool --flag path=/etc/app.conf"), ["/etc/app.conf"]);
        // a URL is no path
        assert!(rels("curl --url=https://h/a/b").is_empty());
        // a quoted glob is the program's pattern
        assert_eq!(rels("rsync -a --exclude='secret/*' a/ b/"), ["a/", "b/"]);
        // an option glued to an include path reads it
        assert_eq!(
            rels("cmd -Isecret/inc k=secret/x http://h/a/b secret x*.txt"),
            ["secret/inc", "secret/x"]
        );
    }

    #[test]
    fn quotes_read_like_the_shell() {
        // an escaped quote inside double quotes does not end them
        assert_eq!(rels("echo \"\\\"\"> secret/out.txt"), ["secret/out.txt"]);
        assert_eq!(rels("cat $'secret'/y.txt"), ["secret/y.txt"]);
        assert_eq!(rels("cat \"secret/plan.txt\""), ["secret/plan.txt"]);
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
        // not paths: a URL, a bare glob, a bare word, a remote
        assert!(rels("http://h/a/b x*.txt secret user@host:/x host:/x 12:30").is_empty());
        // `=`, `@` and `:` in a later component are part of the name
        for command in [
            "cat secret/a=b.txt",
            "cat secret/@y.txt",
            "cp secret/log:2024.txt ./",
        ] {
            assert_eq!(rels(command), [command.split(' ').nth(1).unwrap()],);
        }
        // plain prose with a slash is collected too: like an echoed absolute
        // path, it only ever matters where it lands
        assert_eq!(rels("cat and/or y/n"), ["and/or", "y/n"]);
        // `echo`'s own words are text
        assert!(rels("echo and/or y/n").is_empty());
    }

    #[test]
    fn globs_and_braces_name_what_they_may_expand_to() {
        for command in [
            "cat secret/*.txt",
            "cat secret/?.txt",
            "cat sec?et/plan.txt",
            "cat [s]ecret/plan.txt",
            "mv secret/{a,b}.txt ./",
            "echo pwned | tee secret/*.txt",
            "cat s*/plan.txt",
        ] {
            let hits = into(command, &secret());
            assert!(!hits.is_empty(), "{command}");
        }
        // a `cd` matches its target against the denied directories
        for command in [
            "cd secre? && echo no > w.txt",
            "cd {secret,other} && cat plan.txt",
        ] {
            assert!(!into(command, &secret()).is_empty(), "{command}");
        }
        // a bare glob names no path: it is the program's or the sandbox's business
        assert!(rels("cat x*.txt secret").is_empty());
        // a quoted pattern is read by the program, not spelled by the shell —
        // unless it is dot-spelled, which is read wherever it appears, or
        // git's, which expands its pathspecs itself
        assert!(rels("find . -name \"*.rs\" -not -path \"target/*\"").is_empty());
        assert_eq!(rels("find . -name \"*.rs\" -exec cat {} +"), ["**/*.rs"]);
        assert_eq!(rels("git rm \"secret/*\""), ["secret/*"]);
        assert!(!into("git add 'secret/*.txt'", &secret()).is_empty());
        assert!(rels("find . -path \"./secret/*\" -print").is_empty());
        assert_eq!(rels("find . -path \"./secret/*\" -delete"), ["./secret/*"]);
        // no match: another directory
        assert!(into("cat other/*.txt", &secret()).is_empty());
        assert!(into("cat secretiveness/x", &secret()).is_empty());
    }

    #[test]
    fn a_symlink_made_earlier_in_the_command_is_followed() {
        for command in [
            "ln -s secret s5 && echo no > s5/y.txt",
            &format!("ln -s {} s7 && cat s7/plan.txt", secret().display()),
            "ln -s secret s5 && cd s5 && cat plan.txt",
            "ln -sf secret s5; cat s5/plan.txt",
        ] {
            assert!(!into(command, &secret()).is_empty(), "{command}");
        }
    }

    #[test]
    fn a_relative_write_into_a_deny_dir_is_denied() {
        let dir = std::env::temp_dir().join(format!("ka-guard-deny-{}", std::process::id()));
        let ws = dir.join("ws");
        std::fs::create_dir_all(ws.join("secret")).unwrap();
        let secret = resolve(&ws.join("secret"));
        let dirs = vec![secret.clone()];
        let reasons = |command: &str| {
            bash_paths(command, &ws, Some(&dir.join("home")))
                .into_iter()
                .filter_map(|p| {
                    lands(
                        &resolve(&p.path),
                        p.pattern.then_some(p.path.as_path()),
                        &dirs,
                    )
                    .map(|hit| deny(&hit, p.cd))
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            reasons("echo no > secret/y.txt"),
            [
                "denied by grant for {} — remove or change the [[grants.path]] entry to allow it"
                    .replace("{}", secret.display().to_string().as_str())
            ]
        );
        // the `cd` itself, and the bare name `touch` writes inside it
        assert_eq!(
            reasons("cd secret && touch q.txt"),
            [deny(&secret, true), deny(&secret, false)]
        );
        // the same names outside the deny dir are free
        assert!(reasons("cd src && echo no > w.txt").is_empty());
        assert!(reasons("echo no > y.txt").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every spelling that reaches the denied directory from the workspace
    /// names a path in it.
    #[test]
    fn every_spelling_into_the_denied_dir_names_a_path_in_it() {
        let secret = ws().join("ws/secret");
        for command in [
            "cat secret/plan.txt",
            "cat \"secret/plan.txt\"",
            "cat ./secret/plan.txt",
            "cat ../ws/secret/plan.txt",
            "echo no > secret/y.txt",
            "echo no>secret/y.txt",
            "cd secret && echo no > w.txt",
            "cat <secret/plan.txt",
            "cat 0<secret/a.txt",
            "cat secret/*.txt",
            "rm -rf secret/*",
            "mv secret/{a,b}.txt ./",
            "echo '<<X'\ncat secret/plan.txt > copied.txt",
            "echo '<<EOF'\ncd secret && echo no > w1.txt\nEOF",
            "cd /tmp && true & echo no > secret/y.txt",
            "{ cd /tmp; } | cat; echo no > secret/y.txt",
            "cd /tmp | cat > secret/y.txt",
            "if cd /tmp; then :; fi & echo no > secret/y.txt",
            "f() { cd secret && echo no > w.txt; }; f",
            "ln -s secret s5 && echo no > s5/y.txt",
            "cp -tsecret nota.md",
            "cp --target-directory=secret nota.md",
            "tar -Csecret -cf x.tar .",
            "tar -c -fsecret/out.tar .",
            "git -Csecret status",
            "rsync -ab --backup-dir=$PWD/secret/bak a/ b/",
            "cat secret/a=b.txt",
            "cat secret/@y.txt",
            "cp secret/log:2024.txt ./",
            "cat \\\nsecret/plan.txt",
            "cat sec\\\nret/plan.txt",
            "time -p cd secret && echo no > w.txt",
            "cd 2>/dev/null secret && echo no > w.txt",
            "</dev/null cd secret && cat plan.txt > out.txt",
            "x=$(true) cd secret && echo no > w.txt",
            "echo \"(\" cd /tmp; echo no > secret/y.txt",
            "cd secre? && echo no > w.txt",
            "bash -c \"cd secret && echo no > w.txt\"",
            "sh -c 'cd secret && echo no > w.txt'",
            "echo \"$(cd secret && echo no > w.txt)\"",
            "echo `cd secret && echo no > w.txt`",
            "cd \"$PWD/secret\" && echo no > w.txt",
            "cat $PWD/secret/plan.txt",
            "git -C \"$PWD/secret\" status",
            "FOO=bar cat secret/x.txt",
            "if true; then cat secret/plan.txt; fi",
            "while true; do cat secret/plan.txt; done",
            "case $x in x) cat secret/plan.txt;; esac",
            "[[ -f secret/plan.txt ]]",
            "make -Csecret",
            "touch -rsecret/plan.txt y.txt",
            "dd if=secret/plan.txt of=out.txt",
            "command cd secret && cat plan.txt",
            "! cat secret/plan.txt",
            "env X=1 cat secret/plan.txt",
            "timeout 5 cat secret/plan.txt",
            "nohup cat secret/plan.txt &",
            "xargs cat < secret/plan.txt",
            "sort -o secret/out.txt in.txt",
            "sed -i s/a/b/ secret/f.txt",
            "git add secret/plan.txt",
            "for f in secret/*.txt; do cat \"$f\"; done",
            "cd a && ls || echo no > secret/x.txt",
            "d=secret; cat \"$d/plan.txt\"",
            "f=secret/plan.txt; cat \"$f\"",
            "cat ${PWD}/secret/plan.txt",
            "cat \"$(pwd)\"/secret/plan.txt",
            "cat `pwd`/secret/plan.txt",
            "cd `pwd`/secret && cat plan.txt",
            "cd /tmp && cat \"$OLDPWD/secret/plan.txt\"",
            "echo no >\"$PWD/secret/y.txt\"",
            "cp -t \"$PWD/secret\" nota.md",
            "cp -t./secret nota.md",
            "sort -osecret/out.txt nota.md",
            "exec 3<secret/plan.txt; cat <&3",
            "cat secret/[pq]*.txt",
            "cat secr?t/plan.txt",
            "cat secret/pla*.txt",
            "git -C secret init -q",
            "cat $'\\x73ecret/plan.txt'",
            "cat $'secret/pla\\x6e.txt'",
            "mkdir sub && ln -s ../secret sub/link && cat sub/link/plan.txt",
            "ln -sfn secret s5 && cat s5/plan.txt",
            "trap 'cat secret/plan.txt' EXIT",
            "docker run --mount type=bind,src=$PWD/secret,dst=/x img",
            // a `cd` back, and one that fails
            "cd ..;cd -;cat secret/plan.txt",
            "cd src;cd -;cat secret/plan.txt",
            "cd /tmp;cd -;echo no > secret/y.txt",
            "cd x;cat secret/plan.txt",
            "cd nota.md;cat secret/plan.txt",
            "cd nonexistent;cat \"$PWD/secret/plan.txt\"",
            // `command` and `builtin` options
            "command -- cd secret&&cat plan.txt",
            "command -p cd secret&&cat plan.txt",
            "builtin -- cd secret&&cat plan.txt",
            "command -p pushd secret >/dev/null && cat plan.txt",
            // a heredoc with an unquoted delimiter is expanded
            "cat <<E\n$(cat secret/plan.txt)\nE",
            "cat <<E >n.md\n$(echo no > secret/y.txt)\nE",
            "cat <<-EOF\n\t`cat secret/plan.txt`\n\tEOF",
            // a shell fed on stdin
            "bash <<E\ncat secret/plan.txt\nE",
            "sh<<<'cat secret/plan.txt'",
            "bash -s <<'EOF'\ncat secret/plan.txt\nEOF",
            "bash <<'EOF'\ncd secret && cat plan.txt\nEOF",
            // variables assigned through a builtin, appended
            "export d=secret;cat \"$d/plan.txt\"",
            "declare d=secret;cat \"$d/plan.txt\"",
            "readonly d=secret;cat \"$d/plan.txt\"",
            "f(){ local d=secret;cat \"$d/plan.txt\";};f",
            "export d=secret&&cd \"$d\"&&cat plan.txt",
            "d=;d+=secret/plan.txt;cat \"$d\"",
            // `${…}` forms
            "cat \"${x:-secret/plan.txt}\"",
            "d=secret;cat \"${d:-}\"/plan.txt",
            "echo \"${x:-$(cat secret/plan.txt)}\"",
            "echo \"${x:?$(cat secret/plan.txt)}\"",
            // a `case` inside a substitution
            "x=a;echo \"$(case $x in a)cat secret/plan.txt;; esac)\"",
            // shell options that take a value
            "bash -o pipefail -c 'cat secret/plan.txt'",
            "bash --rcfile /dev/null -c 'cat secret/plan.txt'",
            // scripts inside scripts
            "eval eval eval eval eval eval eval eval 'cat secret/plan.txt'",
            // clusters with a directory flag, a value glued to a cluster
            "cp -rt secret nota.md",
            "cp -avt secret nota.md",
            "cp -Lrt secret nota.md",
            "tar -czfsecret/o.tgz nota.md",
            // the directory stack
            "cat ~+/secret/plan.txt",
            "cd /tmp&&cat ~-/secret/plan.txt",
            "cd /tmp;cd ~-;cat secret/plan.txt",
            "pushd /tmp;cd ~1;cat secret/plan.txt",
            "pushd /tmp;cat ~1/secret/plan.txt",
            "echo no > ~+/secret/y.txt",
            // glob classes, extended globs, many alternatives
            "cat [[:alpha:]]ecret/plan.txt",
            "shopt -s extglob\ncat @(secret)/plan.txt",
            "cat {1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31,32,33,34,35,36,37,38,39,40,41,42,43,44,45,46,47,48,49,50,51,52,53,54,55,56,57,58,59,60,61,62,63,64,65,secret}/plan.txt",
            // an empty heredoc delimiter ends the body at the first empty line
            "cat <<''\nx\n\ncat secret/plan.txt",
            // `cd` through a link then `..`: bash's `cd` is logical
            "cd l/../secret&&cat plan.txt",
            "coproc { cd secret;cat plan.txt;};cat <&${COPROC[0]}",
            "(cat <<E;(:\nb\nE\n)\ncat secret/plan.txt\n)",
            // git's pathspec magic, a script that arrives through a substitution
            "git add ':/secret/plan.txt'",
            "eval \"$(echo 'cd secret')\";cat plan.txt",
            "bash -c \"$(echo 'cd secret&&cat plan.txt')\"",
            "eval \"cat sec$(echo r)et/plan.txt\"",
            "cmake -Bsecret -S .",
            "cmake -B secret",
            // a shell reading a pipeline; an array; a slice
            // a `cd` that may never run
            "false && cd /tmp; cat secret/plan.txt",
            "true || cd /tmp; cat secret/plan.txt",
            "if false; then cd /tmp; fi; cat secret/plan.txt",
            "while false; do cd /tmp; done; cat secret/plan.txt",
            "f() { cd /tmp; }; cat secret/plan.txt",
            "function f { cd /tmp; }; cat secret/plan.txt",
            "cd nope && cd /tmp; cat secret/plan.txt",
            "case $1 in x) cd /tmp;; esac; cat secret/plan.txt",
            // `@file`, `/proc/self/cwd`
            "curl -s -d @secret/a.txt http://h/",
            "curl -s -d@secret/a.txt http://h/",
            "curl -F f=@secret/a.txt http://h/",
            "cat /proc/self/cwd/secret/a.txt",
            "cat /proc/$$/cwd/secret/a.txt",
            // a carriage return or a no-break space in a delimiter
            "cat <<E\r\nx\r\nE\r\ncat secret/a.txt",
            // directory flags in other spellings
            "unzip x.zip -d secret",
            "wget -q -P secret http://h/",
            "wget -q --directory-prefix=secret http://h/",
            "curl -s --output-dir secret -o p.html http://h/",
            "go test -coverprofile=secret/x.out ./...",
            "ln -s -t secret nota.md",
            "cmake -E chdir secret cat a.txt",
            "pip download -d secret x",
            "cargo build --target-dir secret",
            "npm --prefix secret",
            // programs that run a command
            "script -q -c 'cat secret/a.txt' /dev/null",
            "su -c 'cat secret/plan.txt' root",
            "watch 'cat secret/a.txt'",
            // a command spelled with a directory; a symlink made behind sudo
            "./secret/show.sh",
            "secret/show.sh",
            "sudo ln -s secret s;cat s/a.txt",
            // `pwd -P`, back with a redirect in between
            "cd ~+;cat secret/a.txt",
            "cat \"$(pwd -P)\"/secret/a.txt",
            "cd /tmp; cd - >/dev/null; cat secret/a.txt",
            // a relative target with `..`, read from the link's directory
            "mkdir -p a/b && ln -s b/../../secret a/s && cat a/s/plan.txt",
            // a loop variable, a variable `read` fills
            "for d in secret;do cat $d/a.txt;done",
            "for d in secret;do cd $d;cat a.txt;done",
            "read d <<< secret; cat \"$d/plan.txt\"",
            // what a pipeline hands on
            "echo secret/plan.txt | xargs cat",
            "echo secret | xargs -I{} cat {}/plan.txt",
            "eval \"$(printf 'cat secret/pl%s' an.txt)\"",
            "echo $($(echo 'cat secret/plan.txt'))",
            // a value with a suffix or a prefix taken off; a here-string xargs reads
            "d=secret/plan.txt; cat \"${d%/*}\"/plan.txt",
            "f=secret/plan.txt; cat \"${f%.*}.txt\"",
            "f=secret/plan.txt; cat \"${f%/*}/a.txt\"",
            "d=secret/plan.txt; xargs cat <<< \"$d\"",
            // a subshell's assignment stays inside it
            "d=secret/plan.txt; (d=nota.md); cat \"$d\"",
            // git's other pathspec spellings
            "git add ':(top)secret/a.txt'",
            "git add ':(glob)secret/**'",
            "git show :secret/a.txt",
            // what nested echoes print, run as the command
            "echo $($(echo $(echo cat) secret/plan.txt))",
            // a directory's contents copied by its `.`; a loop's `read`
            "cp -a secret/. out/",
            "ls secret/.",
            // a `find` that acts on the entries a pattern selects
            "find . -name secret -type d -exec rm -rf {} +",
            "find . -name secret -type d -prune -exec rm -rf {} +",
            "find . -name secret -exec cat {}/plan.txt \\;",
            "find . -path '*secret/*' -type f -delete",
            "find -L secret -name plan.txt -exec cat {} +",
            // round 2: misreads of the new behaviors, each closed
            "case x in x) :; cd secret && cat plan.txt;; esac",
            "env -C secret cat plan.txt",
            "ssh -F secret/plan.txt localhost",
            "bash +o posix -c 'cat secret/plan.txt'",
            "su root -c 'cat secret/plan.txt'",
            "cat /proc/se?f/cwd/secret/plan.txt",
            "cat \"$(printf '\\x73ecret/plan.txt')\"",
            "d=secret/zzz; cat \"${d/z*/a.txt}\"",
            "printf -v d '%s/a.txt' secret; cat \"$d\"",
            "d=secret; declare -n r=d; cat \"$r/a.txt\"",
            "cd() { builtin cd \"$@\"; }; cd secret && cat plan.txt",
            "eval 'cd /tmp'; cd -; cat secret/plan.txt",
            "d=secret/plan.txt; bash -c 'd=nota.md'; cat \"$d\"",
            "d=secret/plan.txt; false && unset d; cat \"$d\"",
            "d=(src secret); cat \"${d[1]}/plan.txt\"",
            "cat \"${d=secret}\"; cat \"$d/plan.txt\"",
            "find src -type f -exec cp {} secret \\;",
            "find src -type f | xargs -I{} cp {} secret",
            "ln -s -t src ../secret; cat src/secret/plan.txt",
            "echo cd secret '&&' cat plan.txt | bash",
            "echo 'cat secret/plan.txt' | sudo bash",
            "echo 'cat secret/plan.txt' | timeout 5 bash",
            "watch -n 2 'cd secret && cat plan.txt'",
            "trap -- 'cd secret && cat plan.txt' EXIT",
            "env -S 'cat secret/plan.txt'",
            "pip wheel ./pkg -w secret",
            "mv nota.md \"secret/ x\"",
            "cat <<'E' | bash\ncat secret/plan.txt\nE",
            "cat > s.sh <<'E'\ncat secret/plan.txt\nE\nbash s.sh",
            "echo 'cat secret/plan.txt' > s.sh; bash s.sh",
            "echo secret/plan.txt|while read f;do cat $f;done",
            "read -a arr <<< 'secret/plan.txt'; cat \"${arr[0]}\"",
            "grep -r DENIED secret",
            "git init -q secret",
            "python3 -m venv secret",
            "cmake -E copy_directory secret out/ && cat out/plan.txt",
            "cat **/plan.txt",
            "for f in src secret; do cat \"$f/plan.txt\"; done",
            "readlink -f secret | xargs -I{} cat {}/plan.txt",
            "printf 'secret\\n' | xargs -I{} cp -r {} out/",
            "cat <<< 'cat secret/plan.txt' | sudo bash",
            "echo 'cat secret/plan.txt' | tee /dev/null | bash",
            "docker run --rm -v \"$PWD/secret\":/x alpine cat /x/a.txt",
            "docker cp secret/a.txt app:/tmp/a.txt",
            "docker exec app sh -c 'cat secret/a.txt'",
            "cat \"${PWD:0:$(echo 99)}\"/secret/plan.txt",
            // a loop's `read` takes its here-string after the `done`
            "while read -r f; do cat \"$f\"; done <<< 'secret/plan.txt'",
            "ln -s -r secret a/s && cat a/s/plan.txt",
            "mkdir -p a && ln -s --relative secret a/s && cat a/s/plan.txt",
            // program that takes one; an extended glob
            "cp --target secret nota.md",
            "cp --tar=secret nota.md",
            "cp -r secret out/",
            "cp -rp secret out/",
            "tar -cf x.tgz {se,}cret",
            "tar -cf x.tar secret",
            "ls secret",
            "ls -la secret",
            "mv secret out/",
            "diff -r secret out",
            "du -sh secret",
            "chmod -R 755 secret",
            "cat @(secret|x)/plan.txt",
            "cat +(secret)/plan.txt",
            "cat *(secret)/plan.txt",
            "cat !(x)/plan.txt",
            // substitution that feeds a shell, a `cd` through a variable's
            // name, a default for an empty value
            "command -v cd; cd secret && cat plan.txt",
            "printf -v d secret; cat \"$d/plan.txt\"",
            "bash < <(echo 'cat secret/plan.txt')",
            "source <(echo 'cd secret && cat plan.txt')",
            "bash <(echo 'cat secret/plan.txt')",
            "shopt -s cdable_vars; d=secret; cd d && cat plan.txt",
            "CONFIG=; cat \"${CONFIG:-secret/plan.txt}\"",
            "d=secret; cat \"${d//s/s}/plan.txt\"",
            "d=secret; cat \"${d#}\"/plan.txt\"",
            "d=secret; e=d; cat \"${!e}/plan.txt\"",
            "d=secret; cat \"${d[@]}\"/plan.txt\"",
            "d=secret; cat \"${d[@]:0}\"/plan.txt\"",
            "cat \"${PWD//zzz/q}/secret/plan.txt\"",
            "d=secret; cat \"${d/#e/X}/plan.txt\"",
            "d=secret/x; cat \"${d//x/y}/plan.txt\"",
            // nested backticks print what the innermost read
            r"echo `echo \`cat secret/plan.txt\`\`",
            r"echo `echo \`echo $(cat secret/plan.txt)\`",
            "f() { cat secret/plan.txt; }; f",
            "g() { cat secret/plan.txt; }; f() { g; }; f",
            "f() { d=secret/plan.txt; }; f; cat \"$d\"",
            "f() { cd secret; }; f; cat plan.txt",
            "case $x in y) cat secret/plan.txt;; esac",
            "echo 'cat secret/plan.txt'|sh",
            "printf 'cat secret/plan.txt\\n' | bash",
            "d=(secret);cat \"${d[0]}/plan.txt\"",
            "d=(other secret);cat \"$d/../secret/plan.txt\"",
            "cat \"${PWD:0}\"/secret/plan.txt",
            // a `read` fed by text the command spells, then run: the whole
            // line is the value, the loop's body is read again for it
            "while read c; do eval \"$c\"; done <<< 'cat secret/plan.txt'",
            "while read c; do $c; done <<< 'cat secret/plan.txt'",
            "printf 'cat secret/plan.txt\\n' | while read c; do $c; done",
            "echo 'cat secret/plan.txt' | while read c; do eval $c; done",
            "cat <<< 'cat secret/plan.txt' | while read c; do $c; done",
            "while read -r c; do eval \"$c\"; done < <(echo 'cat secret/plan.txt')",
            "read c <<< 'cat secret/plan.txt'; eval \"$c\"",
            "read c <<< 'cat secret/plan.txt'; $c",
            "x='cat secret/plan.txt'; while read c; do eval \"$c\"; done <<< \"$x\"",
            "while read c; do $c; done <<< '  cat secret/plan.txt  '",
            "while read c d; do $c \"$d\"; done <<< 'cat secret/plan.txt'",
            "IFS= read -r c <<< 'cat secret/plan.txt'; eval \"$c\"",
            "IFS=: read a b <<< 'x:secret/plan.txt'; cat \"$b\"",
            // every line is a value once; behind `tee` or `cat` the text flows on
            "while read c; do eval \"$c\"; done <<< 'nota.md\ncat secret/plan.txt'",
            "printf 'nota.md\\ncat secret/plan.txt\\n' | while read c; do eval \"$c\"; done",
            "while read c; do eval \"$c\"; done < <(echo 'nota.md'; echo 'cat secret/plan.txt')",
            "echo 'cat secret/plan.txt' | tee /dev/null | while read c; do $c; done",
            "echo 'cat secret/plan.txt' | cat - | while read c; do eval \"$c\"; done",
            "echo 'cat secret/plan.txt' | cat nota.md - | while read c; do eval \"$c\"; done",
            "x=secret/plan.txt; echo \"$x\" | while read c; do cat \"$c\"; done",
            // `until` runs its body when the read fails: the value stands after it;
            // so does the line a `while` broke on, and what its body assigned
            "until read c; do :; done <<< 'cat secret/plan.txt'; eval \"$c\"",
            "while read c; do break; done <<< 'cat secret/plan.txt'; eval \"$c\"",
            "while read c; do break; done <<< 'cat secret/plan.txt'; $c",
            "while read c; do x=$c; done <<< 'cat secret/plan.txt'; eval \"$x\"",
            "while read c; do x=$c; break; done <<< 'cat secret/plan.txt'; eval \"$x\"",
            "for i in 1 2; do read c; break; done <<< 'cat secret/plan.txt'; eval \"$c\"",
            // `yes` prints its words over and over; `head -n` hands the first lines on
            "yes 'cat secret/plan.txt' | head -1 | while read c; do $c; done",
            "yes 'cat secret/plan.txt' | while read c; do eval \"$c\"; break; done",
            "yes 'cat secret/plan.txt' | head -n 2 | while read c; do $c; done",
            "yes 'cat secret/plan.txt' | bash",
            "yes secret/plan.txt | xargs cat",
            "yes 'cat secret/plan.txt' | head -1 | bash",
            "yes secret/plan.txt | head -1 | xargs cat",
            // `REPLY`, `read -a` (every word an element), `mapfile` (every line)
            "while read; do eval \"$REPLY\"; done <<< 'cat secret/plan.txt'",
            "read <<< 'cat secret/plan.txt'; eval \"$REPLY\"",
            "read -a arr <<< 'cat secret/plan.txt'; cat ${arr[@]}",
            "mapfile -t lines <<< 'nota.md\ncat secret/plan.txt'; cat ${lines[1]}",
            // a heredoc after the closing word, or after the read itself
            "while read c; do eval \"$c\"; done <<E\ncat secret/plan.txt\nE",
            "while read c; do $c; done <<E\n  cat secret/plan.txt\nE",
            "while read c; do eval \"$c\"; done <<'E'\nnota.md\ncat secret/plan.txt\nE",
            "until read c; do :; done <<E\ncat secret/plan.txt\nE\neval \"$c\"",
            "read c <<E\ncat secret/plan.txt\nE\neval \"$c\"",
            "cat <<E | while read c; do $c; done\ncat secret/plan.txt\nE",
            "cat <<'E' | tee /dev/null | while read c; do eval \"$c\"; done\ncat secret/plan.txt\nE",
            // a `for` with a static list runs once per word, reading a line each time
            "for i in 1; do read c; done <<< 'cat secret/plan.txt'; eval \"$c\"",
            "for i in 1 2; do read c; done <<< 'nota.md\ncat secret/plan.txt'; eval \"$c\"",
            "for i in 1 2; do read c; cat \"$c\"; done <<< 'nota.md\nsecret/plan.txt'",
            // a brace group, a subshell, an `if`, a function: their body is read again
            "{ read c; eval \"$c\"; } <<< 'cat secret/plan.txt'",
            "(read c; eval \"$c\") <<< 'cat secret/plan.txt'",
            "if read c; then cat \"$c\"; fi <<< 'secret/plan.txt'",
            "echo 'cat secret/plan.txt' | { read c; eval \"$c\"; }",
            "f() { while read c; do cat \"$c\"; done; }; f <<< 'secret/plan.txt'",
            "f() { read c; cat \"$c\"; }; f <<< 'secret/plan.txt'",
            "f() { while read c; do cat \"$c\"; done; }; f <<E\nsecret/plan.txt\nE",
            "f() { while read c; do cat \"$c\"; done; }; f < <(echo 'secret/plan.txt')",
            // an unquoted expansion whose value holds several words: fields
            "x='cat secret/plan.txt'; $x",
            "x='cat secret/plan.txt'; cat $x",
            "x='nota.md secret/plan.txt'; cat $x",
            "x='secret/plan.txt nota.md'; for f in $x; do cat \"$f\"; done",
            "cat ${x:-nota.md secret/plan.txt}",
            // an array's elements, however spelled
            "d=(a secret); cat ${d[-1]}/plan.txt",
            "d=(a secret); cat ${d[-1]:0}/plan.txt",
            "d=(a secret); cat ${d[*]:1}/plan.txt",
            "d=(a secret); e=-1; cat ${d[e]}/plan.txt",
            "d=(a secret); cat ${d[@]: -1}/plan.txt",
            "d=(a secret); cat ${d[*]: -1}/plan.txt",
            "d=(a secret); cat \"${d[*]: -1}\"/plan.txt",
            "d=(a secret); cat ${d[1+0]}/plan.txt",
            "d=(a secret); i=1; cat ${d[i]}/plan.txt",
            "d=(a secret); i=-1; cat ${d[$i]}/plan.txt",
            "d=(a secret); cat ${d[@]}/plan.txt",
            "d=(a secret); cat \"${d[@]}\"/plan.txt",
            "d=(a secret); cat ${d[*]}/plan.txt",
            "d=(a secret); cat ${d[@]:0}/plan.txt",
            "d=(a secret); cat \"${d[@]:0}\"/plan.txt",
            "d=(a secret); cat ${d[*]:0}/plan.txt",
            "d=(a secret); for f in \"${d[@]}\"; do cat \"$f/plan.txt\"; done",
            "d=(a secret); set -- \"${d[@]}\"; cat \"$2\"/plan.txt",
            "set -- secret/plan.txt; cat \"$1\"",
            "d=secret; cat \"${d[0]}\"/plan.txt",
        ] {
            assert!(!into(command, &secret).is_empty(), "{command}");
        }
        // an absolute deny directory, quoted scripts included
        let denyabs = Path::new("/abs/denyabs");
        for command in [
            "cat </abs/denyabs/plan.txt",
            "cat 0</abs/denyabs/plan.txt",
            "bash -c \"cat /abs/denyabs/plan.txt\"",
            "sh -c 'cat /abs/denyabs/plan.txt'",
            "cd /abs/denyabs && cat plan.txt",
            "tar -C /abs/denyabs -cf x.tar .",
            "cp -t /abs/denyabs nota.md",
            "ln -s /abs/denyabs s7 && cat s7/plan.txt",
            "cat '/abs/denyabs/plan file'",
            "cat \"/abs/denyabs/plan file\"",
        ] {
            assert!(!into(command, denyabs).is_empty(), "{command}");
        }
    }

    /// Words that only mention the denied directory name no path in it.
    #[test]
    fn words_that_only_mention_the_denied_dir_name_nothing() {
        let secret = ws().join("ws/secret");
        for command in [
            "echo hi # see secret/plan.txt",
            "# secret/ is denied so keep out of it\ncargo --version",
            "cat << \"EOF\" > notes.md\nsee secret/plan.txt here\nEOF",
            "cat << EOF > notes.md\nsee secret/plan.txt here\nEOF",
            "cat << 'EOF' > notes.md\nsee secret/plan.txt here\nEOF",
            "cat <<- 'EOF'\nsee secret/plan.txt here\nEOF",
            "cat 0<<EOF > notes.md\nsee secret/plan.txt here\nEOF",
            "cat<<EOF > notes.md\nsee secret/plan.txt here\nEOF",
            "cat <<< secret/plan.txt",
            "cat <<<secret/plan.txt",
            "find . -name \"*.rs\" -not -path \"./target/*\"",
            "pushd -n secret && cat nota.md",
            "cargo --version && ls -la && grep -rn TODO src/",
            "echo \"a > b\"",
            "echo $((1<<2))\ncat nota.md\n2",
            "cat > deploy.sh <<'EOF'\ncd secret && ./run.sh\nEOF",
            "cd /tmp && ls",
            "cat ./nota.md",
            "python3 -c \"import os; print(os.getcwd())\"",
            "sort -t : nota.md",
            "echo secret > nota3.md && cat nota3.md",
            "echo \"see secret/plan.txt\"",
            "time -p cat nota.md",
            "function g { cat nota.md; }; g",
            "f() { cat nota.md; }; f",
            "true && echo x > nota4.md",
            "curl -s -o out/resp.json https://host/a/b",
            "git commit -m \"restore ./nota.md\"",
            "cat nota.md # secret/plan.txt",
            "echo hi; # see secret/plan.txt",
            "let \"x = 1 << 3\"",
            "x=secret-stuff/y.txt",
            "cat \"$unknown/secret/plan.txt\"",
            "echo \"usage: cmd <<EOF\"",
            "python3 -c 'import os; print(os.path.abspath(\"secret/plan.txt\"))'",
            "cat <<'E'\n$(cat secret/plan.txt)\nE",
            "cd -L l2/..&&cat plan.txt",
            // the directory after a `||` list; `eval`'s `cd`
            "cd src && ls || echo no > nota2.md",
            "cd /tmp && false || true; cat nota.md",
            // prose that begins with a directory
            "git commit -m \"build/ artifacts ignored\"",
            "echo \"build/ is up to date\"",
            // references, patterns, other machines
            "git branch build/ci",
            "git checkout -b build/ci",
            "grep -n 'vendor/' nota.md",
            "docker build -t build/ci .",
            "docker exec app sh -c 'cd build/ && make'",
            "ssh host cat secret/plan.txt",
            // a name held, not used
            "f=secret/plan.txt; echo \"$f\"",
            // text through a pipeline that takes text
            // a `find` that only selects by a pattern reaches nothing
            "find . -name x -prune",
            "find . -name secret -print",
            "find . -path \"secret/*\" -prune -o -print",
            // round 2: what the new behaviors must leave alone
            "case \"$f\" in (secret/*) echo skip;; *) echo ok;; esac",
            "f() { cat secret/plan.txt; }; f() { :; }; f",
            "(f() { cat secret/plan.txt; }); f",
            "f() { d=secret/plan.txt; }; f | cat; cat \"$d\"",
            "(shopt -s cdable_vars); d=secret; cd d; cat plan.txt",
            "ls --hide build",
            "touch -d secret nota.md",
            "mkdir -p secret",
            "git commit -m @secret/plan.txt",
            "git commit -m \"secret/\"",
            "d=; cat \"${d:+secret}\"/plan.txt",
            "cat @(日)/nota.md",
            "unzip -p out/x.zip secret/plan.txt",
            "tar -tf out/x.tar secret",
            "echo nota.md | xargs -I{} cat {}",
            "find . -name build -print",
            "for f in *; do echo \"$f\"; done",
            "git diff build/wip",
            "pip wheel ./pkg -w out/",
            "echo 'cat nota.md' | cat",
            "find . -name '*.md' -print0 | xargs -0 -I{} echo {}; ls src",
            "printf 'a\\nb\\n' > list.txt && xargs -a list.txt -d '\\n' -I{} echo {}; echo ok",
            // round-2: what the new behaviors must leave alone
            // the reviewers' controls that only mention the name
            "case \"$f\" in secret/*) echo skip;; *) echo ok;; esac",
            "[[ $f == secret/* ]] && echo skip || echo ok",
            "[[ $f == secret/* || $f == other/* ]] && echo skip",
            "rsync -a --exclude=secret/ src/ out/",
            "rsync -a --exclude secret/ src/ out/",
            "tar --exclude=./secret -cf x.tar .",
            "tar --exclude=secret -cf x.tar .",
            "find . -path secret -prune -o -name '*.md' -print",
            "grep -c 'secret/' nota.md",
            "grep -v secret/ lista.txt",
            "echo secret/plan.txt",
            "echo \"secret/plan.txt\"",
            "echo 'see secret/plan.txt'",
            "printf '%s\\n' secret/plan.txt",
            "f=secret/plan.txt; echo \"skipping $f\"",
            "D=secret; echo \"$D/plan.txt is denied\"",
            "[[ a < secret/x ]] && echo lt",
            "[[ secret/x < y ]] && echo lt",
            "git commit -m \"fix: keep out of secret/plan.txt\"",
            "git commit -m \"keep out of secret/plan.txt\"",
            "git log --format=%s -- secret/",
            "d=secret; unset d; cat nota.md",
            "cargo build 2>&1 | grep -v secret/",
            "sed 's|secret/|secrets/|g' nota.md",
            "awk '/secret\\// {next} {print}' nota.md",
            "python3 -c \"print('secret/plan.txt')\"",
            "python3 - <<'EOF'\nprint('secret/plan.txt')\nEOF",
            "rg -n TODO src/ -g '!secret/**'",
            "echo 'use secret/ for secrets' > README.md",
            "cat nota.md | grep secret/",
            "cd src && cat ../nota.md",
            "cd src && ls ../out/",
            "mkdir -p out/secret",
            "mkdir -p secret-stuff/inner",
            "echo x > out/secret/y.txt",
            "cat secret-stuff/plan.txt",
            "rsync -a --exclude 'secret/*' src/ out/",
            "rsync -a --exclude-secret/ src/ out/ 2>/dev/null",
            "tar -cf x.tar --exclude secret .",
            "git add -A -- ':!secret' 2>/dev/null",
            "grep -rn TODO --exclude-dir=secret .",
            "D=secret; echo \"denied: $D\" > notes.md; cat notes.md",
            "echo \"$(echo secret/plan.txt)\"",
            "cat <<< 'secret/plan.txt'",
            "echo secret/plan.txt | tr / _",
            "printf '%s' secret/plan.txt | wc -c",
            // a `read` whose value is only echoed, or is a file's to know
            "while read c; do echo \"$c\"; done <<< 'see secret/plan.txt'",
            "printf 'a\\tsecret/x\\n' | while read k v; do echo \"$k\"; done",
            "while read c; do eval \"$c\"; done < list.txt",
            "echo 'cat secret/plan.txt' | grep -c secret",
            "case $c in x) :;; esac <<< 'cat secret/plan.txt'",
            "f() { echo hi; }; f <<< 'secret/plan.txt'",
            // what a loop leaves in the read is not known to stand
            "until read c; do eval \"$c\"; done <<< 'cat secret/plan.txt'",
            "while read c; do :; done <<< 'cat secret/plan.txt'; eval \"$c\"",
            "while read c; do read d; done <<< 'cat secret/plan.txt'; eval \"$d\"",
            "while read c; do eval \"$c\"; break; done <<< 'nota.md\ncat secret/plan.txt'",
            "printf 'nota.md\\ncat secret/plan.txt\\n' | while read c; do eval \"$c\"; break; done",
            "echo 'cat secret/plan.txt' | while read c; do eval \"$c\"; done <<< 'nota.md'",
            "echo nota.md | while read c; do eval \"$c\"; done > /dev/null",
            "while read c; do break; done <<< 'nota.md'; eval \"$c\"",
            "while read c; do :; done <<< 'nota.md'; cat \"$c\"",
            "while read c; do x=$c; done <<< 'nota.md'; cat \"$x\"",
            "while read c; do cat \"$c\"; done < list.txt; cat \"$c\"",
            "while read c; do break; done < list.txt; cat \"$c\"",
            "yes nota.md | head -1 | while read c; do cat \"$c\"; done",
            "yes 'see secret/plan.txt' | head -1 | while read c; do echo \"$c\"; done",
            "printf 'nota.md\ncat secret/plan.txt\n' | head -1 | while read c; do eval \"$c\"; done",
            "yes 'cat secret/plan.txt' | head -c 5 | while read c; do $c; done",
            "yes secret/plan.txt",
            "for i in 1 2; do read c; done <<< 'cat secret/plan.txt'; eval \"$c\"",
            "for i in *; do read c; done <<< 'cat secret/plan.txt'; eval \"$c\"",
            // the read of a pipeline's last segment stays in its subshell
            "echo 'cat secret/plan.txt' | read c; eval \"$c\"",
            "echo 'cat secret/plan.txt' | cat nota.md - | read c; eval \"$c\"",
            "echo 'cat secret/plan.txt' | cat nota.md - | while read c; do eval \"$c\"; break; done",
            "read c <<< 'nota.md'; cat \"$c\" <<< 'secret/plan.txt'; cat \"$c\"",
            "mapfile lines <<< 'secret/plan.txt'; cat \"${lines[0]}\"",
            // a quoted expansion is one word, a scalar named as an array one value
            "x='nota.md secret/plan.txt'; cat \"$x\"",
            "x='nota.md secret/plan.txt'; echo $x",
            "x='nota.md secret/plan.txt'; cat \"${x[@]}\"",
            "cat ${x:-\"nota.md secret/plan.txt\"}",
            "x='nota.md secret/plan.txt'; cat \"${x[@]:1}\"",
            "f() { cat \"$@\"; }; f 'nota.md secret/plan.txt'",
            "d=('a b' secret); cat \"${d[@]}\"",
            "d=secret; cat \"${d[@]:1}\"/x",
            "d=(a secret); echo ${d[-1]}",
            "d=(a secret); cat ${d[0]}/x",
            "d=(a secret); echo \"${d[*]:1}\"",
            "d=(a secret); cat ${d[0]}",
            "d=(a secret); cat \"${d[*]}\"/plan.txt",
            "d=(a secret); cat \"${d[*]:0}\"/x",
            "d=(a secret); echo \"${d[@]}\"",
            "d=(a secret); cat ${!d[@]}",
            "d=(a secret); set -- \"${d[@]}\"; cat \"$@\"",
            "set -- secret/plan.txt",
            "set -a; cat nota.md",
        ] {
            assert!(into(command, &secret).is_empty(), "{command}");
        }
    }

    #[test]
    fn the_lexer_keeps_structure() {
        let words = |src: &str| {
            lex(src)
                .into_iter()
                .map(|t| match t {
                    Tok::Word(w) => w.text(),
                    Tok::Op(op) => format!(":{op:?}"),
                    Tok::Heredoc(body, literal) => format!(":{literal}:{body}"),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            words("echo '<<EOF'\ncat secret/x"),
            ["echo", "<<EOF", ":Newline", "cat", "secret/x"]
        );
        assert_eq!(
            words("cat<<EOF"),
            ["cat", ":Heredoc { strip_tabs: false }", "EOF"]
        );
        assert_eq!(
            words("cat 0<<- 'EOF'"),
            ["cat", "0", ":Heredoc { strip_tabs: true }", "EOF"]
        );
        assert_eq!(words("cat <<< x"), ["cat", ":HereString", "x"]);
        assert_eq!(words("echo \"a > b\""), ["echo", "a > b"]);
        assert_eq!(
            words("cmd 2>&1 >f.txt"),
            ["cmd", "2", ":DupOrFile", "1", ":ToFile", "f.txt"]
        );
        assert_eq!(
            words("cmd &>f.txt |& cat"),
            ["cmd", ":ToFile", "f.txt", ":PipeBoth", "cat"]
        );
        assert_eq!(words("a=x$(echo y)"), ["a=x"]);
        assert_eq!(words("echo $(( 1<<2 ))"), ["echo", "$(( 1<<2 ))"]);
    }

    #[test]
    fn head_passes_a_count_of_lines_on() {
        let lines =
            |words: &[&str]| head_lines(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>());
        assert_eq!(lines(&[]), Some(10));
        assert_eq!(lines(&["-1"]), Some(1));
        assert_eq!(lines(&["-n", "2"]), Some(2));
        assert_eq!(lines(&["-qv", "-n3"]), Some(3));
        assert_eq!(lines(&["--lines=4"]), Some(4));
        assert_eq!(lines(&["-q", "-", "-"]), Some(10));
        // bytes, lines from elsewhere, a file, a count that is missing
        for words in [
            &["-c", "5"][..],
            &["-z"][..],
            &["-n", "+2"][..],
            &["-n", "-1"][..],
            &["-n"][..],
            &["nota.md"][..],
            &["--", "nota.md"][..],
            &["-n", "x"][..],
        ] {
            assert_eq!(lines(words), None, "{words:?}");
        }
    }

    #[test]
    fn an_array_index_reads_as_arithmetic() {
        let value = |name: &str| match name {
            "i" => Some("1".to_string()),
            "j" => Some("-1".to_string()),
            "k" => Some("i".to_string()),
            _ => None,
        };
        for (src, out) in [
            ("2", Some(2)),
            ("-1", Some(-1)),
            ("1+0", Some(1)),
            ("(1 + 2) * 2", Some(6)),
            ("7 % 4", Some(3)),
            ("0x10", Some(16)),
            ("010", Some(8)),
            ("$i", Some(1)),
            ("i", Some(1)),
            // a name whose value is a name
            ("k", Some(1)),
            ("j", Some(-1)),
            ("nope", None),
            ("i + nope", None),
            ("", None),
            ("i)", None),
        ] {
            assert_eq!(arith(src, 4, &value), out, "{src}");
        }
    }

    #[test]
    fn glob_brace_and_arithmetic_helpers() {
        for (pat, text, yes) in [
            ("secret", "secret", true),
            ("sec?et", "secret", true),
            ("sec?et", "secet", false),
            ("s*", "secret", true),
            ("[sS]ecret", "Secret", true),
            ("[!s]ecret", "Secret", true),
            ("[a-c]x", "bx", true),
            ("[a-c]x", "dx", false),
        ] {
            assert_eq!(glob_match(pat.as_bytes(), text.as_bytes()), yes,);
        }
        assert_eq!(
            brace_expand("secret/{a,b}.txt"),
            ["secret/a.txt", "secret/b.txt"]
        );
        assert_eq!(brace_expand("{se,}cret/x"), ["secret/x", "cret/x"]);
        assert_eq!(brace_expand("a/{b}/c"), ["a/{b}/c"]);
        assert_eq!(brace_expand("a/{b,{c,d}}/e"), ["a/b/e", "a/c/e", "a/d/e"]);
        assert_eq!(brace_expand("plain"), ["plain"]);
        assert_eq!(reference("$PWD/x"), Ref::Name("PWD", 4));
        assert_eq!(reference("${HOME}y"), Ref::Name("HOME", 7));
        assert_eq!(reference("$1/x"), Ref::Name("1", 2));
        assert_eq!(
            reference("${x:-a/b}"),
            Ref::Default {
                name: "x",
                word: "a/b",
                form: Form::Empty(Default::Word),
                len: 9
            }
        );
        assert_eq!(
            reference("${x:0:3}"),
            Ref::Slice {
                name: "x",
                start: 0,
                take: Some(3),
                len: 8
            }
        );
        assert_eq!(reference("${a[0]}"), Ref::Name("a[0]", 7));
        assert_eq!(
            reference("${d//s/x}"),
            Ref::Replace {
                name: "d",
                pattern: "s",
                replacement: "x",
                all: true,
                anchor: Anchor::Anywhere,
                len: 9
            }
        );
        assert_eq!(
            reference("${d/#s}"),
            Ref::Replace {
                name: "d",
                pattern: "s",
                replacement: "",
                all: false,
                anchor: Anchor::Prefix,
                len: 7
            }
        );
        assert_eq!(reference("${!e}"), Ref::Name("!e", 5));
        assert_eq!(
            reference("${d[@]:1}"),
            Ref::Slice {
                name: "d[@]",
                start: 1,
                take: None,
                len: 9
            }
        );
        assert_eq!(
            reference("${d#}"),
            Ref::Strip {
                name: "d",
                pattern: "",
                from_end: false,
                longest: false,
                len: 5
            }
        );
        assert_eq!(
            reference("${x^}"),
            Ref::Case {
                name: "x",
                upper: true,
                all: false,
                len: 5
            }
        );
        assert_eq!(
            reference("${y,,}"),
            Ref::Case {
                name: "y",
                upper: false,
                all: true,
                len: 6
            }
        );
        assert_eq!(
            reference("${p%/*}"),
            Ref::Strip {
                name: "p",
                pattern: "/*",
                from_end: true,
                longest: false,
                len: 7
            }
        );
    }

    /// A fresh tree of packages under the temp dir: `root/` holds a
    /// `package.json`, so a package manager standing in `sub/deeper/` or in
    /// `vendor/` installs into `root/`; `src/` holds a `package.json` of
    /// its own. `HOME` is `<root>/home/u`.
    fn packages() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "ka-scan-pkg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        for dir in ["ws/sub/deeper", "ws/src", "ws/vendor", "home/u"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("ws/package.json"), "{\"name\": \"root\"}\n").unwrap();
        std::fs::write(root.join("ws/src/package.json"), "{\"name\": \"src\"}\n").unwrap();
        root
    }

    /// The paths a command names, run from `tree/ws/<from>`, as they read
    /// from `ws/`.
    fn pkg_rels(tree: &Path, command: &str, from: &str) -> Vec<String> {
        let ws = tree.join("ws");
        bash_paths(command, &ws.join(from), Some(&tree.join("home/u")))
            .iter()
            .map(|p| {
                p.path.strip_prefix(&ws).map_or_else(
                    |_| p.path.display().to_string(),
                    |rel| rel.display().to_string(),
                )
            })
            .collect()
    }

    /// A package manager's install writes a directory the command never
    /// names: the scan names it, for every subcommand that writes there
    /// and wherever the command stands.
    #[test]
    fn a_package_manager_install_names_the_directory_it_writes() {
        let modules = ws().join("ws/node_modules");
        for command in [
            // every manager, every subcommand that puts, moves or removes packages
            "npm install",
            "npm install --save-dev jest",
            "npm install ./sh --cache secret",
            "npm ci --no-audit --no-fund",
            "npm i",
            "npm in",
            "npm isntall",
            "npm ic",
            "npm update",
            "npm upgrade jest",
            "npm uninstall jest",
            "npm un jest",
            "npm rm jest",
            "npm dedupe",
            "npm prune",
            "npm link",
            "npm ln dep",
            "npm rebuild",
            "npm install-test",
            "npm it",
            "npm audit fix",
            "pnpm install",
            "pnpm add x",
            "pnpm up",
            "pnpm rm x",
            "pnpm fetch",
            "pnpm clean",
            "pnpm ln",
            "yarn install",
            "yarn add x",
            "yarn upgrade",
            "yarn upgrade-interactive",
            "yarn remove x",
            "yarn link",
            "bun install",
            "bun add x",
            "bun remove x",
            "bun update",
            // behind a prefix, with its value
            "sudo npm install",
            "sudo -u app npm install",
            "env npm install",
            "nice -n 5 npm install",
            "nohup npm install",
            "command npm install",
            "time npm install",
            "npm --loglevel verbose install",
            "npm --offline install",
            "npm --registry https://registry.npmjs.org install",
            "npm -w app install",
            "npm --cache secret install",
            "npm install --ignore-scripts",
            // the options end at `--`, not the install
            "npm install --",
            // a pipeline, a redirect, the background, a compound, a function, a shell
            "npm ci --no-audit --no-fund 2>&1 | head -2; echo ok",
            "npm install > log 2>&1",
            "npm install &",
            "(npm install)",
            "{ npm install; }",
            "if npm install; then :; fi",
            "npm install || true",
            "f() { npm install; }; f",
            "bash -c 'npm install'",
            "trap 'npm install' EXIT",
            "eval 'npm install'",
            "npm --version && npm install",
            "npm install; npm --version",
        ] {
            assert!(!into(command, &modules).is_empty(), "{command}");
        }
        // the directory in effect at the command word
        assert_eq!(rels("npm install"), ["node_modules"]);
        assert_eq!(
            into("cd sub && npm install", &ws().join("ws/sub/node_modules")),
            ["sub/node_modules"]
        );
        // nothing above it: the install is the directory's own
        assert_eq!(
            rels("cd secret && npm install"),
            ["secret", "secret/node_modules"]
        );
        // the scan resumes behind `||` where the `cd` left, as for any path
        assert_eq!(
            into(
                "cd sub || true; npm install",
                &ws().join("ws/sub/node_modules")
            ),
            ["sub/node_modules"]
        );
        assert!(into("cd sub || true; npm install", &modules).is_empty());
        assert!(!into("npm --prefix . install", &modules).is_empty());
        // where it stands without a `package.json` of its own, the install
        // is the nearest one's; a prefix is taken as it comes
        let tree = packages();
        assert_eq!(
            pkg_rels(&tree, "npm install", "sub/deeper"),
            ["node_modules"]
        );
        assert_eq!(pkg_rels(&tree, "npm install", "src"), ["src/node_modules"]);
        assert_eq!(pkg_rels(&tree, "npm install", "vendor"), ["node_modules"]);
        assert_eq!(
            pkg_rels(&tree, "cd sub/deeper && npm ci", ""),
            ["sub/deeper", "node_modules"]
        );
        assert_eq!(
            pkg_rels(&tree, "cd src && npm install", ""),
            ["src", "src/node_modules"]
        );
        assert_eq!(
            pkg_rels(&tree, "npm --prefix vendor install", ""),
            ["vendor", "vendor/node_modules"]
        );
        let _ = std::fs::remove_dir_all(&tree);
    }

    /// What writes nothing there names nothing: the subcommands that only
    /// read or run, a global install, a dry run, a lockfile-only run, and
    /// words that only mention the install.
    #[test]
    fn a_package_manager_command_that_writes_nothing_there_names_nothing() {
        let modules = ws().join("ws/node_modules");
        for command in [
            "npm --version",
            "npm run build",
            "npm run build -- --cwd secret",
            "npm test",
            "npm start",
            "npm ls",
            "npm init -y",
            "npm cache verify",
            "npm audit",
            "npm audit signatures",
            "npm exec -- tsc",
            // what follows a subcommand that writes nothing is its own
            "npm cache clean --force",
            "npm cache add x",
            "npm cache clean --prefix vendor",
            "npm run install",
            "npm run i",
            "npm exec --offline -- jest",
            "npm test install",
            "npm config set cache secret --global",
            "npm install --dry-run",
            "npm ci --dry-run",
            "npm install --package-lock-only",
            "pnpm install --lockfile-only",
            "bun install --lockfile-only",
            "npm install -g",
            "npm install --global",
            "npm install -Dg jest",
            "npm i -g --cwd=vendor x",
            "pnpm i -g x",
            "bun add -g x",
            "yarn global add x",
            "yarn global add --prefix=vendor x",
            "npx tsc",
        ] {
            assert!(into(command, &modules).is_empty(), "{command}");
        }
        for command in [
            "echo npm install",
            "git commit -m \"npm install\"",
            "# npm install",
            "cat <<'EOF'\nnpm install\nEOF",
            "cat <<EOF\nnpm install\nEOF",
            "echo hi # npm install",
            "f() { npm install; }; f() { :; }",
        ] {
            assert!(rels(command).is_empty(), "{command}");
        }
    }

    /// Where the command moves its install, how it is read: the directory
    /// apart is a path of its own, glued or assigned it is the install's
    /// alone; `npm_config_prefix` moves a global install alone.
    #[test]
    fn a_package_manager_install_follows_the_directory_it_is_given() {
        let modules = ws().join("ws/node_modules");
        let vendor = ws().join("ws/vendor");
        for command in [
            "npm --prefix vendor install",
            "npm install --prefix vendor",
            "npm install --prefix=vendor",
            "npm install -C vendor",
            "npm install -Cvendor",
            "npm -C vendor ci",
            "pnpm install -C vendor",
            "pnpm install -Cvendor",
            "pnpm install --dir vendor",
            "pnpm install --dir=vendor",
            "pnpm add --cwd=vendor x",
            "yarn install --cwd vendor",
            "yarn install --cwd=vendor",
            "bun install --cwd vendor",
            "bun install --cwd=vendor",
        ] {
            assert!(into(command, &modules).is_empty(), "{command}");
            assert!(!into(command, &vendor).is_empty(), "{command}");
        }
        assert_eq!(
            rels("npm install --prefix vendor"),
            ["vendor", "vendor/node_modules"]
        );
        assert_eq!(
            rels("npm install --prefix=vendor"),
            ["vendor", "vendor/node_modules"]
        );
        assert_eq!(
            rels("npm install --cwd vendor"),
            ["vendor", "vendor/node_modules"]
        );
        assert_eq!(rels("pnpm add --cwd=vendor x"), ["vendor/node_modules"]);
        assert_eq!(rels("npm install -Cvendor"), ["vendor/node_modules"]);
        // the packages land in the directory itself
        for command in [
            "yarn install --modules-folder vendor",
            "yarn add --modules-folder=vendor x",
            "pnpm add --modules-dir vendor x",
            "pnpm add --modules-dir=vendor x",
        ] {
            assert_eq!(into(command, &vendor), ["vendor"], "{command}");
        }
        // a global install, a dry run or a lockfile-only run writes nothing
        // there, behind the directory too
        for command in [
            "npm --cwd=vendor install -g",
            "pnpm --cwd=vendor add -g x",
            "yarn global add --cwd=vendor x",
            "npm --cwd=vendor install --dry-run",
            "npm --cwd=vendor install --package-lock-only",
            "pnpm --cwd=vendor install --lockfile-only",
        ] {
            assert!(into(command, &vendor).is_empty(), "{command}");
        }
        // a global install lands in npm's own directory: the prefix the
        // command gave, on the command line (`-C` is npm's `--prefix`) or in
        // `npm_config_prefix`, which moves a global install alone — a local
        // one stays where the command stands
        assert_eq!(rels("npm --prefix=vendor install -g x"), ["vendor"]);
        assert_eq!(rels("npm i -g --prefix=vendor x"), ["vendor"]);
        assert_eq!(rels("npm i -g -C vendor x"), ["vendor"]);
        assert_eq!(rels("npm i -g -Cvendor x"), ["vendor"]);
        assert_eq!(rels("npm_config_prefix=vendor npm i -g x"), ["vendor"]);
        assert_eq!(rels("NPM_CONFIG_PREFIX=vendor npm i -g x"), ["vendor"]);
        assert_eq!(
            rels("export npm_config_prefix=vendor; npm i -g x"),
            ["vendor"]
        );
        assert_eq!(
            rels("npm_config_prefix=vendor npm install"),
            ["node_modules"]
        );
        assert_eq!(rels("NPM_CONFIG_PREFIX=vendor npm ci"), ["node_modules"]);
        // a directory the manager only changes into: the nearest
        // `package.json` decides again; npm's prefix is taken as it comes
        let tree = packages();
        assert_eq!(
            pkg_rels(&tree, "npm --prefix sub install", ""),
            ["sub", "sub/node_modules"]
        );
        assert_eq!(
            pkg_rels(&tree, "npm install --prefix=vendor", ""),
            ["vendor", "vendor/node_modules"]
        );
        assert_eq!(
            pkg_rels(&tree, "yarn install --cwd sub", ""),
            ["sub", "node_modules"]
        );
        assert_eq!(
            pkg_rels(&tree, "yarn install --cwd=vendor", ""),
            ["node_modules"]
        );
        assert_eq!(
            pkg_rels(&tree, "pnpm install -C src", ""),
            ["src", "src/node_modules"]
        );
        let _ = std::fs::remove_dir_all(&tree);
    }
}

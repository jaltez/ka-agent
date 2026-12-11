//! The terminal clients under a real pseudo-terminal. `script` gives the
//! binary a TTY, so a client runs the interactive path its key table and
//! its drawing live on; every other suite drives it through pipes and never
//! enters that path. util-linux `script` only, so the file is Linux-only.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthChar as _;

/// The answer the scripted speaker gives to the first turn.
const ANSWER: &str = "pty-hello";

/// In raw mode these arrive as bytes, never as signals.
const CTRL_C: &str = "\u{3}";
const CTRL_W: &str = "\u{17}";
const CTRL_Y: &str = "\u{19}";
const ENTER: &str = "\r";

/// The rest of what the full-screen client's keys arrive as.
const CTRL_R: &str = "\u{12}";
const CTRL_U: &str = "\u{15}";
const CTRL_G: &str = "\u{7}";
const TAB: &str = "\t";

/// The draft's row on the screen the pseudo-terminal gives.
const DRAFT: usize = 23;

/// The inline client's first row on a fresh data root.
const BANNER: &str =
    "☥ Ka · no model · local session · /help · /keys · Ctrl-C stops a reply, Ctrl-D quits";

fn temp_root(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ka-agent-pty-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

/// The client under a pseudo-terminal: what it prints is read here, and
/// what is written here reaches it as keystrokes.
struct Pty {
    child: Child,
    /// Chunks of output, from a thread that only reads.
    chunks: mpsc::Receiver<String>,
    read: String,
}

impl Pty {
    /// `ka-agent <args...>` in a 24 by 80 terminal, a local session on a
    /// fresh data root whose scripted speaker answers without a provider key.
    fn start(root: &std::path::Path, args: &[&str]) -> Pty {
        Self::answering(root, args, ANSWER, None)
    }

    /// The same, with the scripted speaker's answer, as it stands in the
    /// scenario's JSON, and `$VISUAL` for a client that hands its draft to
    /// an external editor.
    fn answering(
        root: &std::path::Path,
        args: &[&str],
        answer: &str,
        editor: Option<&std::path::Path>,
    ) -> Pty {
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let cfg = root.join("ka-agent.toml");
        std::fs::write(
            &cfg,
            format!(
                "workspace = {:?}\nmode = \"guarded\"\nturn_grace_secs = 5\n",
                ws.display().to_string()
            ),
        )
        .unwrap();
        let scenario = root.join("turn.json");
        std::fs::write(
            &scenario,
            format!(
                r#"{{ "steps": [ {{"text": "{answer}"}} ], "stop": "done", "cost_usd": 0.0001, "tokens": 3 }}"#
            ),
        )
        .unwrap();
        // `script` sizes the pseudo-terminal from its own terminal, which a
        // test does not have: the size is set on the slave first.
        let command = format!(
            "stty rows 24 cols 80; {} {} --config {} --scenario {}",
            env!("CARGO_BIN_EXE_ka-agent"),
            args.join(" "),
            cfg.display(),
            scenario.display()
        );
        let mut script = Command::new("script");
        script
            .args(["-q", "-e", "-f", "-c", &command, "/dev/null"])
            .env("KA_AGENT_DATA_DIR", root.join("data"))
            .env_remove("KA_MODEL")
            .env("TERM", "xterm-256color")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(editor) = editor {
            script.env("VISUAL", editor);
        }
        let mut child = script.spawn().unwrap();
        // A pipe has no read timeout, so the reading happens on its own
        // thread and the test waits on the channel instead.
        let (tx, chunks) = mpsc::channel();
        let mut out = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match out.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx
                            .send(String::from_utf8_lossy(&buf[..n]).into_owned())
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });
        Pty {
            child,
            chunks,
            read: String::new(),
        }
    }

    fn keys(&mut self, keys: &str) {
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(keys.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    /// Take what arrived since the last look. `false` once the output
    /// ended; a wait with nothing new is not that.
    fn pull(&mut self, wait: Duration) -> bool {
        match self.chunks.recv_timeout(wait) {
            Ok(chunk) => {
                self.read.push_str(&chunk);
                while let Ok(chunk) = self.chunks.try_recv() {
                    self.read.push_str(&chunk);
                }
                true
            }
            Err(mpsc::RecvTimeoutError::Timeout) => true,
            Err(mpsc::RecvTimeoutError::Disconnected) => false,
        }
    }

    /// Read until `done` accepts everything read so far.
    fn wait_for(&mut self, what: &str, timeout: Duration, done: impl Fn(&str) -> bool) {
        let deadline = Instant::now() + timeout;
        while !done(&self.read) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; read so far:\n{}",
                self.read
            );
            assert!(
                self.pull(Duration::from_millis(100)),
                "the client closed its terminal before {what}; read so far:\n{}",
                self.read
            );
        }
    }

    /// Stop reading and wait for the client to exit.
    fn finish(&mut self) -> (ExitStatus, String) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                self.pull(Duration::from_millis(200));
                return (status, self.read.clone());
            }
            assert!(
                Instant::now() < deadline,
                "the client did not exit; read:\n{}",
                self.read
            );
            self.pull(Duration::from_millis(100));
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What a client printed without its ANSI escape sequences, cut at every
/// line end and every row start. The inline client redraws its live area in
/// place, so the raw stream holds every draft it ever showed; a transcript
/// row, printed once, is one exact piece of this.
fn pieces(read: &str) -> Vec<String> {
    let mut plain = String::new();
    let mut chars = read.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek() {
                // A control sequence: its parameters, then one final byte.
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if c.is_ascii_alphabetic() || c == '~' {
                            break;
                        }
                    }
                }
                // An operating-system command: it ends at BEL or ESC.
                Some(']') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if c == '\u{7}' || c == '\x1b' {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' | '\r' => plain.push('\n'),
            c => plain.push(c),
        }
    }
    plain.split('\n').map(str::to_string).collect()
}

fn has_piece(read: &str, piece: &str) -> bool {
    pieces(read).iter().any(|p| p == piece)
}

fn has_prefix(read: &str, prefix: &str) -> bool {
    pieces(read).iter().any(|p| p.starts_with(prefix))
}

fn count(read: &str, part: &str) -> usize {
    read.matches(part).count()
}

/// The turn footer: `· <time> · $<cost> · <n> tok`.
fn has_footer(read: &str) -> bool {
    pieces(read)
        .iter()
        .any(|p| p.starts_with("· ") && p.ends_with(" tok"))
}

/// Every row a terminal would have shown for what the full-screen client
/// wrote, with its place on the screen, as each stood whenever the cursor
/// left it. The client paints with differences - a space that was already
/// there is not written again - so a row is seldom one run of bytes in the
/// stream; this is what a 24 by 80 screen makes of them.
fn shown_rows(read: &str) -> Vec<(usize, String)> {
    const ROWS: usize = 24;
    const COLS: usize = 80;
    // A blank cell is a space: the stream never writes one that was
    // already there.
    let mut cells = vec![" ".to_string(); ROWS * COLS];
    let (mut x, mut y) = (0, 0);
    let mut seen = Vec::new();
    let mut chars = read.chars();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                let mut params = String::new();
                let mut last = '\0';
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() || c == '~' {
                        last = c;
                        break;
                    }
                    params.push(c);
                }
                // The introducer is not a parameter.
                let params = params.trim_start_matches('[');
                match last {
                    // The alternate screen is blank on the way in and out.
                    'h' | 'l' if params == "?1049" => {
                        cells.fill_with(|| " ".to_string());
                        (x, y) = (0, 0);
                    }
                    'H' => {
                        seen.push((y, row_at(&cells, y)));
                        let (row, col) = params.split_once(';').unwrap_or(("1", "1"));
                        y = row
                            .parse::<usize>()
                            .unwrap_or(1)
                            .saturating_sub(1)
                            .min(ROWS - 1);
                        x = col.parse::<usize>().unwrap_or(1).saturating_sub(1);
                    }
                    // A weight, a color, the cursor's visibility, the paste
                    // and focus reports.
                    _ => {}
                }
            }
            '\r' => x = 0,
            '\n' => y = (y + 1).min(ROWS - 1),
            c if c.is_control() => {}
            c => {
                let w = c.width().unwrap_or(1);
                if w == 0 {
                    // A combining mark joins the cell before it.
                    if x > 0 {
                        cells[y * COLS + x - 1].push(c);
                    }
                    continue;
                }
                for i in 0..w {
                    if x + i < COLS {
                        cells[y * COLS + x + i] = if i == 0 { c.to_string() } else { " ".into() };
                    }
                }
                x = (x + w).min(COLS);
            }
        }
    }
    seen.push((y, row_at(&cells, y)));
    seen
}

/// One row of the screen, without the blanks that pad it.
fn row_at(cells: &[String], y: usize) -> String {
    cells[y * 80..y * 80 + 80].concat().trim_end().to_string()
}

/// Whether the full-screen client showed a row that is exactly `row`.
fn showed(read: &str, row: &str) -> bool {
    shown_rows(read).iter().any(|(_, r)| r == row)
}

/// Whether it showed a row that starts with `prefix`.
fn showed_prefix(read: &str, prefix: &str) -> bool {
    shown_rows(read).iter().any(|(_, r)| r.starts_with(prefix))
}

/// Whether it showed a row that carries `part`.
fn showed_part(read: &str, part: &str) -> bool {
    shown_rows(read).iter().any(|(_, r)| r.contains(part))
}

/// The row `y` last showed.
fn last_on(read: &str, y: usize) -> Option<String> {
    shown_rows(read)
        .into_iter()
        .rev()
        .find(|(at, _)| *at == y)
        .map(|(_, row)| row)
}

/// Whether it showed the full-screen client's turn footer.
fn showed_footer(read: &str) -> bool {
    shown_rows(read)
        .iter()
        .any(|(_, r)| r.starts_with("· ") && r.ends_with(" tok"))
}

/// The inline client in a real terminal: the banner, a draft that shows
/// what is typed, the kill ring, a submission that lands in the transcript
/// and is answered, a router command, and a clean exit.
#[test]
fn inline_client_types_submits_answers_and_leaves_in_a_terminal() {
    let root = temp_root("inline");
    let mut pty = Pty::start(&root, &["chat"]);
    pty.wait_for("the banner", Duration::from_secs(30), |r| {
        has_piece(r, BANNER)
    });

    // What is typed is drawn in the draft row.
    pty.keys("hello from a terminal");
    pty.wait_for("the draft", Duration::from_secs(10), |r| {
        has_prefix(r, "» hello from a terminal")
    });

    // The kill ring: Ctrl-W drops the last word, Ctrl-Y brings it back.
    pty.keys(CTRL_W);
    pty.wait_for("the word dropped", Duration::from_secs(10), |r| {
        has_piece(r, "» hello from a ")
    });
    pty.keys(CTRL_Y);
    pty.wait_for("the word yanked back", Duration::from_secs(10), |r| {
        has_piece(r, "» hello from a terminal")
    });

    // Enter submits it: the transcript keeps the line, the answer follows
    // as rendered Markdown, and the footer ends the turn.
    pty.keys(ENTER);
    pty.wait_for(
        "the submitted line, the answer and the footer",
        Duration::from_secs(60),
        |r| has_prefix(r, "» hello from a terminal") && has_prefix(r, ANSWER) && has_footer(r),
    );

    // A router command answers in place, and /quit leaves.
    pty.keys("/keys");
    pty.wait_for("/keys in the draft", Duration::from_secs(10), |r| {
        has_piece(r, "» /keys")
    });
    pty.keys(ENTER);
    pty.wait_for("the key table", Duration::from_secs(10), |r| {
        has_prefix(r, "Ctrl-O") && has_prefix(r, "Ctrl-Y") && has_prefix(r, "Esc")
    });
    pty.keys("/quit");
    pty.keys(ENTER);
    let (status, read) = pty.finish();
    assert!(status.success(), "exit was {status:?}; read:\n{read}");
    assert!(read.contains("rests."), "the farewell:\n{read}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Ctrl-C in a terminal clears a draft before anything else, and quits only
/// on the second press inside its window.
#[test]
fn inline_client_ctrl_c_clears_a_draft_and_quits_twice() {
    let root = temp_root("ctrl-c");
    let mut pty = Pty::start(&root, &["chat"]);
    pty.wait_for("the banner", Duration::from_secs(30), |r| {
        has_piece(r, BANNER)
    });

    // A draft is cleared, not submitted.
    pty.keys("discard me");
    pty.wait_for("the draft", Duration::from_secs(10), |r| {
        has_prefix(r, "» discard me")
    });
    pty.keys(CTRL_C);
    pty.keys("kept");
    pty.keys(ENTER);
    pty.wait_for(
        "what replaced the cleared draft, submitted",
        Duration::from_secs(10),
        |r| has_prefix(r, "» kept"),
    );
    assert!(
        !has_prefix(&pty.read, "» discard mekept"),
        "Ctrl-C must clear the draft:\n{}",
        pty.read
    );

    // The turn settles first.
    pty.wait_for("the answer and the footer", Duration::from_secs(60), |r| {
        has_prefix(r, ANSWER) && has_footer(r)
    });

    // Idle and empty: a Ctrl-C asks for a second one. One that lands while
    // the turn is still settling only tries to stop it, so ask until it does.
    let hint = "(press Ctrl-C again to quit)";
    let deadline = Instant::now() + Duration::from_secs(30);
    while count(&pty.read, hint) == 0 {
        assert!(
            Instant::now() < deadline,
            "the quit was never armed:\n{}",
            pty.read
        );
        let at = pty.read.len();
        pty.keys(CTRL_C);
        pty.wait_for(
            "the quit hint or a turn still settling",
            Duration::from_secs(10),
            |r| {
                let fresh = &r[at..];
                count(fresh, hint) > 0
                    || fresh.contains("nothing to stop")
                    || fresh.contains("stopping")
            },
        );
    }

    // The asking expires: a press long after it asks again, and the press
    // inside the new window quits.
    std::thread::sleep(Duration::from_millis(2500));
    let at = pty.read.len();
    pty.keys(CTRL_C);
    pty.wait_for("the quit hint again", Duration::from_secs(10), |r| {
        count(&r[at..], hint) > 0
    });
    assert!(
        pty.child.try_wait().unwrap().is_none(),
        "a single Ctrl-C never quits"
    );
    pty.keys(CTRL_C);
    let (status, read) = pty.finish();
    assert!(status.success(), "exit was {status:?}; read:\n{read}");
    assert!(read.contains("rests."), "the farewell:\n{read}");
    let _ = std::fs::remove_dir_all(&root);
}

/// The full-screen client in a real terminal: the screen is taken over and
/// the first frame is there before any key; the kill ring and a submission
/// reach the agent, the answer lands in the transcript right above the
/// status line; a Ctrl-C asks before it quits and the asking expires by
/// itself, and `/quit` gives the terminal back.
#[test]
fn full_screen_client_types_answers_and_gives_the_terminal_back() {
    let root = temp_root("tui");
    let mut pty = Pty::start(&root, &["tui"]);
    pty.wait_for(
        "the alternate screen and the first frame",
        Duration::from_secs(30),
        |r| r.contains("\x1b[?1049h") && showed_prefix(r, "☥ Ka"),
    );

    // What is typed reaches the shared editor: Ctrl-W drops the last word,
    // Ctrl-Y brings it back, and Enter submits the whole line.
    pty.keys("hello from a terminal");
    pty.keys(CTRL_W);
    pty.keys(CTRL_Y);
    pty.keys(ENTER);
    pty.wait_for(
        "the submitted line, the answer and the footer",
        Duration::from_secs(60),
        |r| showed(r, "» hello from a terminal") && showed_prefix(r, ANSWER) && showed_footer(r),
    );
    // A settled turn ends right above the status line: nothing moves away
    // from the draft.
    let rows = shown_rows(&pty.read);
    let footer = rows
        .iter()
        .rev()
        .find(|(_, r)| r.starts_with("· ") && r.ends_with(" tok"));
    let status = rows.iter().rev().find(|(_, r)| r.starts_with("☥ Ka"));
    assert_eq!(
        footer.map(|(y, _)| *y),
        status.map(|(y, _)| y - 1),
        "{rows:?}"
    );

    // Idle and empty: a Ctrl-C asks for a second one, in the row above the
    // status line. One that lands while the turn is still settling only
    // tries to stop it, so ask until it does.
    let hint = "(press Ctrl-C again to quit)";
    let deadline = Instant::now() + Duration::from_secs(30);
    while !showed(&pty.read, hint) {
        assert!(
            Instant::now() < deadline,
            "the quit was never armed:\n{}",
            pty.read
        );
        let at = pty.read.len();
        pty.keys(CTRL_C);
        pty.wait_for(
            "the quit hint or a turn still settling",
            Duration::from_secs(10),
            |r| {
                showed(r, hint)
                    || showed_part(&r[at..], "nothing to stop")
                    || showed_part(&r[at..], "stopping")
            },
        );
    }

    // The asking expires by itself: the hint leaves the screen (the
    // transcript's last row takes its place back), and one Ctrl-C never
    // quits.
    let hint_at = shown_rows(&pty.read)
        .into_iter()
        .rev()
        .find(|(_, r)| r == hint)
        .map(|(y, _)| y)
        .unwrap();
    pty.wait_for("the hint gone", Duration::from_secs(10), |r| {
        last_on(r, hint_at).is_some_and(|row| !row.starts_with(hint))
    });
    assert!(
        pty.child.try_wait().unwrap().is_none(),
        "a single Ctrl-C never quits"
    );

    pty.keys("/quit");
    pty.keys(ENTER);
    let (status, read) = pty.finish();
    assert!(status.success(), "exit was {status:?}; read:\n{read}");
    assert!(
        read.contains("\x1b[?1049l"),
        "the alternate screen is left:\n{read}"
    );
    assert!(read.contains("rests."), "the farewell:\n{read}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Nothing the model wrote reaches the terminal as an escape: an answer
/// carrying a clipboard write and a screen clear prints as inert text.
#[test]
fn full_screen_client_prints_no_escape_the_model_wrote() {
    let root = temp_root("tui-escapes");
    let mut pty = Pty::answering(
        &root,
        &["tui"],
        "evil\\u001b]52;c;ZXZpbA==\\u0007hand\\u001b[2J",
        None,
    );
    pty.wait_for("the first frame", Duration::from_secs(30), |r| {
        r.contains("\x1b[?1049h") && showed_prefix(r, "☥ Ka")
    });
    pty.keys("go");
    pty.keys(ENTER);
    pty.wait_for(
        "the answer as text, and the footer",
        Duration::from_secs(60),
        |r| showed_prefix(r, "evil") && showed_footer(r),
    );
    pty.keys("/quit");
    pty.keys(ENTER);
    let (status, read) = pty.finish();
    assert!(status.success(), "exit was {status:?}; read:\n{read}");
    assert!(
        !read.contains("\u{1b}]"),
        "an operating-system command got through:\n{read}"
    );
    assert!(
        !read.contains("\x1b[2J"),
        "a screen clear got through:\n{read}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Tab, Ctrl-R and Ctrl-G in a real terminal: a completed command
/// submits, the reverse search brings a history line back into the draft,
/// and an external editor rewrites the draft while the screen is given
/// away and taken back.
#[test]
fn full_screen_client_completes_searches_the_history_and_edits_outside() {
    let root = temp_root("tui-keys");
    // The external editor: a script that rewrites the draft's file.
    let editor = root.join("editor.sh");
    std::fs::write(&editor, "#!/bin/sh\nsed -i 's/history/outside/' \"$1\"\n").unwrap();
    let mut perms = std::fs::metadata(&editor).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&editor, perms).unwrap();
    let mut pty = Pty::answering(&root, &["tui"], ANSWER, Some(&editor));
    pty.wait_for("the first frame", Duration::from_secs(30), |r| {
        r.contains("\x1b[?1049h") && showed_prefix(r, "☥ Ka")
    });

    // A first turn leaves a line in the history.
    pty.keys("hello from the history");
    pty.keys(ENTER);
    pty.wait_for("the first turn settled", Duration::from_secs(60), |r| {
        showed(r, "» hello from the history") && showed_footer(r)
    });

    // Tab completes `/ke` to the one command that starts with it, and
    // Enter submits the completed word.
    pty.keys("/ke");
    pty.keys(TAB);
    pty.wait_for(
        "the completed command in the draft",
        Duration::from_secs(10),
        |r| last_on(r, DRAFT).as_deref() == Some("» /keys"),
    );
    pty.keys(ENTER);
    pty.wait_for("the key table", Duration::from_secs(10), |r| {
        showed(r, "» /keys") && showed_part(r, "Ctrl-O")
    });

    // Ctrl-R: the prompt takes the draft's row, with the first hit; Enter
    // brings that hit into the draft.
    pty.keys(CTRL_R);
    pty.keys("hist");
    pty.wait_for("the reverse search", Duration::from_secs(10), |r| {
        showed(r, "(reverse-i-search)`hist': hello from the history")
    });
    pty.keys(ENTER);
    pty.wait_for("the hit in the draft", Duration::from_secs(10), |r| {
        last_on(r, DRAFT).as_deref() == Some("» hello from the history")
    });

    // Ctrl-G: the editor owns the terminal meanwhile, and its text comes
    // back into the draft.
    pty.keys(CTRL_G);
    pty.wait_for("the draft edited outside", Duration::from_secs(30), |r| {
        last_on(r, DRAFT).as_deref() == Some("» hello from the outside")
    });
    // The screen was left for the editor and taken back after it.
    assert_eq!(
        count(&pty.read, "\x1b[?1049l"),
        1,
        "left once:\n{}",
        pty.read
    );
    assert_eq!(
        count(&pty.read, "\x1b[?1049h"),
        2,
        "entered twice:\n{}",
        pty.read
    );

    pty.keys(CTRL_U);
    pty.keys("/quit");
    pty.keys(ENTER);
    let (status, read) = pty.finish();
    assert!(status.success(), "exit was {status:?}; read:\n{read}");
    assert!(read.contains("rests."), "the farewell:\n{read}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Ctrl-P: the operator panels, from any point in the full-screen client.
const CTRL_P: &str = "\u{10}";

/// One admin request to the TUI's own local host.
fn admin(root: &std::path::Path, req: serde_json::Value) -> serde_json::Value {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;
    let sock = root.join("data/admin.sock");
    let mut stream = UnixStream::connect(&sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(format!("{req}\n").as_bytes()).unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(line.trim()).unwrap()
}

/// The operator panels over the local host the TUI starts: the palette, the
/// status report, and the queue panel - the same operations the daemon and
/// the web panel serve.
#[test]
fn the_operator_panels_read_the_host() {
    let root = temp_root("panels");
    let mut tui = Pty::start(&root, &["tui"]);
    tui.wait_for("the prompt", Duration::from_secs(10), |read| {
        read.contains("»")
    });
    // A reminder for the tasks panel (the local host serves the socket).
    let added = admin(
        &root,
        serde_json::json!({"op": "task_add", "kind": "reminder", "args": "30m call the bank"}),
    );
    assert_eq!(added["ok"], true, "{added}");
    tui.keys(CTRL_P);
    tui.wait_for("the palette", Duration::from_secs(5), |read| {
        read.contains("operator panels")
    });
    tui.keys(ENTER);
    tui.wait_for("the status panel", Duration::from_secs(5), |read| {
        read.contains("state")
    });
    // Only the frames after this point matter: the palette's reopening must
    // be seen, not remembered from the first time it was drawn.
    tui.read.clear();
    tui.keys("\u{1b}");
    tui.wait_for("the palette again", Duration::from_secs(5), |read| {
        read.contains("▸ status")
    });
    tui.keys("\u{1b}[B");
    tui.wait_for("queue selected", Duration::from_secs(5), |read| {
        read.contains("▸ queue")
    });
    tui.keys(ENTER);
    // The panel's rows are written as runs split by cursor moves, so the
    // footer is the contiguous marker that it drew.
    tui.wait_for("the queue panel", Duration::from_secs(5), |read| {
        read.contains("x remove")
    });
    // Tasks, memory and the log tail, from the same palette.
    tui.read.clear();
    tui.keys("\u{1b}");
    tui.keys("\u{1b}[B\u{1b}[B\u{1b}[B"); // status -> tasks
    tui.keys(ENTER);
    tui.wait_for("the tasks panel", Duration::from_secs(5), |read| {
        read.contains("p pause/resume")
    });
    // The reminder's snooze prompt: type a time, submit, back to the panel.
    tui.keys("s");
    // The prompt's own footer is the contiguous marker (its text row is
    // written as runs split by the cells that did not change).
    tui.wait_for("the snooze prompt", Duration::from_secs(5), |read| {
        read.contains("Enter snooze")
    });
    tui.keys("10m");
    tui.keys(ENTER);
    tui.keys("\u{1b}");
    tui.keys("\u{1b}[B\u{1b}[B\u{1b}[B\u{1b}[B"); // -> memory
    tui.keys(ENTER);
    tui.wait_for("the memory panel", Duration::from_secs(5), |read| {
        read.contains("y accept")
    });
    tui.keys("\u{1b}");
    tui.keys("\u{1b}[B\u{1b}[B\u{1b}[B\u{1b}[B\u{1b}[B\u{1b}[B"); // -> logs
    tui.keys(ENTER);
    tui.wait_for("the logs panel", Duration::from_secs(5), |read| {
        read.contains("daemon.log")
    });
    // The models panel cycles the mode and the effort.
    tui.keys("\u{1b}");
    tui.keys("\u{1b}[B\u{1b}[B\u{1b}[B\u{1b}[B\u{1b}[B"); // -> models
    tui.keys(ENTER);
    tui.wait_for("the models panel", Duration::from_secs(5), |read| {
        read.contains("m mode · e effort")
    });
    tui.keys("m");
    tui.keys("e");
    tui.keys("\u{1b}");
    tui.keys("q");
    tui.keys("/quit\r");
    let (status, read) = tui.finish();
    assert!(status.success(), "exit was {status:?}; read:\n{read}");
    let _ = std::fs::remove_dir_all(&root);
}

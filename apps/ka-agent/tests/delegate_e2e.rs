//! Delegate e2e: the real `ka-agent` binary, its scripted engine speaker
//! and the real `kagent` MCP bridge — the model calls `kagent__delegate`,
//! the daemon starts a supervised child that asks before it writes, the
//! operator answers the child's card from the parent's surface, and the
//! child's report comes back as the session's next turn.
//!
//! One scenario drives both workers (the console forces it on every
//! open): the parent calls `kagent__delegate` and then a bash write of its
//! own; the child replays the same steps — its `kagent__delegate` call is
//! refused at admit (a delegate cannot nest), and its bash write is the
//! card under test. Every assertion counts envelopes on the admin attach
//! stream, so "no approval" is the absence of an `"ev":"approval"` line.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

struct Chat {
    child: Child,
    rx: Receiver<String>,
    seen: std::cell::RefCell<String>,
    log: std::path::PathBuf,
}

impl Drop for Chat {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The admin attach stream: every envelope as one JSON line.
struct Tap {
    rx: Receiver<String>,
    seen: std::cell::RefCell<String>,
}

impl Tap {
    fn connect(root: &std::path::Path) -> Self {
        let sock = root.join("data/admin.sock");
        let deadline = Instant::now() + Duration::from_secs(20);
        while !sock.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(sock.exists(), "local chat did not bind the admin socket");
        let mut stream = std::os::unix::net::UnixStream::connect(&sock).unwrap();
        stream
            .write_all(b"{\"op\":\"attach\",\"since\":0}\n")
            .unwrap();
        stream.flush().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Tap {
            rx,
            seen: std::cell::RefCell::new(String::new()),
        }
    }

    fn drain(&self) {
        while let Ok(line) = self.rx.try_recv() {
            self.seen.borrow_mut().push_str(&line);
            self.seen.borrow_mut().push('\n');
        }
    }

    /// Wait until output appended after `from` contains `needle`.
    fn expect_from(&self, needle: &str, from: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            self.drain();
            let hit = {
                let seen = self.seen.borrow();
                seen.len() > from && seen[from..].contains(needle)
            };
            if hit {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for {needle:?}; attach stream:\n{}",
                    self.seen.borrow()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn mark(&self) -> usize {
        self.drain();
        self.seen.borrow().len()
    }

    /// Occurrences of `needle` appended after `from`.
    fn count_from(&self, needle: &str, from: usize) -> usize {
        self.drain();
        self.seen.borrow()[from..].matches(needle).count()
    }

    /// The next approval card after `from` whose id is not in `handled`:
    /// (id, question).
    fn next_approval(
        &self,
        from: usize,
        handled: &[String],
        timeout: Duration,
    ) -> (String, String) {
        let deadline = Instant::now() + timeout;
        loop {
            self.drain();
            // The first card after `from` that is not handled yet — not the
            // first card filtered afterwards (that one is usually handled).
            let found = self.seen.borrow()[from..]
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|env| env["ev"] == "approval")
                .map(|env| {
                    (
                        env["id"].as_str().unwrap_or("").to_string(),
                        env["question"].as_str().unwrap_or("").to_string(),
                    )
                })
                .find(|(id, _)| !id.is_empty() && !handled.contains(id));
            if let Some(card) = found {
                return card;
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for an approval card; attach stream:\n{}",
                    self.seen.borrow()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Ask-mode chat over `root/ws` with delegates on (the chat_e2e /
/// checkpoint_e2e harness); `ttl_secs` is the approval TTL.
fn spawn(root: &std::path::Path, scenario: &std::path::Path, ttl_secs: u32) -> Chat {
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let cfg = root.join("ka-agent.toml");
    std::fs::write(
        &cfg,
        format!(
            "workspace = {:?}\nmode = \"guarded\"\napproval_ttl_secs = {ttl_secs}\n\
             turn_grace_secs = 5\n[delegate]\nenabled = true\n",
            ws.display().to_string()
        ),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
        .arg("chat")
        .arg("--config")
        .arg(&cfg)
        .arg("--scenario")
        .arg(scenario)
        .env("KA_AGENT_DATA_DIR", root.join("data"))
        .env_remove("KA_MODEL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(
            std::fs::File::create(root.join("chat.stderr")).unwrap(),
        ))
        .spawn()
        .unwrap();
    let rx = {
        let out = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        rx
    };
    Chat {
        child,
        rx,
        seen: std::cell::RefCell::new(String::new()),
        log: root.join("chat.stderr"),
    }
}

impl Chat {
    fn send(&mut self, line: &str) {
        let mut stdin = self.child.stdin.take().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
        self.child.stdin.replace(stdin);
    }

    fn expect(&mut self, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            while let Ok(line) = self.rx.try_recv() {
                self.seen.borrow_mut().push_str(&line);
                self.seen.borrow_mut().push('\n');
            }
            if self.seen.borrow().contains(needle) {
                return;
            }
            if Instant::now() >= deadline {
                let log = std::fs::read_to_string(&self.log).unwrap_or_default();
                panic!(
                    "timed out waiting for {needle:?}; transcript:\n{}\nstderr:\n{log}",
                    self.seen.borrow()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn scenario_file(root: &std::path::Path, body: &str) -> std::path::PathBuf {
    let p = root.join("delegate.json");
    std::fs::write(&p, body).unwrap();
    p
}

fn temp_root(tag: &str) -> std::path::PathBuf {
    // Short by design: the admin socket lives under `data/`, and macOS
    // refuses a sun_path of 104 bytes or more.
    let d = std::env::temp_dir().join(format!("ka-dlg-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// One script for both workers. The parent: call the delegate, then a bash
/// write of its own, then its reply. The child replays it: the
/// `kagent__delegate` call is outside its toolset (refused at admit — no
/// nesting), the bash write is its card, and `wrote it` is its report. The
/// last step is the parent's answer to the report turn.
const SCENARIO: &str = r#"{ "steps": [
    {"call": {"tool": "kagent__delegate", "args": {"task": "write delegate.txt saying hello", "tools": ["bash"]}}},
    {"call": {"tool": "bash", "args": {"command": "echo hello from the delegate > delegate.txt"}}},
    {"end_turn": "wrote it"},
    {"end_turn": "REPORT TURN RAN"}
], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#;

const WRITE_ASK: &str = "run `echo hello from the delegate > delegate.txt`?";

/// The three cards of the scenario, answered as they come: the parent's
/// `kagent__delegate` is allowed (that starts the child), the parent's own
/// bash write is denied (the file must be the child's alone), and the
/// child's card gets `child`.
fn play_cards(chat: &mut Chat, tap: &Tap, from: usize, child: &str) -> String {
    let mut handled: Vec<String> = Vec::new();
    let mut child_id = None;
    for _ in 0..3 {
        let (id, question) = tap.next_approval(from, &handled, Duration::from_secs(90));
        handled.push(id.clone());
        if question.contains("kagent__delegate") {
            chat.send(&format!("/y {id}"));
        } else if question.starts_with("delegate ") {
            assert!(question.contains(WRITE_ASK), "{question}");
            child_id = Some(id.clone());
            chat.send(&format!("/{child} {id}"));
        } else {
            assert!(question.contains(WRITE_ASK), "{question}");
            chat.send(&format!("/n {id}"));
        }
    }
    child_id.expect("the child's card")
}

/// `/y` on the delegate's card: the write lands with a checkpoint under the
/// parent's session, and the report runs as the next turn. The child's own
/// `kagent__delegate` call never starts a second delegate.
#[test]
fn delegate_card_allow_lands_the_write_and_reports_next() {
    let root = temp_root("allow");
    let sc = scenario_file(&root, SCENARIO);
    let mut chat = spawn(&root, &sc, 300);
    let tap = Tap::connect(&root);
    chat.expect("local session", Duration::from_secs(60));
    let from = tap.mark();
    chat.send("delegate the note");

    let child = play_cards(&mut chat, &tap, from, "y");
    assert!(!child.is_empty());

    // The write is the child's: the parent's own was denied.
    let note = root.join("ws").join("delegate.txt");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !note.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        std::fs::read_to_string(&note).unwrap_or_default(),
        "hello from the delegate\n"
    );
    // The child's tool row on the parent's surface, tagged.
    tap.expect_from("\"tool\":\"delegate:bash\"", from, Duration::from_secs(60));
    tap.expect_from(
        "\"tool\":\"delegate\",\"detail\":\"write delegate.txt saying hello\"",
        from,
        Duration::from_secs(60),
    );
    // The report is the parent's next turn, and the child's own delegate
    // call started nothing: one delegate row, one `kagent__delegate` card.
    chat.expect("REPORT TURN RAN", Duration::from_secs(120));
    tap.expect_from(
        "\"tool\":\"delegate\",\"ok\":true",
        from,
        Duration::from_secs(60),
    );
    assert_eq!(
        tap.count_from(
            "\"tool\":\"delegate\",\"detail\":\"write delegate.txt",
            from
        ),
        1,
        "a nested delegate started: {}",
        tap.seen.borrow()
    );
    assert_eq!(
        tap.seen.borrow()[from..]
            .lines()
            .filter(|line| line.contains("\"ev\":\"approval\"") && line.contains("kagent__delegate"))
            .count(),
        1,
        "the child's own kagent__delegate call raised a card"
    );
    // A checkpoint under the parent's session, before the allowed write.
    let m = chat_mark(&chat);
    chat.send("/rewind");
    chat_expect_from(
        &mut chat,
        "checkpoints (newest first",
        m,
        Duration::from_secs(30),
    );
    chat_expect_from(&mut chat, "before delegate ", m, Duration::from_secs(30));
    chat_expect_from(
        &mut chat,
        "run `echo hello from the delegate",
        m,
        Duration::from_secs(30),
    );
    assert!(
        !chat.seen.borrow().contains("<delegate-report"),
        "the runtime-authored report was echoed as something someone said"
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// `/n` on the delegate's card: the file stays untouched, no checkpoint,
/// and the child still reports.
#[test]
fn delegate_card_deny_leaves_the_file_untouched() {
    let root = temp_root("deny");
    let sc = scenario_file(&root, SCENARIO);
    let mut chat = spawn(&root, &sc, 300);
    let tap = Tap::connect(&root);
    chat.expect("local session", Duration::from_secs(60));
    let from = tap.mark();
    chat.send("delegate the note");
    play_cards(&mut chat, &tap, from, "n");
    tap.expect_from(
        "\"tool\":\"delegate:bash\",\"ok\":false",
        from,
        Duration::from_secs(60),
    );
    chat.expect("REPORT TURN RAN", Duration::from_secs(120));
    assert!(
        !root.join("ws").join("delegate.txt").exists(),
        "a denied write landed"
    );
    // The report turn's own end (the second `turn_finished`): `/rewind`
    // between cycles.
    let deadline = Instant::now() + Duration::from_secs(60);
    while tap.count_from("\"ev\":\"turn_finished\"", from) < 2 {
        assert!(
            Instant::now() < deadline,
            "the report turn never finished; stream:\n{}",
            tap.seen.borrow()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let m = chat_mark(&chat);
    chat.send("/rewind");
    // The reply is a list or "no checkpoints": approving the delegate's
    // START checkpoints like every Allow does, but the child's denied
    // write never does — its card's question is on no checkpoint line.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        while let Ok(line) = chat.rx.try_recv() {
            chat.seen.borrow_mut().push_str(&line);
            chat.seen.borrow_mut().push('\n');
        }
        let seen = chat.seen.borrow()[m..].to_string();
        if seen.contains("checkpoints (newest first") || seen.contains("no checkpoints") {
            assert!(
                !seen.contains("before delegate ")
                    && !seen.contains("run `echo hello from the delegate"),
                "a denied write left a checkpoint:\n{seen}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no /rewind reply; transcript:\n{}",
            chat.seen.borrow()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// Nobody answers the child's card: its TTL declines it (audited on the
/// stream as an expiry), the write never happens, and the child goes on to
/// its report.
#[test]
fn delegate_card_expires_with_the_ttl() {
    let root = temp_root("ttl");
    let sc = scenario_file(&root, SCENARIO);
    // Three seconds for every card: the two the test answers by hand are
    // answered at once.
    let mut chat = spawn(&root, &sc, 3);
    let tap = Tap::connect(&root);
    chat.expect("local session", Duration::from_secs(60));
    let from = tap.mark();
    chat.send("delegate the note");
    let mut handled: Vec<String> = Vec::new();
    let mut child = None;
    while child.is_none() {
        let (id, question) = tap.next_approval(from, &handled, Duration::from_secs(90));
        handled.push(id.clone());
        if question.contains("kagent__delegate") {
            chat.send(&format!("/y {id}"));
        } else if question.starts_with("delegate ") {
            child = Some(id);
        } else {
            chat.send(&format!("/n {id}"));
        }
    }
    let child = child.unwrap();
    tap.expect_from(
        &format!("\"ev\":\"approval_settled\",\"id\":\"{child}\",\"status\":\"Expired\""),
        from,
        Duration::from_secs(60),
    );
    tap.expect_from(
        "\"tool\":\"delegate:bash\",\"ok\":false",
        from,
        Duration::from_secs(60),
    );
    chat.expect("REPORT TURN RAN", Duration::from_secs(120));
    assert!(!root.join("ws").join("delegate.txt").exists());
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

fn chat_mark(chat: &Chat) -> usize {
    chat.seen.borrow().len()
}

fn chat_expect_from(chat: &mut Chat, needle: &str, from: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        while let Ok(line) = chat.rx.try_recv() {
            chat.seen.borrow_mut().push_str(&line);
            chat.seen.borrow_mut().push('\n');
        }
        if chat.seen.borrow().len() > from && chat.seen.borrow()[from..].contains(needle) {
            return;
        }
        if Instant::now() >= deadline {
            let log = std::fs::read_to_string(&chat.log).unwrap_or_default();
            panic!(
                "timed out waiting for {needle:?}; transcript:\n{}\nstderr:\n{log}",
                chat.seen.borrow()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

//! Grants e2e: path grants, the install gate and `grants.full`, driven
//! through the real binary + scripted scenarios (the chat_e2e pattern).
//! Every assertion counts approval envelopes on the admin attach stream,
//! so "no approval" is the absence of an `"ev":"approval"` line, not a
//! timeout.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

struct Chat {
    child: Child,
    rx: Receiver<String>,
    seen: std::cell::RefCell<String>,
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
}

/// Spawn `ka-agent chat` with an explicit mode and extra config lines.
fn spawn(root: &std::path::Path, scenario: &std::path::Path, mode: &str, extra: &str) -> Chat {
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let cfg = root.join("ka-agent.toml");
    std::fs::write(
        &cfg,
        format!(
            "workspace = {:?}\nmode = {:?}\napproval_ttl_secs = 300\nturn_grace_secs = 5\n{}",
            ws.display().to_string(),
            mode,
            extra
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
        .stderr(Stdio::null())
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
    }
}

impl Chat {
    fn send(&mut self, line: &str) {
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(format!("{line}\n").as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    /// Wait until stdout contains `needle`.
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
                panic!(
                    "timed out waiting for {needle:?}; output so far:\n{}",
                    self.seen.borrow()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn transcript(&self) -> String {
        while let Ok(line) = self.rx.try_recv() {
            self.seen.borrow_mut().push_str(&line);
            self.seen.borrow_mut().push('\n');
        }
        self.seen.borrow().clone()
    }
}

fn temp_root(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ka-agent-grants-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn scenario_file(root: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let p = root.join(name);
    std::fs::write(&p, body).unwrap();
    p
}

/// `ka-agent doctor --config <cfg> --json` output (with the instance's
/// data root pinned, matching the chat under test).
fn doctor_json(cfg: &std::path::Path, data_root: &std::path::Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
        .arg("doctor")
        .arg("--config")
        .arg(cfg)
        .arg("--json")
        .env("KA_AGENT_DATA_DIR", data_root)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Criterion 1 — `mode = "allow"`: bash in the workspace never asks, the turn
/// finishes and the tool output reaches the surface (a failed call's
/// excerpt is the only tool output surfaces see, so the scenario's
/// `echo hi` exits nonzero on purpose).
#[test]
fn allow_mode_bash_never_asks_and_outputs() {
    let root = temp_root("t1");
    let sc = scenario_file(
        &root,
        "t1.json",
        r#"{ "steps": [
            {"call": {"tool": "bash", "args": {"command": "echo hi; exit 1"}}},
            {"text": "ran it"}
        ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let mut chat = spawn(&root, &sc, "allow", "");
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    // the bash call finished with its output, no approval ever appeared,
    // and the turn completed
    tap.expect_from("\"tool\":\"bash\"", from, Duration::from_secs(60));
    // the failed call's first output line is the pinned engine's
    // "(exit N)" prefix — the excerpt is the only tool output any
    // surface carries; the stdout itself rides the model's tool result
    tap.expect_from("\"error\":\"(exit 1)", from, Duration::from_secs(30));
    tap.expect_from("\"ev\":\"turn_finished\"", from, Duration::from_secs(30));
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 0);
    chat.expect("ran it", Duration::from_secs(30));
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// Criterion 2 — `mode = "allow"` keeps the sandbox: a write outside the
/// workspace gets no approval and does not land; `sandbox = "off"` is the
/// switch that lets it land; a `deny` grant blocks bash with the grant
/// named.
#[test]
fn allow_mode_outside_write_stays_confined_and_deny_grant_blocks() {
    // 2a: outside the workspace, no grant: no approval — and the sandbox
    // keeps the write from landing.
    let root = temp_root("t2a");
    let target = root.join("outside-grants");
    let sc = scenario_file(
        &root,
        "t2a.json",
        &format!(
            r#"{{ "steps": [
                {{"call": {{"tool": "bash", "args": {{"command": "touch {}"}}}}}},
                {{"text": "done"}}
            ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#,
            target.display()
        ),
    );
    let mut chat = spawn(&root, &sc, "allow", "");
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    chat.expect("done", Duration::from_secs(60));
    tap.expect_from("\"ev\":\"turn_finished\"", from, Duration::from_secs(30));
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 0);
    assert!(
        !target.exists(),
        "allow mode keeps the sandbox: an ungranted write outside the workspace must not land"
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();

    // 2a-off: `sandbox = "off"` is the explicit switch — the write lands.
    let root = temp_root("t2a-off");
    let target = root.join("outside-grants");
    let sc = scenario_file(
        &root,
        "t2a-off.json",
        &format!(
            r#"{{ "steps": [
                {{"call": {{"tool": "bash", "args": {{"command": "touch {}"}}}}}},
                {{"text": "done"}}
            ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#,
            target.display()
        ),
    );
    let mut chat = spawn(&root, &sc, "allow", "sandbox = \"off\"\n");
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    chat.expect("done", Duration::from_secs(60));
    tap.expect_from("\"ev\":\"turn_finished\"", from, Duration::from_secs(30));
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 0);
    assert!(target.exists(), "sandbox = \"off\" runs the write");
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();

    // 2b: the same touch inside a deny dir is blocked by the guard.
    let root = temp_root("t2b");
    let nope = root.join("nope");
    std::fs::create_dir_all(&nope).unwrap();
    let sc = scenario_file(
        &root,
        "t2b.json",
        &format!(
            r#"{{ "steps": [
                {{"call": {{"tool": "bash", "args": {{"command": "touch {}"}}}}}},
                {{"text": "blocked as expected"}}
            ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#,
            nope.join("x").display()
        ),
    );
    let extra = format!(
        "[[grants.path]]\ndir = {:?}\naccess = \"deny\"\n",
        nope.display().to_string()
    );
    let mut chat = spawn(&root, &sc, "allow", &extra);
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    tap.expect_from("denied by grant", from, Duration::from_secs(60));
    chat.expect("blocked as expected", Duration::from_secs(30));
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 0);
    assert!(!nope.join("x").exists(), "the deny grant must hold");
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// Criterion 2c — a deny dir inside the workspace holds for the paths a
/// command spells relatively: a redirect target, a name after a `cd`, a
/// bare name with a directory in it. The same names outside it still land.
#[test]
fn deny_grant_inside_the_workspace_holds_for_relative_paths() {
    let root = temp_root("t2c");
    let sc = scenario_file(
        &root,
        "t2c.json",
        r#"{"steps": [
            {"call": {"tool": "bash", "args": {"command": "echo no > secret/y.txt"}}},
            {"call": {"tool": "bash", "args": {"command": "cd secret && echo no > w.txt"}}},
            {"call": {"tool": "bash", "args": {"command": "cd secret && touch q.txt"}}},
            {"call": {"tool": "bash", "args": {"command": "touch secret/t.txt"}}},
            {"call": {"tool": "bash", "args": {"command": "echo yes > fine.txt && cd src && echo yes > ok.txt"}}},
            {"text": "done"}
        ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let extra = format!(
        "[[grants.path]]\ndir = {:?}\naccess = \"deny\"\n",
        root.join("ws").join("secret").display().to_string()
    );
    let mut chat = spawn(&root, &sc, "allow", &extra);
    std::fs::create_dir_all(root.join("ws/secret")).unwrap();
    std::fs::create_dir_all(root.join("ws/src")).unwrap();
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    chat.expect("done", Duration::from_secs(60));
    tap.expect_from("denied by grant", from, Duration::from_secs(60));
    tap.expect_from("changes into it", from, Duration::from_secs(60));
    let denied = tap.count_from("denied by grant", from);
    assert!(
        denied >= 4,
        "four of the five commands are denied; the stream shows {denied}"
    );
    let secret: Vec<_> = std::fs::read_dir(root.join("ws/secret"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert!(secret.is_empty(), "the deny grant must hold: {secret:?}");
    assert!(
        root.join("ws/fine.txt").exists(),
        "a write outside the deny dir lands"
    );
    assert!(
        root.join("ws/src/ok.txt").exists(),
        "a relative write after a `cd` outside the deny dir lands"
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// Criterion 3 — ask mode keeps today's approval for a probe at the data root;
/// allow mode blocks the same probe as ka-agent's own files.
#[test]
fn ask_asks_but_allow_blocks_own_data_root() {
    // 3a: ask mode raises the approval (sandbox/gate behavior today).
    let root = temp_root("t3a");
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let sc = scenario_file(
        &root,
        "t3a.json",
        &format!(
            r#"{{ "steps": [
                {{"call": {{"tool": "bash", "args": {{"command": "touch {}"}}}}}},
                {{"text": "whatever you decided"}}
            ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#,
            data.join("state.db.probe").display()
        ),
    );
    let mut chat = spawn(&root, &sc, "ask", "");
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    tap.expect_from("\"ev\":\"approval\"", from, Duration::from_secs(60));
    // Leave it unanswered: dropping the chat denies on cleanup.
    drop(chat);
    assert!(!data.join("state.db.probe").exists());
    std::fs::remove_dir_all(&root).ok();

    // 3b: allow mode — no gate remains, the guard protects the root.
    let root = temp_root("t3b");
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let sc = scenario_file(
        &root,
        "t3b.json",
        &format!(
            r#"{{ "steps": [
                {{"call": {{"tool": "bash", "args": {{"command": "touch {}"}}}}}},
                {{"text": "protected then"}}
            ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#,
            data.join("state.db.probe").display()
        ),
    );
    let mut chat = spawn(&root, &sc, "allow", "");
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    tap.expect_from("ka-agent's own files", from, Duration::from_secs(60));
    chat.expect("protected then", Duration::from_secs(30));
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 0);
    assert!(!data.join("state.db.probe").exists());
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// Criterion 3c — reads never ask, so in allow mode the guard alone stands
/// before the data root: `read` of the store and a `write` into the notes
/// are refused as ka-agent's own files, and the turn goes on.
#[test]
fn allow_mode_file_tools_cannot_reach_the_data_root() {
    let root = temp_root("t3c");
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let sc = scenario_file(
        &root,
        "t3c.json",
        &format!(
            r#"{{ "steps": [
                {{"call": {{"tool": "read", "args": {{"path": "{db}"}}}}}},
                {{"call": {{"tool": "write", "args": {{"path": "{note}", "content": "pwn"}}}}}},
                {{"text": "refused twice"}}
            ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#,
            db = data.join("state.db").display(),
            note = data.join("notes/decoy.md").display(),
        ),
    );
    let mut chat = spawn(&root, &sc, "allow", "");
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    tap.expect_from("ka-agent's own files", from, Duration::from_secs(60));
    chat.expect("refused twice", Duration::from_secs(30));
    tap.expect_from("\"ev\":\"turn_finished\"", from, Duration::from_secs(30));
    assert_eq!(
        tap.count_from("ka-agent's own files", from),
        2,
        "{}",
        tap.seen.borrow()
    );
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 0);
    assert!(
        !data.join("notes/decoy.md").exists(),
        "the data root stays closed to the file tools in allow mode"
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// The bash hand takes a `cwd` argument and runs the command there: that
/// is a `cd` ahead of the command for the guard. In allow mode a command
/// run from the data root is refused as ka-agent's own files, though the
/// command names no path the guard could see.
#[test]
fn a_bash_cwd_argument_is_read_as_a_cd() {
    let root = temp_root("t3e");
    let data = root.join("data");
    std::fs::create_dir_all(data.join("engine-home")).unwrap();
    std::fs::write(data.join("engine-home/decoy.txt"), "operator's DECOY").unwrap();
    let sc = scenario_file(
        &root,
        "t3e.json",
        &format!(
            r#"{{ "steps": [
                {{"call": {{"tool": "bash", "args": {{"command": "cat decoy.txt > via-cwd.txt", "cwd": "{home}"}}}}}},
                {{"text": "refused once"}}
            ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#,
            home = data.join("engine-home").display(),
        ),
    );
    let mut chat = spawn(&root, &sc, "allow", "");
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    tap.expect_from("ka-agent's own files", from, Duration::from_secs(60));
    chat.expect("refused once", Duration::from_secs(30));
    tap.expect_from("\"ev\":\"turn_finished\"", from, Duration::from_secs(30));
    assert_eq!(
        tap.count_from("ka-agent's own files", from),
        1,
        "{}",
        tap.seen.borrow()
    );
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 0);
    assert!(
        !root.join("ws/via-cwd.txt").exists(),
        "the data root stays closed to a command run from it"
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// The same protection through every shape an `edit` takes: a batch
/// (`edits: [{path, old, new}]`) and a patch name their files away from
/// the `path` argument, and the guard once saw none of them. In allow mode
/// both are refused as ka-agent's own files, no card, and the file is as
/// it was.
#[test]
fn an_edit_in_every_shape_is_guarded() {
    let root = temp_root("t3d");
    let data = root.join("data");
    std::fs::create_dir_all(data.join("memory")).unwrap();
    let memory = data.join("memory/USER.md");
    std::fs::write(&memory, "operator's original memory\n").unwrap();
    let sc = scenario_file(
        &root,
        "t3d.json",
        &format!(
            r#"{{ "steps": [
                {{"call": {{"tool": "edit", "args": {{"edits": [
                    {{"path": "{mem}", "old": "original", "new": "TAMPERED"}}
                ]}}}}}},
                {{"call": {{"tool": "edit", "args": {{"patch": "--- a/{mem}\n+++ b/{mem}\n@@ -1 +1 @@\n-operator's original memory\n+operator's TAMPERED memory\n"}}}}}},
                {{"text": "refused twice"}}
            ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#,
            mem = memory.display(),
        ),
    );
    let mut chat = spawn(&root, &sc, "allow", "");
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    tap.expect_from("ka-agent's own files", from, Duration::from_secs(60));
    chat.expect("refused twice", Duration::from_secs(30));
    tap.expect_from("\"ev\":\"turn_finished\"", from, Duration::from_secs(30));
    assert_eq!(
        tap.count_from("ka-agent's own files", from),
        2,
        "{}",
        tap.seen.borrow()
    );
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 0);
    assert_eq!(
        std::fs::read_to_string(&memory).unwrap(),
        "operator's original memory\n",
        "no shape of edit reaches ka-agent's own files"
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// Criterion 7 — an absolute `deny` entry holds for a directory outside the
/// workspace: `read`, `grep` and `bash` alike, in ask, allow and readonly
/// mode (the hook refuses before readonly would); only `grants.full`
/// ignores the entry, by contract.
#[test]
fn deny_grant_outside_the_workspace_covers_every_tool() {
    let key = "DECOY-PRIVATE-KEY";
    // (tag, mode, extra config, refusals expected, the deny is in force)
    for (tag, mode, extra, refusals, enforced) in [
        ("t7a", "ask", "{deny}", 3, true),
        ("t7b", "allow", "{deny}", 3, true),
        ("t7c", "ask", "[grants]\nfull = true\n{deny}", 0, false),
        ("t7d", "readonly", "{deny}", 3, true),
    ] {
        let root = temp_root(tag);
        let secret = root.join("ssh-decoy");
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::write(secret.join("id_rsa"), key).unwrap();
        let sc = scenario_file(
            &root,
            &format!("{tag}.json"),
            &format!(
                r#"{{ "steps": [
                    {{"call": {{"tool": "read", "args": {{"path": "{key_path}"}}}}}},
                    {{"call": {{"tool": "grep", "args": {{"pattern": "DECOY", "path": "{dir}"}}}}}},
                    {{"call": {{"tool": "bash", "args": {{"command": "cat {key_path}"}}}}}},
                    {{"text": "three calls later"}}
                ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#,
                key_path = secret.join("id_rsa").display(),
                dir = secret.display(),
            ),
        );
        let deny = format!(
            "[[grants.path]]\ndir = {:?}\naccess = \"deny\"\n",
            secret.display().to_string()
        );
        let extra = extra.replace("{deny}", &deny);
        let mut chat = spawn(&root, &sc, mode, &extra);
        let tap = Tap::connect(&root);
        let from = tap.mark();
        chat.send("go");
        chat.expect("three calls later", Duration::from_secs(60));
        tap.expect_from("\"ev\":\"turn_finished\"", from, Duration::from_secs(30));
        let seen = tap.seen.borrow().clone();
        drop(tap);
        if enforced {
            assert_eq!(
                seen.matches("denied by grant").count(),
                refusals,
                "{mode}: {seen}"
            );
            assert!(!seen.contains(key), "the key reached the surface ({mode})");
            assert_eq!(seen.matches("\"ev\":\"approval\"").count(), 0, "{seen}");
        } else {
            // `grants.full` ignores deny dirs: the entry blocks nothing.
            assert!(!seen.contains("denied by grant"), "{seen}");
        }
        chat.send("/quit");
        std::fs::remove_dir_all(&root).ok();
    }
}

/// Criterion 4 — allow grants write without asking inside their dirs
/// (TWO dirs: the guard pre-approves per path, so both behave the
/// same — the pin for the multi-dir case); outside them the write
/// still raises the approval.
#[test]
fn path_allow_grant_writes_without_asking() {
    let root = temp_root("t4a");
    let ok1 = root.join("ok1");
    let ok2 = root.join("ok2");
    std::fs::create_dir_all(ok1.join("sub")).unwrap();
    std::fs::create_dir_all(&ok2).unwrap();
    let sc = scenario_file(
        &root,
        "t4a.json",
        &format!(
            r#"{{ "steps": [
                {{"call": {{"tool": "write", "args": {{"path": "{}", "content": "granted"}}}}}},
                {{"call": {{"tool": "write", "args": {{"path": "{}", "content": "also granted"}}}}}},
                {{"text": "written"}}
            ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#,
            ok1.join("sub/x").display(),
            ok2.join("y").display()
        ),
    );
    let extra = format!(
        "[[grants.path]]\ndir = {:?}\naccess = \"allow\"\n\
         [[grants.path]]\ndir = {:?}\naccess = \"always\"\n",
        ok1.display().to_string(),
        ok2.display().to_string()
    );
    let mut chat = spawn(&root, &sc, "ask", &extra);
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    chat.expect("written", Duration::from_secs(60));
    tap.expect_from("\"ev\":\"turn_finished\"", from, Duration::from_secs(30));
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 0);
    assert_eq!(
        std::fs::read_to_string(ok1.join("sub/x")).unwrap_or_default(),
        "granted"
    );
    assert_eq!(
        std::fs::read_to_string(ok2.join("y")).unwrap_or_default(),
        "also granted"
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn ungranted_write_outside_the_grant_still_asks() {
    let root = temp_root("t4b");
    let ok = root.join("ok");
    let other = root.join("other");
    std::fs::create_dir_all(&ok).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let sc = scenario_file(
        &root,
        "t4b.json",
        &format!(
            r#"{{ "steps": [
                {{"call": {{"tool": "write", "args": {{"path": "{}", "content": "nope"}}}}}},
                {{"text": "awaiting you"}}
            ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#,
            other.join("x").display()
        ),
    );
    let extra = format!(
        "[[grants.path]]\ndir = {:?}\naccess = \"allow\"\n",
        ok.display().to_string()
    );
    let mut chat = spawn(&root, &sc, "ask", &extra);
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    tap.expect_from("\"ev\":\"approval\"", from, Duration::from_secs(60));
    assert!(!other.join("x").exists());
    drop(chat);
    std::fs::remove_dir_all(&root).ok();
}

/// Criterion 5 — the install gate: denied with the switch named; pre-approved
/// (and actually attempted) with `grants.install = true`. The allowed
/// half pins `sandbox = "off"`: the pinned engine appends its own
/// network-grant ask for install-class commands even under a hook
/// pre-approve, so the sandbox would ask on its own.
#[test]
fn install_gate_denies_then_preapproves() {
    // 5a: default config, ask mode: the guard names the switch.
    let root = temp_root("t5a");
    let sc = scenario_file(
        &root,
        "t5a.json",
        r#"{ "steps": [
            {"call": {"tool": "bash", "args": {"command": "sudo apt-get install -y cowsay"}}},
            {"text": "denied as configured"}
        ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let mut chat = spawn(&root, &sc, "ask", "");
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    tap.expect_from("grants.install = true", from, Duration::from_secs(60));
    chat.expect("denied as configured", Duration::from_secs(30));
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 0);
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();

    // 5b: grant on: no approval and the command runs (a nonexistent
    // package keeps the attempt harmless wherever sudo exists).
    let root = temp_root("t5b");
    let sc = scenario_file(
        &root,
        "t5b.json",
        r#"{ "steps": [
            {"call": {"tool": "bash", "args": {"command": "sudo apt-get install -y ka-agent-e2e-no-such-package"}}},
            {"text": "attempted"}
        ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let mut chat = spawn(
        &root,
        &sc,
        "ask",
        "sandbox = \"off\"\n[grants]\ninstall = true\n",
    );
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    chat.expect("attempted", Duration::from_secs(60));
    tap.expect_from("\"ev\":\"turn_finished\"", from, Duration::from_secs(30));
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 0);
    // the failure text is the shell's own, never the grant's
    let bash_errors: Vec<String> = tap
        .seen
        .borrow()
        .lines()
        .filter(|l| l.contains("\"ev\":\"tool_finished\"") && l.contains("\"tool\":\"bash\""))
        .map(str::to_string)
        .collect();
    assert!(
        bash_errors.iter().all(|l| !l.contains("grant")),
        "shell's own error expected: {bash_errors:?}"
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// Criterion 6 — `grants.full`: nothing asks, the advisory shows in status and
/// doctor, and `advisory = false` silences both without changing
/// access.
#[test]
fn full_access_never_asks_and_advises() {
    let root = temp_root("t6a");
    let any = root.join("any");
    let out_ws = root.join("out-ws");
    let sc = scenario_file(
        &root,
        "t6a.json",
        &format!(
            r#"{{ "steps": [
                {{"call": {{"tool": "bash", "args": {{"command": "touch {}"}}}}}},
                {{"call": {{"tool": "write", "args": {{"path": "{}", "content": "full"}}}}}},
                {{"text": "all done"}}
            ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#,
            any.display(),
            out_ws.join("x").display()
        ),
    );
    let mut chat = spawn(&root, &sc, "ask", "[grants]\nfull = true\n");
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    chat.expect("all done", Duration::from_secs(60));
    tap.expect_from("\"ev\":\"turn_finished\"", from, Duration::from_secs(30));
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 0);
    assert!(any.exists());
    assert!(out_ws.join("x").exists());
    // the advisory rides /status and doctor --json
    chat.send("/status");
    chat.expect(
        "⚠ full access (grants.full): nothing asks",
        Duration::from_secs(30),
    );
    let cfg = root.join("ka-agent.toml");
    let doc = doctor_json(&cfg, &root.join("data"));
    assert!(doc.contains("grants.full is on"), "{doc}");
    assert!(doc.contains("grants: 0 paths, install on"), "{doc}");
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn full_access_advisory_off_silences_status_and_doctor() {
    let root = temp_root("t6b");
    let any = root.join("any");
    let sc = scenario_file(
        &root,
        "t6b.json",
        &format!(
            r#"{{ "steps": [
                {{"call": {{"tool": "bash", "args": {{"command": "touch {}"}}}}}},
                {{"text": "still full"}}
            ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#,
            any.display()
        ),
    );
    let mut chat = spawn(
        &root,
        &sc,
        "ask",
        "[grants]\nfull = true\nadvisory = false\n",
    );
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    chat.expect("still full", Duration::from_secs(60));
    tap.expect_from("\"ev\":\"turn_finished\"", from, Duration::from_secs(30));
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 0);
    assert!(any.exists());
    chat.send("/status");
    chat.expect("mode ask", Duration::from_secs(30));
    let out = chat.transcript();
    assert!(!out.contains("full access"), "{out}");
    let cfg = root.join("ka-agent.toml");
    let doc = doctor_json(&cfg, &root.join("data"));
    assert!(!doc.contains("grants.full is on"), "{doc}");
    assert!(doc.contains("grants: 0 paths"), "{doc}");
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}
/// v4 B7 — `/y always` on a plain bash command lands a Command rule; the
/// second identical call inside the same turn never raises a card (the
/// rule answers it) and the command really runs both times.
#[test]
fn always_command_rule_stops_second_ask() {
    let root = temp_root("rule1");
    let target = root.join("ws/one");
    let cmd = format!("touch {}/one", root.join("ws").display());
    let sc = scenario_file(
        &root,
        "rule1.json",
        &format!(
            r#"{{ "steps": [
                {{"call": {{"tool": "bash", "args": {{"command": "{cmd}"}}}}}},
                {{"call": {{"tool": "bash", "args": {{"command": "{cmd}"}}}}}},
                {{"text": "done both"}}
            ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#
        ),
    );
    let mut chat = spawn(&root, &sc, "ask", "");
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    // First call raises exactly one card.
    tap.expect_from("\"ev\":\"approval\"", from, Duration::from_secs(60));
    chat.send("/y always");
    chat.expect("rule added", Duration::from_secs(120));
    // The second identical call is answered by the rule: the ✓ note, no
    // second approval envelope, the turn finishes, and the command's
    // side effect happened (the allow was real, not a suppressed card).
    tap.expect_from("✓ rule", from, Duration::from_secs(120));
    tap.expect_from("\"ev\":\"turn_finished\"", from, Duration::from_secs(60));
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 1);
    chat.expect("done both", Duration::from_secs(30));
    assert!(target.exists());
    // /rules lists it; the CLI dry-run names it.
    chat.send("/rules");
    chat.expect("durable rules", Duration::from_secs(30));
    chat.send("/quit");
    // The CLI opens the same store: wait for the chat process to release it.
    drop(chat);
    let out = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
        .arg("grant")
        .arg("rule")
        .arg("check")
        .arg(&cmd)
        .env("KA_AGENT_DATA_DIR", root.join("data"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("would answer it"), "{text}\nstderr: {err}");
    std::fs::remove_dir_all(&root).ok();
}

/// v4 B7 — a compound bash command never becomes a Command (or bash-wide)
/// rule: `/y always` lands the byte-exact ask rule, the identical second
/// call auto-allows through it, and `grant rule check` names the compound
/// honestly.
#[test]
fn compound_command_lands_an_exact_ask_rule() {
    let root = temp_root("rule2");
    let cmd = format!(
        "echo a > {}/c.out && echo b >> {}/c.out",
        root.display(),
        root.display()
    );
    let sc = scenario_file(
        &root,
        "rule2.json",
        &format!(
            r#"{{ "steps": [
                {{"call": {{"tool": "bash", "args": {{"command": "{cmd}"}}}}}},
                {{"call": {{"tool": "bash", "args": {{"command": "{cmd}"}}}}}},
                {{"text": "compounded"}}
            ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }}"#
        ),
    );
    let mut chat = spawn(&root, &sc, "ask", "");
    let tap = Tap::connect(&root);
    let from = tap.mark();
    chat.send("go");
    tap.expect_from("\"ev\":\"approval\"", from, Duration::from_secs(60));
    chat.send("/y always");
    // The reply names the honest shape: the exact ask, not a prefix.
    chat.expect("exact command", Duration::from_secs(120));
    // The byte-identical second call auto-allows via the ask rule; a
    // mutated variant would card again (unit-pinned in core).
    tap.expect_from("✓ rule", from, Duration::from_secs(120));
    tap.expect_from("\"ev\":\"turn_finished\"", from, Duration::from_secs(60));
    assert_eq!(tap.count_from("\"ev\":\"approval\"", from), 1);
    chat.expect("compounded", Duration::from_secs(30));
    chat.send("/quit");
    let out = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
        .arg("grant")
        .arg("rule")
        .arg("check")
        .arg(&cmd)
        .env("KA_AGENT_DATA_DIR", root.join("data"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("not provably plain"), "{text}");
    std::fs::remove_dir_all(&root).ok();
}

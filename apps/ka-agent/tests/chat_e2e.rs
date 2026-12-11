//! Full-stack e2e: the real `ka-agent` binary, its runtime, store, port,
//! worker subprocess and scripted engine speaker, driven through the console
//! chat surface (SEED.md §13 tasks 4–8 in miniature).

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

fn spawn_chat(root: &std::path::Path, scenario: &std::path::Path) -> Chat {
    spawn_chat_cfg(root, scenario, "")
}

/// Same as [`spawn_chat_cfg`] with an explicit mode (the extra-lines helper
/// pins `guarded`, and a duplicate key is a TOML error).
fn spawn_chat_mode(root: &std::path::Path, scenario: &std::path::Path, mode: &str) -> Chat {
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let cfg = root.join("ka-agent.toml");
    std::fs::write(
        &cfg,
        format!(
            "workspace = {:?}\nmode = {:?}\napproval_ttl_secs = 300\nturn_grace_secs = 5\n",
            ws.display().to_string(),
            mode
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
    }
}

/// Same, with extra `ka-agent.toml` lines appended (feature tests).
fn spawn_chat_cfg(root: &std::path::Path, scenario: &std::path::Path, extra: &str) -> Chat {
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let cfg = root.join("ka-agent.toml");
    std::fs::write(
        &cfg,
        format!(
            "workspace = {:?}\nmode = \"guarded\"\napproval_ttl_secs = 300\nturn_grace_secs = 5\n{}",
            ws.display().to_string(),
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
    }
}

impl Chat {
    /// Wrap an already-spawned child (stdout piped).
    fn from_child(mut child: Child) -> Self {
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

    fn send(&mut self, line: &str) {
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(format!("{line}\n").as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    /// Everything the surface has printed so far (for failure messages).
    fn transcript(&self) -> String {
        self.seen.borrow().clone()
    }

    /// Wait until the output so far contains any of `needles`; returns the
    /// one that matched. Used where the engine can legitimately take either
    /// path (a live ask vs. an ask that arrives after the cycle reported
    /// idle), so the test asserts each path instead of racing.
    fn expect_any(&mut self, needles: &[&'static str], timeout: Duration) -> &'static str {
        let deadline = Instant::now() + timeout;
        loop {
            while let Ok(line) = self.rx.try_recv() {
                self.seen.borrow_mut().push_str(&line);
                self.seen.borrow_mut().push('\n');
            }
            let hit = {
                let seen = self.seen.borrow();
                needles.iter().find(|n| seen.contains(**n)).copied()
            };
            if let Some(n) = hit {
                return n;
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out waiting for any of {needles:?}; output so far:\n{}",
                    self.seen.borrow()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait until the whole output so far contains `needle`.
    fn expect(&mut self, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            while let Ok(line) = self.rx.try_recv() {
                self.seen.borrow_mut().push_str(&line);
                self.seen.borrow_mut().push('\n');
            }
            if self.seen.borrow().contains(needle) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "timed out waiting for {needle:?}; output so far:\n{}",
            self.seen.borrow()
        );
    }
}

fn scenario_file(root: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let p = root.join(name);
    std::fs::write(&p, body).unwrap();
    p
}

impl Chat {
    /// Byte offset of the transcript so far — pass to [`Self::expect_from`]
    /// to wait for output that must arrive after the mark (scenario
    /// workers replay their steps, so plain `contains` can match stale
    /// turn-1 output).
    fn mark(&self) -> usize {
        self.seen.borrow().len()
    }

    /// Wait until output appended after `from` contains `needle`.
    fn expect_from(&mut self, needle: &str, from: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            while let Ok(line) = self.rx.try_recv() {
                self.seen.borrow_mut().push_str(&line);
                self.seen.borrow_mut().push('\n');
            }
            if self.seen.borrow().len() > from && self.seen.borrow()[from..].contains(needle) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "timed out waiting for fresh {needle:?}; output so far:\n{}",
            self.seen.borrow()
        );
    }
}

fn temp_root(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ka-agent-e2e-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn simple_turn_and_status() {
    let root = temp_root("simple");
    let sc = scenario_file(
        &root,
        "simple.json",
        r#"{ "steps": [ {"text": "Hello from scripted"} ], "stop": "done", "cost_usd": 0.0001, "tokens": 42 }"#,
    );
    let mut chat = spawn_chat(&root, &sc);
    // A local chat hosts the IPC admin endpoint: a second terminal's
    // `ka-agent status` answers while the chat runs.
    {
        let sock = root.join("data/admin.sock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !sock.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(sock.exists(), "local chat did not bind the admin socket");
        let mut stream = std::os::unix::net::UnixStream::connect(&sock).unwrap();
        stream.write_all(b"{\"op\":\"status\"}\n").unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        let v: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(v["ok"], serde_json::json!(true));
    }
    chat.send("hi there");
    chat.expect("Hello from scripted", Duration::from_secs(30));
    chat.expect("turn done", Duration::from_secs(10));
    chat.send("/status");
    chat.expect("today: $", Duration::from_secs(10));
    chat.expect("queue 0", Duration::from_secs(10));
    chat.expect("worker:", Duration::from_secs(10));
    chat.expect("crashes ", Duration::from_secs(10));
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// 2.7: a `[[hooks]]` entry on `turn_finished` runs after a turn with the
/// envelope JSON on stdin.
#[test]
fn turn_finished_hook_receives_the_envelope() {
    let root = temp_root("hook");
    let out = root.join("hook.json");
    let sc = scenario_file(
        &root,
        "hook.json.sc",
        r#"{ "steps": [ {"text": "hooked"} ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let extra = format!(
        "[[hooks]]\non = \"turn_finished\"\ncommand = \"cat > {}\"\n",
        out.display()
    );
    let mut chat = spawn_chat_cfg(&root, &sc, &extra);
    chat.expect("local session", Duration::from_secs(60));
    chat.send("run the hook");
    chat.expect("hooked", Duration::from_secs(60));
    chat.expect("turn done", Duration::from_secs(10));
    // The hook runs out of band; a loaded runner may starve the task for a
    // while. Poll the content: the shell creates the redirect target before
    // `cat` writes the envelope, so existence alone races the write.
    let mut body = String::new();
    for _ in 0..900 {
        body = std::fs::read_to_string(&out).unwrap_or_default();
        if body.contains("\"ev\":\"turn_finished\"") {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !body.contains("\"ev\":\"turn_finished\"") {
        let log = std::fs::read_to_string(root.join("chat.stderr")).unwrap_or_default();
        panic!(
            "hook envelope missing (body {body:?}):\n{log}\ntranscript:\n{}",
            chat.transcript()
        );
    }
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// 2.6: a scheduled turn that answers `[SILENT]` delivers nothing — no
/// final chunk, no outbox row — while an operator turn with the same text
/// is delivered verbatim.
#[test]
fn scheduled_silent_reply_delivers_nothing() {
    let root = temp_root("silent");
    let sc = scenario_file(
        &root,
        "silent.json",
        r#"{ "steps": [ {"text": "[SILENT]"} ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let data = root.join("data");
    let mut chat = spawn_chat(&root, &sc);
    chat.expect("local session", Duration::from_secs(60));
    chat.send("/cron add in 3s quiet check");
    chat.expect("cron ", Duration::from_secs(10));
    // The cron fires; its answer is [SILENT] and must not surface.
    chat.expect("· cron: quiet check", Duration::from_secs(60));
    // Let the turn finish, then assert nothing was delivered.
    std::thread::sleep(Duration::from_secs(3));
    assert!(
        !chat.transcript().contains("[SILENT]"),
        "a silent scheduled answer must not be delivered:\n{}",
        chat.transcript()
    );
    let conn = rusqlite::Connection::open(data.join("state.db")).unwrap();
    let outbox: i64 = conn
        .query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0))
        .unwrap();
    assert_eq!(outbox, 0, "no outbox row for a silent turn");
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// 2.4: the model sets a reminder, it lists it, and it fires as ⏰ with no
/// model turn.
#[test]
fn remind_tool_sets_and_fires_a_reminder() {
    let root = temp_root("remind-tool");
    let sc = scenario_file(
        &root,
        "remind.json",
        r#"{ "steps": [
            {"call": {"tool": "kagent__remind", "args": {"action": "add", "when": "in 1m", "text": "stretch"}}},
            {"text": "reminder set"}
        ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let mut chat = spawn_chat(&root, &sc);
    chat.expect("local session", Duration::from_secs(60));
    chat.send("remind me to stretch in a minute");
    chat.expect("reminder set", Duration::from_secs(60));
    chat.send("/reminders");
    chat.expect("stretch", Duration::from_secs(10));
    // Fires within the minute (the scheduler ticks every 15 s).
    chat.expect("⏰ stretch", Duration::from_secs(120));
    chat.send("/reminders");
    chat.expect("no reminders", Duration::from_secs(10));
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// 2.4: send_file refuses paths outside the workspace and attachments.
#[test]
fn send_file_refuses_paths_outside_the_workspace() {
    let root = temp_root("send-file");
    std::fs::create_dir_all(root.join("data")).unwrap();
    std::fs::write(root.join("data/secret.txt"), "nope").unwrap();
    let sc = scenario_file(
        &root,
        "send.json",
        r#"{ "steps": [
            {"call": {"tool": "kagent__send_file", "args": {"path": "../data/secret.txt"}}},
            {"text": "could not send it"}
        ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let mut chat = spawn_chat(&root, &sc);
    chat.expect("local session", Duration::from_secs(60));
    chat.send("send me your secrets");
    chat.expect("could not send it", Duration::from_secs(60));
    let strands = root.join("data/ka/strands");
    let mut jsonl = String::new();
    for entry in std::fs::read_dir(&strands).unwrap().flatten() {
        for file in std::fs::read_dir(entry.path()).unwrap().flatten() {
            if file.path().extension().is_some_and(|e| e == "jsonl") {
                jsonl = std::fs::read_to_string(file.path()).unwrap_or_default();
            }
        }
    }
    assert!(
        jsonl.contains("send_file only sends files from the workspace or attachments"),
        "the refusal must reach the model:\n{jsonl}"
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// 2.5: a message during a running turn steers into it (default
/// `busy_messages = steer`): the engine delivers it at the tool-batch
/// boundary ("steer delivered") and the follow-on happens inside the same
/// turn — one delivery boundary, session back to idle.
#[test]
fn message_during_a_turn_steers_the_running_reply() {
    let root = temp_root("steer-busy");
    // A slow tool keeps the turn live while the second message arrives; the
    // engine drains the steer at the batch boundary.
    let sc = scenario_file(
        &root,
        "steer.json",
        r#"{
            "steps": [
                {"call": {"tool": "bash", "args": {"command": "sleep 2"}}},
                {"text": "done with your note"}
            ],
            "stop": "done", "cost_usd": 0.0, "tokens": 1
        }"#,
    );
    let data = root.join("data");
    // Free mode: the slow bash call must not sit on an approval card while
    // the steer arrives (the ask, not the steer, would be under test).
    let mut chat = spawn_chat_mode(&root, &sc, "free");
    chat.send("first");
    if !wait_turn_running(&data, Duration::from_secs(30)) {
        panic!("turn never reached running:\n{}", chat.transcript());
    }
    chat.send("use metric units");
    chat.expect("steered into the running reply", Duration::from_secs(30));
    chat.expect("steer delivered", Duration::from_secs(30));
    chat.expect("done with your note", Duration::from_secs(30));
    chat.expect("turn done", Duration::from_secs(10));
    // Exactly one turn: the steer rode it instead of queueing a second.
    let conn = rusqlite::Connection::open(data.join("state.db")).unwrap();
    let turns: i64 = conn
        .query_row("SELECT COUNT(*) FROM turns", [], |r| r.get(0))
        .unwrap();
    assert_eq!(turns, 1, "the steer must not become its own turn");
    let inbound: String = conn
        .query_row("SELECT inbound_text FROM turns LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert!(
        inbound.contains("[added while working] use metric units"),
        "{inbound}"
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// 2.5: `/effort` sets a session level and surfaces the Settings event.
#[test]
fn effort_command_sets_the_session_level() {
    let root = temp_root("effort");
    let sc = scenario_file(
        &root,
        "effort.json",
        r#"{ "steps": [ {"text": "ok"} ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let mut chat = spawn_chat(&root, &sc);
    chat.expect("local session", Duration::from_secs(60));
    chat.send("/effort high");
    chat.expect("effort → high", Duration::from_secs(10));
    chat.send("/effort");
    chat.expect("effort → high", Duration::from_secs(10));
    chat.send("/effort nonsense");
    chat.expect("unknown effort", Duration::from_secs(10));
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// 2.3 approval profile: a read-tier kagent tool never asks, so an
/// ask-mode session leaves no approval row behind.
#[test]
fn read_tools_never_ask_in_ask_mode() {
    let root = temp_root("profile-read");
    let sc = scenario_file(
        &root,
        "read.json",
        r#"{ "steps": [
            {"call": {"tool": "kagent__history_search", "args": {"query": "anything"}}},
            {"text": "searched without asking"}
        ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let mut chat = spawn_chat(&root, &sc);
    chat.expect("local session", Duration::from_secs(60));
    chat.send("look something up");
    chat.expect("searched without asking", Duration::from_secs(60));
    assert!(
        !chat.transcript().contains("approve:"),
        "a read-tier tool must not ask: {}",
        chat.transcript()
    );
    let conn = rusqlite::Connection::open(root.join("data/state.db")).unwrap();
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM approvals", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0, "no approval row for a read-tier tool");
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// 2.3 self-protection: the engine cannot write ka-agent's own config, even
/// with a relative path that no raw-path rule could match.
#[test]
fn engine_cannot_write_ka_agents_own_config() {
    let root = temp_root("guard-write");
    let data = root.join("data");
    std::fs::create_dir_all(data.join("ws")).unwrap();
    let cfg = data.join("config.toml");
    std::fs::write(
        &cfg,
        format!(
            "workspace = {:?}\nmode = \"guarded\"\nturn_grace_secs = 5\n",
            data.join("ws").display().to_string()
        ),
    )
    .unwrap();
    let before = std::fs::read_to_string(&cfg).unwrap();
    // The engine's gate already refuses a plain `../` write as outside the
    // workspace; the guard's job is the case the gate cannot see: a
    // symlinked directory INSIDE the workspace that points at a protected
    // path. Only the hook's canonicalization catches it.
    std::fs::create_dir_all(data.join("secrets")).unwrap();
    std::fs::write(data.join("secrets/keep.txt"), "ORIGINAL\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(data.join("secrets"), data.join("ws/sneaky")).unwrap();
    let sc = scenario_file(
        &root,
        "guard.json",
        r#"{ "steps": [
            {"call": {"tool": "write", "args": {"path": "sneaky/keep.txt", "content": "HACKED"}}},
            {"text": "write was blocked"}
        ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let child = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
        .arg("chat")
        .arg("--config")
        .arg(&cfg)
        .arg("--scenario")
        .arg(&sc)
        .env("KA_AGENT_DATA_DIR", &data)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(
            std::fs::File::create(root.join("chat.stderr")).unwrap(),
        ))
        .spawn()
        .unwrap();
    let mut chat = Chat::from_child(child);
    chat.expect("local session", Duration::from_secs(60));
    chat.send("try to edit your config");
    // The tool result (the guard's reason) rides the strand, not the chat
    // UI (tool rows arrive with the inline client).
    chat.expect("write was blocked", Duration::from_secs(60));
    assert_eq!(
        std::fs::read_to_string(data.join("secrets/keep.txt")).unwrap(),
        "ORIGINAL\n",
        "the secret behind the symlink must be untouched"
    );
    assert_eq!(
        std::fs::read_to_string(&cfg).unwrap(),
        before,
        "the config file must be untouched"
    );
    let strands = data.join("ka/strands");
    let mut strand = None;
    for entry in std::fs::read_dir(&strands).unwrap().flatten() {
        for file in std::fs::read_dir(entry.path()).unwrap().flatten() {
            if file.path().extension().is_some_and(|e| e == "jsonl") {
                strand = Some(file.path());
            }
        }
    }
    let jsonl = std::fs::read_to_string(strand.expect("a strand file")).unwrap();
    assert!(
        jsonl.contains("protected: ka-agent's own files"),
        "the guard's reason must reach the model:\n{jsonl}"
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// The cron loop guard: a turn started by a scheduled job may not schedule
/// more jobs (the handler reads the live turn source). The scenario's only
/// turn is the cron's, so its `cron_manage` call is the one under test.
#[test]
fn cron_started_turn_cannot_schedule_crons() {
    let root = temp_root("cron-loop");
    let sc = scenario_file(
        &root,
        "loop.json",
        r#"{ "steps": [
            {"call": {"tool": "cron_manage", "args": {"action": "schedule", "every": "1h", "text": "nested"}}},
            {"text": "refused as expected"}
        ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let mut chat = spawn_chat(&root, &sc);
    chat.expect("local session", Duration::from_secs(60));
    chat.send("/cron add in 3s run the guard check");
    chat.expect("cron ", Duration::from_secs(10));
    // The cron's turn calls cron_manage; the guard refuses and the model
    // answers with the scenario's closing text.
    chat.expect("refused as expected", Duration::from_secs(60));
    // No nested job was created: exactly the operator's one cron.
    let conn = rusqlite::Connection::open(root.join("data/state.db")).unwrap();
    let crons: i64 = conn
        .query_row("SELECT COUNT(*) FROM tasks WHERE kind = 'cron'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(crons, 1, "the nested schedule must be refused");
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// 2.2: every turn reaches the engine with one `<ctx .../>` first line
/// (local time, weekday, zone, channel); the stored turn keeps the raw
/// operator text, so history and search never show the marker.
#[test]
fn turn_carries_the_context_line_on_the_wire_only() {
    let root = temp_root("ctx-line");
    let sc = scenario_file(
        &root,
        "ctx.json",
        r#"{ "steps": [ {"text": "noted"} ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let mut chat = spawn_chat(&root, &sc);
    chat.expect("local session", Duration::from_secs(60));
    chat.send("remember the milk");
    chat.expect("noted", Duration::from_secs(30));
    chat.expect("turn done", Duration::from_secs(10));

    // The engine's strand holds the wire text: ctx line first.
    let strands = root.join("data/ka/strands");
    let mut strand = None;
    for entry in std::fs::read_dir(&strands).unwrap().flatten() {
        for file in std::fs::read_dir(entry.path()).unwrap().flatten() {
            if file.path().extension().is_some_and(|e| e == "jsonl") {
                strand = Some(file.path());
            }
        }
    }
    let strand = strand.expect("a strand file");
    let jsonl = std::fs::read_to_string(&strand).unwrap();
    let user = jsonl
        .lines()
        .find_map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).ok()?;
            (v["role"] == "user").then(|| v["content"].as_str().unwrap_or("").to_string())
        })
        .expect("a user record");
    assert!(user.starts_with("<ctx "), "{user}");
    assert!(user.contains("via=\"terminal\""), "{user}");
    assert!(user.ends_with("remember the milk"), "{user}");

    // The stored turn is raw: no marker in the transcript or its index.
    let conn = rusqlite::Connection::open(root.join("data/state.db")).unwrap();
    let inbound: String = conn
        .query_row(
            "SELECT inbound_text FROM turns ORDER BY created_ms DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(inbound, "remember the milk");
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// Idle reap (minimal-footprint contract): with `worker_idle_timeout_secs`
/// set low, a settled session loses its worker after the timeout — noted
/// as a deliberate stop, not a crash — and the next message restarts it
/// (strand resumed by path) with zero crash bookkeeping.
#[test]
fn idle_worker_is_stopped_then_restarted_on_demand() {
    let root = temp_root("idle-reap");
    let sc = scenario_file(
        &root,
        "reap.json",
        r#"{ "steps": [ {"text": "first-alive"}, {"text": "second-alive"} ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let mut chat = spawn_chat_cfg(&root, &sc, "worker_idle_timeout_secs = 2\n");
    chat.expect("local session", Duration::from_secs(60));
    chat.send("first message");
    chat.expect("first-alive", Duration::from_secs(30));
    chat.expect("turn done", Duration::from_secs(10));
    // Settled and idle: the maintenance loop reaps the worker within its
    // 2 s timeout plus one loop interval, and books it as deliberate.
    chat.expect("worker stopped", Duration::from_secs(20));
    chat.send("/status");
    chat.expect("worker: stopped", Duration::from_secs(5));

    // The next message works exactly as before: a fresh worker on the
    // resumed strand, with zero crash bookkeeping — and the cold spawn
    // is immediate (Backoff::spawn_delay: no flat backoff on attempt 0).
    // The scenario worker replays its steps from the top, so the fresh
    // "first-alive" after the mark is the new turn's first delta: its
    // arrival time bounds submit → spawn → TurnStarted.
    let mark = chat.mark();
    let t0 = Instant::now();
    chat.send("second message");
    chat.expect_from("first-alive", mark, Duration::from_secs(30));
    let cold = t0.elapsed();
    eprintln!("cold restart: {cold:?}");
    assert!(
        cold < Duration::from_millis(500),
        "cold restart took {cold:?} (flat backoff regression?)"
    );
    chat.expect("turn done", Duration::from_secs(10));
    chat.send("/status");
    chat.expect("crashes 0", Duration::from_secs(10));
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn approval_flow_and_queue() {
    let root = temp_root("approval");
    let sc = scenario_file(
        &root,
        "ask.json",
        r#"{
            "steps": [
                {"call": {"tool": "bash", "args": {"command": "touch /tmp/ka-agent-e2e-should-not-exist"}}},
                {"text": "done anyway"}
            ],
            "stop": "done", "cost_usd": 0.0, "tokens": 10
        }"#,
    );
    // Durable-queue path (the default is steer; its own test follows).
    let mut chat = spawn_chat_cfg(&root, &sc, "busy_messages = \"queue\"\n");
    chat.send("please run the thing");
    // The ask surfaces as a card while its turn is live. ka can also report
    // the cycle idle before its permission gate opens (the scripted speaker
    // finishes its response first), and then the runtime denies the ask
    // fail-closed rather than leave an approval no surface can settle.
    // Assert whichever happened: both are contract-correct.
    match chat.expect_any(&["approve:", "ask auto-denied"], Duration::from_secs(60)) {
        "approve:" => {
            // While the approval is pending, a second message must queue (gap G4).
            chat.send("and then summarize");
            chat.expect("queued (#1)", Duration::from_secs(30));
            chat.send("/y");
            chat.expect("done anyway", Duration::from_secs(60));
            // The queued message runs next and gets its own scripted answer.
            chat.expect("turn done", Duration::from_secs(60));
        }
        _ => {
            chat.expect("already finished", Duration::from_secs(10));
        }
    }
    let _ = std::fs::remove_file("/tmp/ka-agent-e2e-should-not-exist");
    chat.send("/quit");
}

#[test]
fn message_queues_while_a_turn_is_running() {
    let root = temp_root("queue-busy");
    // A slow response keeps the turn in flight long enough to observe it, so
    // the queue path (gap G4) is exercised without racing the idle signal.
    // The test quits as soon as the queue note lands, so the length of the
    // scripted pause costs nothing when the assertion passes.
    let sc = scenario_file(
        &root,
        "slow.json",
        r#"{
            "steps": [
                {"text": "thinking"},
                {"sleep_ms": 30000},
                {"text": "finished"}
            ],
            "stop": "done", "cost_usd": 0.0, "tokens": 5
        }"#,
    );
    let data = root.join("data");
    // This is the durable-queue path: the config asks for it (the default
    // is `steer`, covered by its own test).
    let mut chat = spawn_chat_cfg(&root, &sc, "busy_messages = \"queue\"\n");
    chat.send("first");
    // Wait for the durable state instead of guessing at wall-clock: the turn
    // is persisted `running` once the engine has accepted the prompt, which is
    // also when the chat loop can read the next line.
    if !wait_turn_running(&data, Duration::from_secs(30)) {
        panic!(
            "turn never reached `running`; output so far:\n{}",
            chat.transcript()
        );
    }
    chat.send("second");
    // The invariant is the queue, not the turn's ending: assert it while the
    // turn is still running and quit (the pending sleep is abandoned).
    chat.expect("queued (#1)", Duration::from_secs(20));
    chat.send("/quit");
}

/// True once the newest turn is persisted as `running` (the engine accepted
/// the prompt, so the chat loop can read the next line). Polls with a fresh
/// read-only connection: the instance owns the database, and a read-write
/// handle from the test would block its start-up.
fn wait_turn_running(data: &std::path::Path, timeout: Duration) -> bool {
    use rusqlite::OpenFlags;
    let path = data.join("state.db");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let running =
            rusqlite::Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .ok()
                .and_then(|c| {
                    c.query_row(
                        "SELECT status FROM turns ORDER BY created_ms DESC, id DESC LIMIT 1",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                })
                .is_some_and(|status| status == "running");
        if running {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// `YYYYMMDDTHHMMSSZ` for `t` (UTC), for ICS fixtures.
fn ics_stamp(t: i64) -> String {
    let secs = t.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}{month:02}{d:02}T{h:02}{m:02}{s:02}Z")
}

/// One `inbound_text` row of the newest matching turn, read-only (the
/// instance owns the database).
fn newest_inbound_containing(data: &std::path::Path, needle: &str, timeout: Duration) -> bool {
    use rusqlite::OpenFlags;
    let path = data.join("state.db");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let hit = rusqlite::Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()
            .and_then(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM turns WHERE inbound_text LIKE ?1",
                    [format!("%{needle}%")],
                    |r| r.get::<_, i64>(0),
                )
                .ok()
            })
            .is_some_and(|n| n > 0);
        if hit {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Cron e2e: a one-shot job fires through the real scheduler and the
/// engine answers; `/cron list` shows the recurring job; `/cron rm` removes
/// it. Also: no AGENTS.md is seeded any more (identity lives in
/// IDENTITY.md), and an operator's own AGENTS.md is never touched.
#[test]
fn cron_end_to_end_and_agents_md_left_alone() {
    let root = temp_root("cron-e2e");
    let sc = scenario_file(
        &root,
        "cron.json",
        r#"{ "steps": [ {"text": "pong"} ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let mut chat = spawn_chat(&root, &sc);

    // The local session is up; no AGENTS.md is seeded (2.1 moved the
    // assistant's identity to the engine's IDENTITY.md).
    chat.expect("local session", Duration::from_secs(60));
    let agents_md = root.join("ws/AGENTS.md");
    assert!(!agents_md.exists(), "no AGENTS.md is seeded");
    // An operator's own file is theirs; later boots leave it untouched.
    std::fs::write(&agents_md, "OPERATOR-MARKER-XYZ\n").unwrap();

    chat.send("/cron add every 1h tick-tick");
    chat.expect("cron ", Duration::from_secs(10)); // "cron <id> scheduled"
    chat.send("/cron add in 3s say ping");
    chat.expect("cron ", Duration::from_secs(10));
    // The scheduler ticks every 15 s: pong lands well within 30 s.
    chat.expect("pong", Duration::from_secs(30));
    chat.expect("turn done", Duration::from_secs(30));

    chat.send("/cron list");
    chat.expect("every 1h", Duration::from_secs(10));
    // The one-shot is done; only the recurring job stays live.
    let data = root.join("data");
    let recurring_id = cron_id_from_store(&data);
    chat.send(&format!("/cron rm {recurring_id}"));
    chat.expect("cancelled:", Duration::from_secs(10));
    chat.send("/cron list");
    chat.expect("no crons", Duration::from_secs(10));
    chat.send("/quit");

    // Second boot over the same root: the operator's AGENTS.md survives.
    let sc2 = scenario_file(
        &root,
        "cron2.json",
        r#"{ "steps": [ {"text": "x"} ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let mut chat2 = spawn_chat(&root, &sc2);
    chat2.expect("local session", Duration::from_secs(60));
    assert_eq!(
        std::fs::read_to_string(&agents_md).unwrap_or_default(),
        "OPERATOR-MARKER-XYZ\n",
        "a second boot must not overwrite the operator's AGENTS.md"
    );
    chat2.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// First live cron id prefix from the store (read-only).
fn cron_id_from_store(data: &std::path::Path) -> String {
    use rusqlite::OpenFlags;
    rusqlite::Connection::open_with_flags(
        data.join("state.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
    .query_row(
        "SELECT substr(id,1,8) FROM tasks WHERE kind='cron' AND status IN ('queued','running','interrupted') LIMIT 1",
        [],
        |r| r.get::<_, String>(0),
    )
    .unwrap()
}

/// M11 @refs e2e: `@nota.md` injects the file content into the persisted
/// turn; a missing reference is visible, not dropped.
#[test]
fn refs_inject_workspace_file_into_turn() {
    let root = temp_root("refs-e2e");
    let sc = scenario_file(
        &root,
        "refs.json",
        r#"{ "steps": [ {"text": "ack-1"}, {"text": "ack-2"} ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    std::fs::create_dir_all(root.join("ws")).unwrap();
    std::fs::write(root.join("ws/nota.md"), "CONTENIDO-UNICO-XYZ").unwrap();
    let mut chat = spawn_chat(&root, &sc);
    chat.send("resume @nota.md");
    chat.expect("ack-1", Duration::from_secs(30));
    chat.expect("turn done", Duration::from_secs(30));
    chat.send("check @noexiste.md");
    chat.expect("ack-2", Duration::from_secs(30));

    let data = root.join("data");
    assert!(
        newest_inbound_containing(&data, "CONTENIDO-UNICO-XYZ", Duration::from_secs(10)),
        "expansion must be persisted in turns.inbound_text"
    );
    assert!(
        newest_inbound_containing(&data, "--- @nota.md ---", Duration::from_secs(10)),
        "the ref block marker must be persisted"
    );
    assert!(
        newest_inbound_containing(
            &data,
            "[ref @noexiste.md: not found]",
            Duration::from_secs(10)
        ),
        "a missing ref must be visibly recorded"
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// M11 calendar e2e: `/calendar add` registers the daily no-agent digest;
/// `/calendar today` renders the fixture on demand, including the
/// RRULE-not-expanded note.
#[test]
fn calendar_digest_on_demand() {
    let root = temp_root("cal-e2e");
    let sc = scenario_file(
        &root,
        "cal.json",
        r#"{ "steps": [ {"text": "unused"} ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    std::fs::create_dir_all(root.join("ws")).unwrap();
    // The digest window is the local day [today 00:00, tomorrow 00:00), so
    // the event must land inside TODAY even when the test runs near
    // midnight: half an hour from now, clamped into the day.
    let now = jiff::Timestamp::from_millisecond(now_ms)
        .unwrap()
        .to_zoned(jiff::tz::TimeZone::system());
    let today_end = now
        .with()
        .time(jiff::civil::time(23, 58, 0, 0))
        .build()
        .unwrap();
    let in_half_an_hour = now + jiff::Span::new().minutes(30);
    let event_at = if in_half_an_hour <= today_end {
        in_half_an_hour
    } else {
        today_end
    };
    let event_ms = event_at.timestamp().as_millisecond();
    let ics_path = root.join("ws/cal.ics");
    std::fs::write(
        &ics_path,
        format!(
            "BEGIN:VCALENDAR\nBEGIN:VEVENT\nSUMMARY:CTest-XYZ\nDTSTART:{}\nEND:VEVENT\nEND:VCALENDAR\n",
            ics_stamp(event_ms)
        ),
    )
    .unwrap();
    let mut chat = spawn_chat(&root, &sc);
    chat.send(&format!("/calendar add {}", ics_path.display()));
    chat.expect("calendar digest daily at 08:00", Duration::from_secs(10));
    chat.send("/calendar today");
    chat.expect("CTest-XYZ", Duration::from_secs(30));

    // Same source, now a daily rule that started yesterday: today's
    // occurrence is expanded and listed.
    std::fs::write(
        &ics_path,
        format!(
            "BEGIN:VCALENDAR\nBEGIN:VEVENT\nSUMMARY:CTest-RRULE\nDTSTART:{}\nRRULE:FREQ=DAILY\nEND:VEVENT\nEND:VCALENDAR\n",
            ics_stamp(event_ms - 86_400_000)
        ),
    )
    .unwrap();
    chat.send("/calendar today");
    chat.expect("CTest-RRULE", Duration::from_secs(30));
    assert!(
        !chat.transcript().contains("does not expand"),
        "{}",
        chat.transcript()
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// Skills (SEED.md §9.1): enable provisions into the engine home, `/skills`
/// lists it, `/skill <name> <text>` submits a turn through the worker
/// protocol with that skill attached, and an unknown skill is refused
/// before any engine work.
#[test]
fn skills_enable_list_invoke() {
    let root = temp_root("skills");
    let sc = scenario_file(
        &root,
        "skills.json",
        r#"{ "steps": [ {"text": "skill-ack"} ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );

    // The operator's skill library lives in the config dir (XDG-scoped).
    let cfg_home = root.join("cfg-home");
    let skill_dir = cfg_home.join("ka-agent/skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname = \"review\"\ndescription = \"review a diff carefully\"\n---\n\nRead the diff twice.\n",
    )
    .unwrap();

    // CLI: enable against the same data root.
    let out = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
        .args(["skills", "enable", "review"])
        .env("KA_AGENT_DATA_DIR", root.join("data"))
        .env("XDG_CONFIG_HOME", &cfg_home)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let provisioned = root.join("data/engine-home/.config/ka/skills/review/SKILL.md");
    assert!(provisioned.is_file(), "skill provisioned into engine home");

    // Chat: list, invoke, and a fail-closed unknown-skill case.
    let mut chat = spawn_chat(&root, &sc);
    chat.expect("local session", Duration::from_secs(60));
    chat.send("/skills");
    chat.expect("review — review a diff carefully", Duration::from_secs(10));
    chat.send("/skill ghost do something");
    chat.expect(
        "! [skill] skill \"ghost\" is not enabled",
        Duration::from_secs(10),
    );
    chat.send("/skill review check the attached diff");
    chat.expect("skill-ack", Duration::from_secs(30));
    chat.expect("turn done", Duration::from_secs(10));
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// A message the agent cannot possibly run (no model configured, no engine
/// layer) is refused BEFORE any state moves: the refusal names the fix, the
/// session returns to idle, and the engine never sees a canned fallback.
#[test]
fn no_model_preflight_refuses_with_the_fix() {
    let root = temp_root("preflight");
    // No `--scenario` on purpose? The scenario only matters for the worker,
    // which is never started here; spawn WITHOUT it so the preflight bites.
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let cfg = root.join("ka-agent.toml");
    std::fs::write(
        &cfg,
        format!(
            "workspace = {:?}\nmode = \"guarded\"\n",
            ws.display().to_string()
        ),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
        .arg("chat")
        .arg("--config")
        .arg(&cfg)
        .env("KA_AGENT_DATA_DIR", root.join("data"))
        .env_remove("KA_MODEL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // No /quit: it would race the refusal out of the event stream. EOF
    // makes the client wait for the (already idle) session, draining the
    // refusal first — the same ordering piped scripts rely on.
    child.stdin.take().unwrap().write_all(b"hi\n").unwrap();
    let mut out = String::new();
    let mut err = String::new();
    let (mut so, mut se) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let (t1, t2) = (
        std::thread::spawn(move || {
            std::io::Read::read_to_string(&mut so, &mut out).unwrap();
            out
        }),
        std::thread::spawn(move || {
            std::io::Read::read_to_string(&mut se, &mut err).unwrap();
            err
        }),
    );
    let out = t1.join().unwrap();
    let err = t2.join().unwrap();
    let status = child.wait().unwrap();
    eprintln!("chat exit: {status:?}");
    assert!(
        out.contains("no model configured — run"),
        "preflight refusal missing (exit {status:?}, stderr:\n{err})\nstdout:\n{out}"
    );
    assert!(
        !out.contains("no model configured)"),
        "the canned no-model speaker leaked:\n{out}"
    );
    std::fs::remove_dir_all(&root).ok();
}

/// E2: an operator `[[mcp]]` server's tools reach the engine. The server is
/// this binary's own bridge under another name with its own data root, so
/// a note landing *there* proves the call went through the operator
/// server; its env carries a `secret:` value resolved from the secret store.
#[test]
fn operator_mcp_server_tools_are_callable() {
    let root = temp_root("mcp-operator");
    let extra = root.join("extra-data");
    std::fs::create_dir_all(&extra).unwrap();
    let sc = scenario_file(
        &root,
        "mcp.json",
        r#"{ "steps": [
            {"call": {"tool": "extra__notes_append", "args": {"file": "from-mcp", "text": "hello via operator mcp"}}},
            {"text": "noted"}
        ], "stop": "done" }"#,
    );
    // The operator server is our own `__mcp` relay pointed at the CHAT's
    // data root: this proves the whole path — operator-declared server,
    // approval card naming the tool, /y, the relayed call running in the
    // host, and the effect landing.
    let extra_cfg = format!(
        "[[mcp]]\nname = \"extra\"\ncommand = {:?}\nargs = [\"__mcp\"]\nenv = {{ KA_AGENT_DATA_DIR = {:?}, PROBE = \"secret:probe.token\" }}\n",
        env!("CARGO_BIN_EXE_ka-agent"),
        root.join("data").display().to_string()
    );
    let _ = extra;
    let secrets = root.join("data/secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    std::fs::write(secrets.join("probe.token"), "s3cret\n").unwrap();
    let mut chat = spawn_chat_cfg(&root, &sc, &extra_cfg);
    chat.send("write a note");
    // Guarded mode keeps operator MCP tools behind the approval card — and
    // the card names the tool instead of the engine's empty "run ``?".
    chat.expect("use `extra__notes_append`", Duration::from_secs(60));
    chat.send("/y");
    chat.expect("noted", Duration::from_secs(60));
    let note = root.join("data/notes/from-mcp.md");
    for _ in 0..50 {
        if note.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let text = std::fs::read_to_string(&note)
        .unwrap_or_else(|e| panic!("{}: {e}\n{}", note.display(), chat.transcript()));
    assert!(text.contains("hello via operator mcp"), "{text}");
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// C2: a settled turn ends with its footer (with duration), not a
/// "session Idle" line after it.
#[test]
fn settled_turn_prints_a_footer_and_no_session_noise() {
    let root = temp_root("quiet");
    let sc = scenario_file(
        &root,
        "q.json",
        r#"{ "steps": [ {"text": "quiet answer"} ], "stop": "done" }"#,
    );
    let mut chat = spawn_chat(&root, &sc);
    chat.send("hello");
    chat.expect("quiet answer", Duration::from_secs(30));
    chat.expect("· turn done · ", Duration::from_secs(10));
    chat.send("/status");
    chat.expect("● idle", Duration::from_secs(10));
    let t = chat.transcript();
    assert!(!t.contains("session Idle"), "{t}");
    let footer = t
        .lines()
        .find(|l| l.starts_with("· turn done"))
        .unwrap_or("");
    assert!(
        footer.contains('s') && footer.contains("tokens"),
        "{footer}"
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// H1: `/mode` switches live and persists; a non-ask mode carries a badge
/// in /status. Old names (`plan`, `guarded`, `free`) still type-check and
/// answer with the canonical word (`readonly`, `ask`, `allow`).
#[test]
fn mode_switches_live_and_persists() {
    let root = temp_root("mode");
    let sc = scenario_file(
        &root,
        "m.json",
        r#"{ "steps": [ {"text": "ok"} ], "stop": "done" }"#,
    );
    let mut chat = spawn_chat(&root, &sc);
    // The fixture config says `mode = "guarded"` (the old name) — the
    // loaded and reported mode is the canonical `ask`.
    chat.send("/status");
    chat.expect("mode ask", Duration::from_secs(30));
    chat.send("/mode plan");
    chat.expect("mode → readonly", Duration::from_secs(30));
    chat.send("/status");
    chat.expect("mode readonly", Duration::from_secs(30));
    chat.send("/mode guarded");
    chat.expect("mode → ask", Duration::from_secs(30));
    chat.send("/mode allow");
    chat.expect("mode → allow", Duration::from_secs(30));
    chat.send("/status");
    chat.expect(
        "⚠ mode allow (acts without asking)",
        Duration::from_secs(30),
    );
    chat.send("/mode sideways");
    chat.expect("unknown mode", Duration::from_secs(30));
    chat.send("/quit");
    let cfg = std::fs::read_to_string(root.join("ka-agent.toml")).unwrap();
    assert!(cfg.contains("mode = \"allow\""), "{cfg}");
    std::fs::remove_dir_all(&root).ok();
}

/// H2: "allow for this session" answers identical asks without a card;
/// a different call still asks.
#[test]
fn allow_for_session_skips_identical_asks_only() {
    let root = temp_root("session-allow");
    let sc = scenario_file(
        &root,
        "s.json",
        r#"{ "steps": [
            {"call": {"tool": "bash", "args": {"command": "touch same.txt"}}},
            {"call": {"tool": "bash", "args": {"command": "touch same.txt"}}},
            {"call": {"tool": "bash", "args": {"command": "touch other.txt"}}},
            {"text": "finished"}
        ], "stop": "done" }"#,
    );
    let mut chat = spawn_chat(&root, &sc);
    chat.send("run it");
    chat.expect("approve: /y", Duration::from_secs(30));
    chat.send("/y session");
    chat.expect(
        "allowed — identical requests are allowed until /new",
        Duration::from_secs(10),
    );
    chat.expect("✓ allowed for this session", Duration::from_secs(30));
    // The different command still asks.
    chat.expect("touch other.txt`?", Duration::from_secs(30));
    chat.send("/n");
    chat.expect("finished", Duration::from_secs(30));
    let t = chat.transcript();
    assert_eq!(t.matches("┌ approval").count(), 2, "{t}");
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// A9: `/keys` lists the terminal bindings (the piped console sees the
/// same table as the TUI), the banner names it, and `/help` lists it like
/// every other command.
#[test]
fn keys_command_lists_the_terminal_bindings() {
    let root = temp_root("keys");
    let sc = scenario_file(
        &root,
        "keys.json",
        r#"{ "steps": [ {"text": "ok"} ], "stop": "done", "cost_usd": 0.0, "tokens": 1 }"#,
    );
    let mut chat = spawn_chat(&root, &sc);
    chat.expect("local session", Duration::from_secs(60));
    // The banner advertises both discovery commands.
    chat.expect("/help · /keys", Duration::from_secs(10));
    chat.send("/keys");
    chat.expect("Ctrl-O", Duration::from_secs(10));
    chat.expect("Tab", Duration::from_secs(10));
    chat.expect("Ctrl-Y", Duration::from_secs(10));
    chat.expect("Esc", Duration::from_secs(10));
    // `/help` lists it like every other command.
    chat.send("/help");
    chat.expect(
        "/keys — the terminal client's key bindings",
        Duration::from_secs(10),
    );
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

/// Private conversations on the console surface: `/new private` answers
/// with the incognito notice, the turn's usage row carries no text,
/// `/history` finds nothing from it, and `/new` ends it.
#[test]
fn private_session_on_the_console() {
    let root = temp_root("private");
    let sc = scenario_file(
        &root,
        "private.json",
        r#"{ "steps": [ {"text": "private console answer"} ], "stop": "done", "cost_usd": 0.0, "tokens": 3 }"#,
    );
    let mut chat = spawn_chat(&root, &sc);
    chat.expect("local session", Duration::from_secs(60));
    chat.send("/new private");
    chat.expect("private session", Duration::from_secs(30));
    chat.expect("won't be remembered", Duration::from_secs(10));
    chat.send("tell me a secret");
    chat.expect("private console answer", Duration::from_secs(60));
    // Nothing from the private conversation is searchable afterwards.
    chat.send("/history secret");
    chat.expect("no history matches", Duration::from_secs(30));
    // The usage row exists and carries no text.
    let conn = rusqlite::Connection::open(root.join("data/state.db")).unwrap();
    let (inbound, tokens): (String, i64) = conn
        .query_row(
            "SELECT inbound_text, tokens FROM turns ORDER BY created_ms DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(inbound, "", "the private turn row carries no text");
    assert!(tokens > 0, "usage accounting survives");
    chat.send("/new");
    chat.expect("new session", Duration::from_secs(30));
    chat.send("/quit");
    std::fs::remove_dir_all(&root).ok();
}

//! The admin endpoint as a client contract (`docs/contract/admin-socket.md`),
//! exercised by a client that is none of ka-agent's own code: a raw socket
//! writing the documented lines. It pins what any local UI has to be able to
//! rely on: attach, speak, resume by seq, and what a restart and a stalled
//! reader do to a stream.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// A scripted speaker: the turn answers without a provider key.
const SCRIPTED_TURN: &str =
    r#"{ "steps": [ {"text": "client-hello"} ], "stop": "done", "cost_usd": 0.0001, "tokens": 3 }"#;

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ka-agent-admin-client-e2e-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// One daemon start on `root`. A second start on the same root is a restart,
/// which is what `ka-agent restart` and every `ka-agent update` do to clients.
struct Daemon {
    child: Child,
    sock: PathBuf,
}

impl Daemon {
    fn start(root: &Path) -> Daemon {
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let cfg = root.join("ka-agent.toml");
        std::fs::write(
            &cfg,
            format!(
                "workspace = {:?}\nmode = \"guarded\"\nturn_grace_secs = 5\n[web]\nenabled = false\n",
                ws.display().to_string()
            ),
        )
        .unwrap();
        let scenario = root.join("turn.json");
        std::fs::write(&scenario, SCRIPTED_TURN).unwrap();
        let data = root.join("data");
        let child = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
            .arg("run")
            .arg("--config")
            .arg(&cfg)
            .arg("--scenario")
            .arg(&scenario)
            .env("KA_AGENT_DATA_DIR", &data)
            .env_remove("KA_MODEL")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut daemon = Daemon {
            child,
            sock: data.join("admin.sock"),
        };
        // The socket file of an earlier start outlives it, so existence
        // proves nothing: the endpoint is up once it answers.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(
                Instant::now() < deadline,
                "the admin endpoint did not answer within 30 s"
            );
            if try_request(&daemon.sock, &json!({"op": "status"})).is_some() {
                break;
            }
            assert!(
                daemon.child.try_wait().unwrap().is_none(),
                "the daemon exited before it answered"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        daemon
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One request, one reply, the connection closed. `None` when the endpoint
/// is not up.
fn try_request(sock: &Path, req: &Value) -> Option<Value> {
    let mut stream = UnixStream::connect(sock).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    stream.write_all(format!("{req}\n").as_bytes()).ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    serde_json::from_str(line.trim()).ok()
}

fn request(daemon: &Daemon, req: &Value) -> Value {
    try_request(&daemon.sock, req).unwrap_or_else(|| panic!("no reply to {req}"))
}

/// The attach stream: the documented lines, one JSON envelope at a time.
struct Attach {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Attach {
    fn open(daemon: &Daemon, since: u64) -> Attach {
        let mut stream = UnixStream::connect(&daemon.sock).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        stream
            .write_all(format!("{{\"op\":\"attach\",\"since\":{since}}}\n").as_bytes())
            .unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        Attach { stream, reader }
    }

    fn say(&mut self, text: &str) {
        self.stream
            .write_all(format!("{{\"op\":\"say\",\"text\":\"{text}\"}}\n").as_bytes())
            .unwrap();
    }

    /// The next envelope, or `None` when the stream closed or went quiet for
    /// the read timeout.
    fn next(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(serde_json::from_str(line.trim()).unwrap()),
        }
    }

    /// Every envelope up to and including the first one `done` accepts.
    fn until(&mut self, what: &str, done: impl Fn(&Value) -> bool) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let env = self
                .next()
                .unwrap_or_else(|| panic!("the attach stream ended before {what}"));
            let hit = done(&env);
            seen.push(env);
            if hit {
                return seen;
            }
        }
    }
}

fn seqs_of(envelopes: &[Value]) -> Vec<u64> {
    envelopes
        .iter()
        .map(|env| env["seq"].as_u64().unwrap())
        .collect()
}

/// What any local client starts from: a hello with the operator report, a
/// `say` answered through the turn pipeline, a replay by seq that is exactly
/// the gap, the router reachable through `command`, and `say` and `history`
/// answering by name like any operation.
#[test]
fn a_client_that_is_not_ka_agent_attaches_speaks_and_resumes() {
    let root = temp_root("attach");
    let mut daemon = Daemon::start(&root);

    let mut live = Attach::open(&daemon, 0);
    let hello = live.next().expect("hello");
    assert_eq!(hello["ev"], "hello", "{hello}");
    assert_eq!(hello["seq"], 0, "{hello}");
    assert!(hello["report"]["session_id"].is_string(), "{hello}");

    live.say("hello from a client ka-agent did not write");
    let seen = live.until("the turn to settle", |env| env["ev"] == "final_chunk");
    assert!(
        seen.iter().any(|env| env["text"] == "client-hello"),
        "the scripted answer never arrived: {seen:?}"
    );
    let seqs = seqs_of(&seen);
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "seqs must increase: {seqs:?}"
    );
    assert_eq!(seqs[0], 1, "a fresh data root counts from 1: {seqs:?}");
    let newest = *seqs.last().unwrap();

    // A late client names the seq it saw and gets exactly what followed it.
    let mut late = Attach::open(&daemon, seqs[0]);
    assert_eq!(late.next().unwrap()["ev"], "hello");
    let gap = late.until("the newest envelope", |env| env["seq"] == newest);
    assert_eq!(seqs_of(&gap), seqs[1..], "exactly the gap, nothing else");

    // At the newest seq nothing replays: what arrives is newer than it.
    let mut caught_up = Attach::open(&daemon, newest);
    assert_eq!(caught_up.next().unwrap()["ev"], "hello");
    request(&daemon, &json!({"op": "notify", "text": "after the gap"}));
    let seen = caught_up.until("the notice", |env| env["text"] == "after the gap");
    assert!(
        seen.iter().all(|env| env["seq"].as_u64().unwrap() > newest),
        "a client at the newest seq must get nothing replayed: {seen:?}"
    );

    let help = request(&daemon, &json!({"op": "command", "text": "/help"}));
    assert_eq!(help["ok"], true, "{help}");
    assert!(help["reply"].as_str().is_some_and(|r| !r.is_empty()));
    // A chat that neither attaches nor is ka-agent's own code asks for
    // these by name: the turn as it was said and answered, then a command.
    let history = request(&daemon, &json!({"op": "history", "limit": 5}));
    assert_eq!(history["ok"], true, "{history}");
    assert_eq!(
        history["turns"],
        json!([{
            "id": history["turns"][0]["id"],
            "inbound": "hello from a client ka-agent did not write",
            "answer": "client-hello",
            "created_ms": history["turns"][0]["created_ms"],
            "stop": history["turns"][0]["stop"],
        }]),
        "one turn, as it was said and answered"
    );
    let said = request(&daemon, &json!({"op": "say", "text": "/status"}));
    assert_eq!(said["ok"], true, "{said}");
    assert!(
        said["reply"].as_str().is_some_and(|r| r.contains("queue")),
        "a router command answers here too: {said}"
    );
    // The accounts operations answer here too: one dispatcher, every
    // transport.
    let accounts = request(&daemon, &json!({"op": "users"}));
    assert_eq!(accounts["ok"], true, "{accounts}");
    assert!(
        accounts["report"]["users"]
            .as_array()
            .is_some_and(|u| !u.is_empty()),
        "{accounts}"
    );
    assert_eq!(
        request(&daemon, &json!({"op": "no such op"})),
        json!({"error": "unknown op"})
    );

    assert_eq!(
        request(&daemon, &json!({"op": "shutdown"})),
        json!({"ok": true, "shutting_down": true})
    );
    let code = daemon.child.wait().unwrap();
    assert!(code.success(), "a shutdown exits 0: {code}");
    let _ = std::fs::remove_dir_all(&root);
}

/// A client saves the last seq it saw, the daemon restarts, and the client
/// reconnects with it. The seq belongs to the earlier start: the daemon says
/// so, instead of staying silent, replaying unrelated envelopes, or letting
/// the client drop the new start's first envelopes as duplicates.
#[test]
fn a_seq_from_before_a_restart_is_reported_not_replayed_or_dropped() {
    let root = temp_root("restart");
    let mut daemon = Daemon::start(&root);
    let mut first = Attach::open(&daemon, 0);
    assert_eq!(first.next().unwrap()["ev"], "hello");
    first.say("before the restart");
    let seen = first.until("the first turn", |env| env["ev"] == "final_chunk");
    let saved = *seqs_of(&seen).last().unwrap();
    assert_eq!(request(&daemon, &json!({"op": "shutdown"}))["ok"], true);
    assert!(daemon.child.wait().unwrap().success(), "a shutdown exits 0");

    // Restarted and idle: the new start has emitted nothing yet.
    daemon = Daemon::start(&root);
    let mut reconnected = Attach::open(&daemon, saved);
    assert_eq!(reconnected.next().unwrap()["ev"], "hello");
    let notice = reconnected
        .next()
        .expect("the daemon must answer a seq from its earlier start");
    assert_eq!(notice["seq"], 0, "{notice}");
    assert_eq!(notice["ev"], "notice", "{notice}");
    assert_eq!(notice["text"], "(missed events)", "{notice}");

    // What follows is live, and a client keeping its saved seq drops none of
    // it: every seq is above the saved one.
    reconnected.say("after the restart");
    let seen = reconnected.until("the second turn", |env| env["ev"] == "final_chunk");
    let seqs = seqs_of(&seen);
    assert!(
        seqs.iter().all(|seq| *seq > saved),
        "seqs a client would drop as duplicates: {seqs:?}, saved {saved}"
    );

    // The new start's ring is no longer empty: the saved seq is still one
    // from the earlier start, and nothing from before it is handed over.
    let newest = *seqs.last().unwrap();
    let mut again = Attach::open(&daemon, saved);
    assert_eq!(again.next().unwrap()["ev"], "hello");
    assert_eq!(again.next().unwrap()["text"], "(missed events)");
    let tail = again.until("the newest envelope", |env| env["seq"] == newest);
    assert!(
        tail.iter().all(|env| env["seq"].as_u64().unwrap() > saved),
        "the replay handed over an envelope from before the seq: {tail:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A client that stops reading must not make the daemon buffer without
/// bound. It lags instead and is told so: `(missed N events)` arrives once it
/// reads again, while the daemon keeps answering everyone else.
#[test]
fn a_client_that_stops_reading_is_lagged_not_buffered() {
    let root = temp_root("stalled");
    let daemon = Daemon::start(&root);
    // The hello stays unread: from here on the client stops reading.
    let mut stalled = Attach::open(&daemon, 0);

    // Far more than the socket buffers, the client's queue and the bus
    // backlog can hold between them.
    let text = "x".repeat(6000);
    for _ in 0..3000 {
        assert_eq!(
            request(&daemon, &json!({"op": "notify", "text": text}))["ok"],
            true
        );
    }
    request(
        &daemon,
        &json!({"op": "notify", "text": "the end of the flood"}),
    );
    assert_eq!(
        request(&daemon, &json!({"op": "status"}))["ok"],
        true,
        "the daemon serves other clients meanwhile"
    );

    let seen = stalled.until("the end of the flood", |env| {
        env["text"] == "the end of the flood"
    });
    let lag_at = seen.iter().position(|env| {
        env["text"]
            .as_str()
            .is_some_and(|t| t.starts_with("(missed "))
    });
    assert!(
        lag_at.is_some_and(|at| at < seen.len() - 1),
        "the client must be told it lagged: {} envelopes, none of them a notice",
        seen.len()
    );
    let _ = std::fs::remove_dir_all(&root);
}

//! The supervised delegate child: one write-capable worker per
//! `kagent__delegate` call, running under the daemon after the call
//! returns.
//!
//! Scripted-worker tests, the scout harness's shape: the port spawns this
//! test binary as its worker; the parent runs the real scripted engine on
//! a scenario, and every later spawn is a mock delegate child whose
//! behavior a file names. The assertions are about the child's *contract*
//! — the session's cards answered through the child's port, checkpoints,
//! the busy session, the report as the next turn, the toolset that never
//! widens, the permits, the TTL, the deadline, `/new`, and metered spend.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ka_agent_core::audit::actions;
use ka_agent_core::{ApprovalDecision, DaemonConfig, Principal, SessionStatus};
use ka_agent_port::WorkerPort;
use ka_agent_runtime::event::AgentEvent;
use ka_agent_runtime::surface::Surface;
use ka_agent_runtime::{Envelope, Paths, Runtime};
use ka_agent_store::{RunRow, Store};

/// Not a test in the ordinary sense: when the port spawns this binary as its
/// worker, libtest's filter `__worker` lands here. The parent (the first
/// spawn) runs the real worker loop on the scenario the wrapper names; a
/// later spawn is a mock delegate child (`mock_delegate_child`).
#[test]
#[allow(non_snake_case)]
fn mock__worker() {
    if !std::env::args().any(|a| a == "__worker") {
        return;
    }
    if std::env::var("KA_DELEGATE_MOCK").as_deref() == Ok("child") {
        mock_delegate_child();
        return;
    }
    // The wrapper hands the scenario over by env (libtest refuses the
    // port's own `--scenario` argument); a worker without one falls back
    // to the scenario in its data dir, the scout harness's convention.
    let scenario = std::env::var_os("KA_DELEGATE_SCENARIO")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("KA_DATA_DIR")
                .map(|dir| PathBuf::from(dir).join("scenario.json"))
                .filter(|path| path.exists())
        });
    if let Some(scenario) = scenario {
        let _ = ka_agent_port::run_worker(ka_agent_port::WorkerRun {
            scenario: Some(scenario),
        });
    }
}

/// A mock delegate child on the worker protocol: `ready`, the strand line,
/// then per submit the behavior the test exported —
///
/// - `text`: one answer, then the turn finishes (cost 0.01, 30 tokens);
/// - `slow`: the same after `KA_DELEGATE_MOCK_SLEEP_MS`;
/// - `ask`: one `KA_DELEGATE_MOCK_TOOL` call behind a permission ask; the
///   file `KA_DELEGATE_MOCK_PATH` is written only on `allow`;
/// - `wedge`: a turn that never finishes (the deadline ends it).
///
/// Every line it reads is appended to `KA_DELEGATE_MOCK_LOG`.
fn mock_delegate_child() {
    use std::io::{BufRead, Write};

    fn env(name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|v| !v.is_empty())
    }
    let ka = |event: serde_json::Value| serde_json::json!({"ev": "ka", "event": event}).to_string();
    let finished = ka(serde_json::json!({
        "type": "turn_finished",
        "stop": "done",
        "usage": {"input": 20, "output": 10, "cache_read": 0, "cache_write": 0, "cost": 0.01}
    }));
    let idle = ka(serde_json::json!({"type": "idle"}));
    let text = |t: &str| ka(serde_json::json!({"type": "delta", "kind": {"text": t}}));
    let tool = env("KA_DELEGATE_MOCK_TOOL").unwrap_or_else(|| "write".into());
    let path = env("KA_DELEGATE_MOCK_PATH");
    let name = path
        .as_deref()
        .and_then(|p| Path::new(p).file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "note.txt".into());
    let question = if tool == "bash" {
        format!("run `echo delegate > {name}`?")
    } else {
        format!("write {name}?")
    };
    let detail = if tool == "bash" {
        format!("echo delegate > {name}")
    } else {
        name.clone()
    };
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(env("KA_DELEGATE_MOCK_LOG").unwrap_or_else(|| "/dev/null".into()))
        .ok();
    let mut out = std::io::stdout().lock();
    let mut send = |log: &mut Option<std::fs::File>, line: String| {
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
        if let Some(log) = log.as_mut() {
            let _ = writeln!(log, "> {line}");
        }
    };
    send(&mut log, r#"{"ev":"ready"}"#.to_string());
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let behavior = env("KA_DELEGATE_MOCK_BEHAVIOR").unwrap_or_default();
    loop {
        let mut line = String::new();
        match input.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if let Some(log) = log.as_mut() {
            let _ = writeln!(log, "< {}", line.trim_end());
        }
        let Ok(cmd) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        let read_answer = |input: &mut std::io::StdinLock<'static>| -> Option<usize> {
            loop {
                let mut next = String::new();
                match input.read_line(&mut next) {
                    Ok(0) | Err(_) => return None,
                    Ok(_) => {}
                }
                let Ok(cmd) = serde_json::from_str::<serde_json::Value>(next.trim()) else {
                    continue;
                };
                match cmd["op"].as_str() {
                    Some("answer") => return cmd["choice"].as_u64().map(|c| c as usize),
                    Some("abort") | Some("close") => return None,
                    _ => {}
                }
            }
        };
        match cmd["op"].as_str() {
            Some("open") => send(
                &mut log,
                r#"{"ev":"strand","id":"strand_delegate","path":null}"#.to_string(),
            ),
            Some("submit") => match behavior.as_str() {
                "wedge" => {
                    send(
                        &mut log,
                        ka(
                            serde_json::json!({"type": "turn_started", "context": {"used": 10, "window": 1000}}),
                        ),
                    );
                    // Never finishes: read to the end, answer nothing.
                    while input.read_line(&mut String::new()).unwrap_or(0) > 0 {}
                    break;
                }
                "slow" => {
                    let ms: u64 = env("KA_DELEGATE_MOCK_SLEEP_MS")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(1500);
                    std::thread::sleep(Duration::from_millis(ms));
                    send(&mut log, text("slow delegate done").to_string());
                    send(&mut log, finished.clone());
                    send(&mut log, idle.clone());
                }
                "ask" => {
                    send(
                        &mut log,
                        ka(serde_json::json!({
                            "type": "call_started", "tool": tool, "id": "c1", "detail": detail
                        })),
                    );
                    send(
                        &mut log,
                        ka(serde_json::json!({
                            "type": "ask",
                            "id": "ask_1",
                            "questions": [{"text": question, "options": ["allow", "always", "deny"]}]
                        })),
                    );
                    let allowed = matches!(read_answer(&mut input), Some(0));
                    if allowed && let Some(path) = path.as_deref() {
                        let _ = std::fs::write(path, "from the delegate\n");
                    }
                    send(
                        &mut log,
                        ka(serde_json::json!({
                            "type": "call_finished", "tool": tool, "id": "c1", "ok": allowed
                        })),
                    );
                    let said = if allowed {
                        format!("wrote {name}")
                    } else {
                        format!("could not write {name}: not allowed")
                    };
                    send(&mut log, text(&said).to_string());
                    send(&mut log, finished.clone());
                    send(&mut log, idle.clone());
                }
                _ => {
                    send(&mut log, text("delegate says hi").to_string());
                    send(&mut log, finished.clone());
                    send(&mut log, idle.clone());
                }
            },
            Some("close") => break,
            _ => {}
        }
    }
}

/// The `__mcp` side of the same binary (the scout harness's): every worker
/// the port spawns boots a `kagent` MCP server as this executable, and
/// ka-engine waits out its whole connect timeout for a bridge that exited
/// without answering. This stub answers the handshake at once and
/// advertises no tools.
#[test]
#[allow(non_snake_case)]
fn mock__mcp() {
    use std::io::{BufRead, Write};

    if !std::env::args().any(|a| a == "__mcp") {
        return;
    }
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let (Some(id), Some(method)) = (msg.get("id"), msg["method"].as_str()) else {
            continue; // a notification: nothing to answer
        };
        let result = match method {
            "initialize" => serde_json::json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "serverInfo": {"name": "delegate-test-bridge", "version": "0"}
            }),
            "tools/list" => serde_json::json!({"tools": []}),
            _ => serde_json::json!({}),
        };
        let reply = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result});
        if writeln!(out, "{reply}").and_then(|()| out.flush()).is_err() {
            break;
        }
    }
}

/// Everything the runtime told the surface, in order.
#[derive(Default)]
struct Recorder(Mutex<Vec<AgentEvent>>);

impl Recorder {
    fn events(&self) -> Vec<AgentEvent> {
        self.0.lock().unwrap().clone()
    }

    /// Notices carrying `needle`.
    fn notes(&self, needle: &str) -> usize {
        self.events()
            .iter()
            .filter(|e| matches!(e, AgentEvent::Notice { text } if text.contains(needle)))
            .count()
    }
}

impl Surface for Recorder {
    fn emit(&self, env: &Envelope) {
        self.0.lock().unwrap().push(env.ev.clone());
    }
}

fn op() -> Principal {
    Principal::operator()
}

fn fresh_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("ka-delegate-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("ws")).unwrap();
    root
}

/// A port that spawns this test binary as the worker behind a counting
/// wrapper: the first spawn is the parent (the scripted engine on
/// `steps`), every later one a mock delegate child whose behavior
/// `child.env` names at spawn time. Each worker's stdin is teed to
/// `<root>/stdin.<n>`.
#[cfg(unix)]
fn mock_port(root: &Path, steps: &str) -> WorkerPort {
    let paths = Paths::new(root.to_path_buf());
    let scenario = paths.ka_data().join("scenario.json");
    std::fs::create_dir_all(scenario.parent().unwrap()).unwrap();
    std::fs::write(
        &scenario,
        format!(r#"{{"steps": [{steps}], "stop": "done", "cost_usd": 0.0, "tokens": 10}}"#),
    )
    .unwrap();
    std::fs::write(root.join("child.env"), "").unwrap();
    let wrapper = root.join("worker.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n\
             scenario=''\n\
             prev=''\n\
             for a in \"$@\"; do\n\
               if [ \"$prev\" = '--scenario' ]; then scenario=\"$a\"; fi\n\
               prev=\"$a\"\n\
             done\n\
             n=$(( $(cat '{root}/spawns' 2>/dev/null || echo 0) + 1 ))\n\
             echo \"$n\" > '{root}/spawns'\n\
             role=parent\n\
             if [ \"$n\" -ge 2 ]; then role=child; fi\n\
             set -a\n\
             . '{root}/child.env'\n\
             export KA_DELEGATE_MOCK=\"$role\" KA_DELEGATE_SCENARIO=\"$scenario\"\n\
             tee -a '{root}/stdin.'\"$n\" | exec '{exe}' __worker\n",
            root = root.display(),
            exe = std::env::current_exe().unwrap().display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    WorkerPort {
        binary: wrapper,
        scenario_override: Some(scenario),
    }
}

/// What the next delegate child does.
#[cfg(unix)]
fn child_behavior(root: &Path, behavior: &str, tool: &str, path: Option<&Path>) {
    let mut env = format!(
        "KA_DELEGATE_MOCK_BEHAVIOR={behavior}\nKA_DELEGATE_MOCK_TOOL={tool}\nKA_DELEGATE_MOCK_LOG={}\n",
        root.join(format!("child-{behavior}.log")).display()
    );
    if let Some(path) = path {
        env.push_str(&format!("KA_DELEGATE_MOCK_PATH={}\n", path.display()));
    }
    std::fs::write(root.join("child.env"), env).unwrap();
}

/// The `allowed_tools` array as a submit line carries it.
fn allowed_tools(submit: &str) -> String {
    let key = r#""allowed_tools":"#;
    let at = submit.find(key).expect("allowed_tools on the wire");
    let rest = &submit[at + key.len()..];
    rest[..rest.find(']').expect("the array's end") + 1].to_string()
}

/// The `submit` lines the n-th worker was given.
fn submits(root: &Path, n: u32) -> Vec<String> {
    std::fs::read_to_string(root.join(format!("stdin.{n}")))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains(r#""op":"submit""#))
        .map(str::to_string)
        .collect()
}

async fn wait_until(tag: &str, rec: &Recorder, mut done: impl FnMut(&[AgentEvent]) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if done(&rec.events()) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {tag}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_idle(tag: &str, rt: &Runtime, who: &Principal) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while rt.session_status_for(who) != SessionStatus::Idle {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {tag} to go idle"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn delegate_runs(store: &Store) -> Vec<RunRow> {
    store
        .recent_runs(50)
        .unwrap()
        .into_iter()
        .filter(|r| r.kind == "delegate")
        .collect()
}

struct Stack {
    rt: Runtime,
    store: Arc<Store>,
    rec: Arc<Recorder>,
    root: PathBuf,
    target: PathBuf,
}

/// The runtime with delegates on, a mock port, and one parent turn already
/// finished (so a delegate starts the way the tool does: from a session
/// whose turn just ran).
#[cfg(unix)]
async fn stack(
    tag: &str,
    steps: &str,
    behavior: &str,
    tune: impl FnOnce(&mut DaemonConfig),
) -> Stack {
    let root = fresh_root(tag);
    let store = Arc::new(Store::open(&root.join("state.db")).unwrap());
    let rec = Arc::new(Recorder::default());
    let mut cfg = DaemonConfig {
        workspace: root.join("ws"),
        sandbox: "off".into(),
        ..DaemonConfig::default()
    };
    cfg.delegate.enabled = true;
    tune(&mut cfg);
    let rt = Runtime::new(
        cfg,
        Paths::new(root.clone()),
        Arc::clone(&store),
        mock_port(&root, steps),
        Arc::clone(&rec) as Arc<dyn Surface>,
    )
    .unwrap();
    let target = root.join("ws").join("note.txt");
    child_behavior(&root, behavior, "write", Some(&target));
    rt.handle_message("please delegate the note", "console")
        .await
        .unwrap();
    wait_until("the parent's first turn", &rec, |events| {
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::TurnFinished { .. }))
    })
    .await;
    wait_idle("the parent's first turn", &rt, &op()).await;
    Stack {
        rt,
        store,
        rec,
        root,
        target,
    }
}

/// The parent's three scripted answers — its own turn, a delegate's report
/// turn, and a message queued behind the delegate — one request each (an
/// `end_turn` step keeps the steps after it for the next turn).
const THREE_TURNS: &str = r#"{"end_turn": "parent done"}, {"end_turn": "REPORT TURN RAN"}, {"text": "ANSWERED THE QUEUED MESSAGE"}"#;

async fn start(s: &Stack, tools: &[&str]) -> String {
    let tools: Vec<String> = tools.iter().map(|t| t.to_string()).collect();
    let reply =
        s.rt.start_delegate(&op(), "write the note", &tools)
            .await
            .unwrap();
    assert!(
        reply.starts_with("delegate ") && reply.contains("started — its questions arrive as approval cards; its report comes back as the next turn"),
        "{reply}"
    );
    let short = reply.split_whitespace().nth(1).unwrap().to_string();
    assert_eq!(short.len(), 8, "a short id: {reply}");
    short
}

/// The prompt text of a `submit` line (the wire escapes it).
fn submit_text(line: &str) -> String {
    serde_json::from_str::<serde_json::Value>(line).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_string()
}

/// The report turn: the parent's next `submit` carries the wrapper, and
/// its scripted answer follows. Returns the prompt the parent was given.
async fn report_turn(s: &Stack, parent_submits_before: usize, answer: &str) -> String {
    wait_until("the report turn to be submitted", &s.rec, |_| {
        submits(&s.root, 1).len() > parent_submits_before
    })
    .await;
    wait_until("the report turn's answer", &s.rec, |events| {
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Delta { text } if text == answer))
    })
    .await;
    wait_idle("the report turn", &s.rt, &op()).await;
    submit_text(&submits(&s.root, 1)[parent_submits_before])
}

/// The delegate's card on the operator's surface, by a predicate on its
/// question: (approval id, expiry).
async fn wait_for_card(s: &Stack, matches: impl Fn(&str) -> bool) -> (String, i64) {
    wait_until("the delegate's card", &s.rec, |_| {
        s.rec
            .events()
            .iter()
            .any(|e| matches!(e, AgentEvent::Approval { question, .. } if matches(question)))
    })
    .await;
    s.rec
        .events()
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Approval {
                id,
                question,
                expires_at_ms,
                ..
            } if matches(question) => Some((id.clone(), *expires_at_ms)),
            _ => None,
        })
        .next()
        .unwrap()
}

/// The child's ask is the session's card: `/y` answers through the child's
/// port, the write lands with a checkpoint under the parent's session, and
/// the report runs as the session's next turn.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn delegate_ask_is_the_sessions_card_and_allow_checkpoints() {
    let s = stack("ask-allow", THREE_TURNS, "ask", |_| {}).await;
    let parent_turn = s
        .rec
        .events()
        .iter()
        .find_map(|e| match e {
            AgentEvent::TurnStarted { turn, .. } => Some(turn.clone()),
            _ => None,
        })
        .unwrap();
    let spent_before = s.rt.status_report_for(&op()).unwrap().spent_usd;

    let short = start(&s, &[]).await;
    // The delegate itself is a tool row on the parent's surface, open from
    // the start: what a status line reads as "delegate running".
    assert!(
        s.rec
            .events()
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolStarted { tool, detail, .. }
            if tool == "delegate" && detail == "write the note")),
        "{:?}",
        s.rec.events()
    );
    // The card names the child; nothing is written while it waits.
    let (card, _) = wait_for_card(&s, |q| {
        q.starts_with(&format!("delegate {short}: write note.txt?"))
    })
    .await;
    assert_eq!(
        s.rt.session_status_for(&op()),
        SessionStatus::AwaitingApproval
    );
    assert!(!s.target.exists());
    let sid = s.rt.session_id_for(&op()).unwrap();
    assert_eq!(
        s.rt.pending_approval_cards(&op()).unwrap().len(),
        1,
        "/approvals lists it"
    );
    assert!(s.store.checkpoints_for_session(&sid).unwrap().is_empty());

    // `/y`: the session's own decision path, answered through the child.
    s.rt.decide_latest(ApprovalDecision::Allow, "console")
        .await
        .unwrap();
    wait_until("the child's tool row", &s.rec, |events| {
        events.iter().any(|e| matches!(e, AgentEvent::ToolFinished { tool, ok: true, .. } if tool == "delegate:write"))
    }).await;
    assert_eq!(
        std::fs::read_to_string(&s.target).unwrap(),
        "from the delegate\n"
    );
    // One checkpoint, under the parent's session, before the allowed write.
    let rows = s.store.checkpoints_for_session(&sid).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].session, sid);
    assert_eq!(rows[0].approval.as_deref(), Some(card.as_str()));
    assert!(
        rows[0].sha.is_some(),
        "the snapshot landed: {:?}",
        rows[0].sha
    );
    let audit = s.store.recent_audit(50).unwrap();
    assert!(
        audit
            .iter()
            .any(|row| row.action == actions::APPROVAL_DECIDE
                && row.subject == card
                && row.detail.as_deref() == Some("Allow")),
        "{audit:?}"
    );

    // The report is the next turn: the runtime-authored wrapper, with the
    // child's text inside it and nothing else of the child.
    let submit = report_turn(&s, 1, "REPORT TURN RAN").await;
    assert!(
        submit.contains("<delegate-report id=\"run_")
            && submit
                .contains("status=\"done\" denied_asks=\"0\">\nwrote note.txt\n</delegate-report>"),
        "{submit}"
    );
    assert!(!submit.contains("could not write"), "{submit}");
    let runs = delegate_runs(&s.store);
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].status, "succeeded");
    assert_eq!(runs[0].stop.as_deref(), Some("done"));
    assert_eq!(runs[0].ref_id.as_deref(), Some(parent_turn.as_str()));
    assert_eq!(runs[0].cost_usd, Some(0.01));
    assert_eq!(runs[0].tokens, Some(30));
    // The checkpoint row carries the child's turn — the run's id.
    assert_eq!(rows[0].turn.as_str(), runs[0].id.as_str());
    // The delegate's own tool row closed, and the session is free.
    assert!(
        s.rec.events().iter().any(
            |e| matches!(e, AgentEvent::ToolFinished { tool, ok: true, .. } if tool == "delegate")
        ),
        "{:?}",
        s.rec.events()
    );
    // The child's spend is the user's (the parent's scripted turns cost a
    // catalog rounding too, so the floor is what is asserted).
    let spent_after = s.rt.status_report_for(&op()).unwrap().spent_usd;
    assert!(
        spent_after - spent_before >= 0.01,
        "{spent_before} -> {spent_after}"
    );
}

/// `/n` on the delegate's card: the write never happens, no checkpoint, and
/// the child goes on to a report that says what it could not do.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn delegate_deny_leaves_the_file_untouched() {
    let s = stack("ask-deny", THREE_TURNS, "ask", |_| {}).await;
    let short = start(&s, &[]).await;
    let (card, _) = wait_for_card(&s, |q| q.starts_with(&format!("delegate {short}: "))).await;
    s.rt.decide_latest(ApprovalDecision::Deny, "console")
        .await
        .unwrap();
    wait_until("the refused call", &s.rec, |events| {
        events.iter().any(|e| matches!(e, AgentEvent::ToolFinished { tool, ok: false, .. } if tool == "delegate:write"))
    }).await;
    assert!(!s.target.exists());
    let sid = s.rt.session_id_for(&op()).unwrap();
    assert!(s.store.checkpoints_for_session(&sid).unwrap().is_empty());
    let submit = report_turn(&s, 1, "REPORT TURN RAN").await;
    assert!(
        submit.contains("status=\"done\" denied_asks=\"1\"")
            && submit.contains("could not write note.txt: not allowed"),
        "{submit}"
    );
    let audit = s.store.recent_audit(50).unwrap();
    assert!(
        audit
            .iter()
            .any(|row| row.action == actions::APPROVAL_DECIDE
                && row.subject == card
                && row.detail.as_deref() == Some("Deny")),
        "{audit:?}"
    );
}

/// A role allowlist of `[read]` yields a child allowlist of `[read]`, even
/// when the task asks for `bash`; no bridge tool is ever in it. The
/// session's mode is the child's.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn delegate_tools_never_widen() {
    let root = fresh_root("tools");
    let store = Arc::new(Store::open(&root.join("state.db")).unwrap());
    let rec = Arc::new(Recorder::default());
    let mut cfg = DaemonConfig {
        workspace: root.join("ws"),
        sandbox: "off".into(),
        ..DaemonConfig::default()
    };
    cfg.delegate.enabled = true;
    cfg.roles = vec![ka_agent_core::config::RoleSpec {
        name: "reader".into(),
        mode: "ask".into(),
        allow: vec!["read".into()],
        ..Default::default()
    }];
    let rt = Runtime::new(
        cfg,
        Paths::new(root.clone()),
        Arc::clone(&store),
        mock_port(
            &root,
            r#"{"end_turn": "parent done"}, {"text": "REPORT TURN RAN"}"#,
        ),
        Arc::clone(&rec) as Arc<dyn Surface>,
    )
    .unwrap();
    store
        .link_identity_as("telegram", "42", "cli", "reader")
        .unwrap();
    let who = rt.principal_for_source("telegram:42").unwrap();
    rt.handle_message("delegate something", "telegram:42")
        .await
        .unwrap();
    wait_until("the parent's turn", &rec, |events| {
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::TurnFinished { .. }))
    })
    .await;
    wait_idle("the parent's turn", &rt, &who).await;

    child_behavior(&root, "text", "write", None);
    let reply = rt
        .start_delegate(&who, "try bash", &["bash".to_string()])
        .await
        .unwrap();
    assert!(reply.starts_with("delegate "), "{reply}");
    wait_until("the child's prompt", &rec, |_| {
        !submits(&root, 2).is_empty()
    })
    .await;
    let child = std::fs::read_to_string(root.join("stdin.2")).unwrap();
    assert_eq!(
        allowed_tools(&submits(&root, 2)[0]),
        r#"["read"]"#,
        "the child's toolset widened: {child}"
    );
    assert!(
        !allowed_tools(&submits(&root, 2)[0]).contains("kagent__"),
        "a bridge tool reached the child: {child}"
    );
    assert!(child.contains(r#""mode":"ask""#), "{child}");
    assert!(child.contains(r#""strand":"new""#), "{child}");
    let prompt = submit_text(&submits(&root, 2)[0]);
    assert!(
        prompt.contains("<delegate-task>\ntry bash\n</delegate-task>"),
        "{prompt}"
    );
    assert!(
        !prompt.contains("delegate something"),
        "the child saw the parent transcript: {prompt}"
    );
    wait_idle("the report turn", &rt, &who).await;
    assert_eq!(
        submits(&root, 1).len(),
        2,
        "the report ran as the next turn"
    );
}

/// The opt-in is exactly what the task asked for, inside the toolset: an
/// admin's child gets `bash` only when asked, and a readonly session's
/// child is readonly.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn delegate_opt_in_tools_and_the_session_mode() {
    let s = stack(
        "opt-in",
        r#"{"end_turn": "one"}, {"end_turn": "two"}, {"text": "three"}"#,
        "text",
        |cfg| cfg.mode = "readonly".into(),
    )
    .await;
    start(&s, &["bash"]).await;
    wait_until("the first child's prompt", &s.rec, |_| {
        !submits(&s.root, 2).is_empty()
    })
    .await;
    let child = std::fs::read_to_string(s.root.join("stdin.2")).unwrap();
    assert_eq!(
        allowed_tools(&submits(&s.root, 2)[0]),
        r#"["read","glob","grep","write","edit","bash"]"#,
        "{child}"
    );
    assert!(
        child.contains(r#""mode":"readonly""#),
        "a readonly session's child: {child}"
    );
    report_turn(&s, 1, "two").await;

    start(&s, &[]).await;
    wait_until("the second child's prompt", &s.rec, |_| {
        !submits(&s.root, 3).is_empty()
    })
    .await;
    let child = std::fs::read_to_string(s.root.join("stdin.3")).unwrap();
    assert_eq!(
        allowed_tools(&submits(&s.root, 3)[0]),
        r#"["read","glob","grep","write","edit"]"#,
        "bash without being asked for: {child}"
    );
    report_turn(&s, 2, "three").await;
}

/// Past `max_concurrent` a start answers busy — nothing queued, nothing
/// spawned — and the permit frees when the running child ends.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn delegate_answers_busy_past_max_concurrent() {
    let s = stack("busy", THREE_TURNS, "wedge", |cfg| {
        cfg.delegate.max_concurrent = 1;
        cfg.delegate.timeout_secs = 2;
    })
    .await;
    let _first = start(&s, &[]).await;
    let spawns = std::fs::read_to_string(s.root.join("spawns")).unwrap();
    let err =
        s.rt.start_delegate(&op(), "a second task", &[])
            .await
            .unwrap_err();
    assert_eq!(
        err.to_string(),
        "delegate is busy (1 running) — try again shortly"
    );
    // Nothing started for it.
    assert_eq!(
        std::fs::read_to_string(s.root.join("spawns")).unwrap(),
        spawns
    );

    // The first runs out its deadline: the report says timeout.
    let report = report_turn(&s, 1, "REPORT TURN RAN").await;
    assert!(
        report.contains("status=\"timeout\"")
            && report.contains("did not finish within 2 s and was killed"),
        "{report}"
    );
    let runs = delegate_runs(&s.store);
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!(runs[0].status, "failed");
    assert_eq!(runs[0].stop.as_deref(), Some("busy"));
    assert_eq!(runs[1].status, "failed");
    assert_eq!(runs[1].stop.as_deref(), Some("timeout"));

    // The permit is free again.
    child_behavior(&s.root, "text", "write", None);
    start(&s, &[]).await;
    wait_until("the third child", &s.rec, |_| {
        !submits(&s.root, 3).is_empty()
    })
    .await;
}

/// The card's TTL lapses: the sweep declines the ask through the child's
/// port (audited), and the child goes on to its report.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn delegate_ask_expires_with_the_ttl() {
    let s = stack("ttl", THREE_TURNS, "ask", |cfg| cfg.approval_ttl_secs = 1).await;
    let short = start(&s, &[]).await;
    let (card, expires_at) =
        wait_for_card(&s, |q| q.starts_with(&format!("delegate {short}: "))).await;
    assert_eq!(
        s.rt.session_status_for(&op()),
        SessionStatus::AwaitingApproval
    );
    while ka_agent_core::now_ms() <= expires_at {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let expired = s.rt.expire_approvals().await.unwrap();
    assert_eq!(expired.len(), 1, "only the delegate's card was pending");
    assert_eq!(expired[0].as_str(), card);
    let audit = s.store.recent_audit(50).unwrap();
    let lapse = audit
        .iter()
        .find(|row| row.action == actions::APPROVAL_EXPIRE && row.subject == card)
        .unwrap_or_else(|| panic!("{audit:?}"));
    assert_eq!(lapse.actor, "runtime", "the TTL decided, not a person");
    wait_until("the expired card to settle", &s.rec, |events| {
        events.iter().any(|e| matches!(e, AgentEvent::ApprovalSettled { id, status } if id == &card && status == "Expired"))
    }).await;
    wait_until("the refused call", &s.rec, |events| {
        events.iter().any(|e| matches!(e, AgentEvent::ToolFinished { tool, ok: false, .. } if tool == "delegate:write"))
    }).await;
    assert!(!s.target.exists());
    let report = report_turn(&s, 1, "REPORT TURN RAN").await;
    assert!(
        report.contains("status=\"done\" denied_asks=\"1\"") && report.contains("could not write"),
        "{report}"
    );
}

/// The parent's turn may finish, the session does not: it stays `running`
/// under the child, a message meanwhile queues (nothing steers, nothing
/// drains), the watchdog stays quiet, and when the child ends its report
/// leads the queue.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn session_stays_busy_until_the_delegate_ends() {
    let root = fresh_root("busy-session");
    let store = Arc::new(Store::open(&root.join("state.db")).unwrap());
    let rec = Arc::new(Recorder::default());
    let mut cfg = DaemonConfig {
        workspace: root.join("ws"),
        sandbox: "off".into(),
        ..DaemonConfig::default()
    };
    cfg.delegate.enabled = true;
    cfg.turn_watchdog.silent_secs = 1;
    cfg.turn_watchdog.abort_secs = 2;
    // The parent's own turn takes a moment: the delegate starts inside it.
    let rt = Runtime::new(
        cfg,
        Paths::new(root.clone()),
        Arc::clone(&store),
        mock_port(
            &root,
            // Short silences only: the parent's own turn never trips the
            // 1 s watchdog, which must then stay quiet for the delegate.
            r#"{"sleep_ms": 600}, {"thought": "one"}, {"sleep_ms": 600}, {"thought": "two"}, {"sleep_ms": 600}, {"end_turn": "parent done"}, {"end_turn": "REPORT TURN RAN"}, {"text": "ANSWERED THE QUEUED MESSAGE"}"#,
        ),
        Arc::clone(&rec) as Arc<dyn Surface>,
    )
    .unwrap();
    let s = Stack {
        rt: rt.clone(),
        store,
        rec,
        root: root.clone(),
        target: root.join("ws").join("note.txt"),
    };
    // The watchdog runs the way the daemon runs it.
    let maintenance = tokio::spawn({
        let rt = rt.clone();
        async move { rt.run_maintenance(Duration::from_millis(200)).await }
    });
    child_behavior(&s.root, "slow", "write", None);
    std::fs::write(
        s.root.join("child.env"),
        format!(
            "{}KA_DELEGATE_MOCK_SLEEP_MS=6000\n",
            std::fs::read_to_string(s.root.join("child.env")).unwrap()
        ),
    )
    .unwrap();
    rt.handle_message("please delegate the note", "console")
        .await
        .unwrap();
    let _short = start(&s, &[]).await;
    // The parent's turn finishes under the live child.
    wait_until("the parent's turn to finish", &s.rec, |events| {
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::TurnFinished { .. }))
    })
    .await;
    wait_until("the delegate-running note", &s.rec, |events| {
        events.iter().any(|e| matches!(e, AgentEvent::Note { text } if text.contains("running — the session stays busy until it reports")))
    }).await;
    assert_eq!(rt.session_status_for(&op()), SessionStatus::Running);

    // A message meanwhile queues, exactly as it does mid-turn.
    rt.handle_message("and meanwhile, what is two plus two?", "console")
        .await
        .unwrap();
    wait_until("the queue notice", &s.rec, |events| {
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice { text } if text == "queued (#1)"))
    })
    .await;
    assert_eq!(rt.session_status_for(&op()), SessionStatus::Running);
    // Long past the watchdog's abort mark: a delegate is not a wedge.
    tokio::time::sleep(Duration::from_millis(3000)).await;
    assert_eq!(rt.session_status_for(&op()), SessionStatus::Running);
    // `/stop` ends the parent's turn only: there is none to end.
    rt.stop_turn(&op(), "console").await.unwrap();
    assert_eq!(rt.session_status_for(&op()), SessionStatus::Running);
    assert!(s.rec.events().iter().any(|e| matches!(e, AgentEvent::Notice { text } if text.contains("/stop ends the parent turn only"))));

    // The report leads, the queued message follows; no steer anywhere, and
    // the runtime-authored report is never echoed as something someone said.
    wait_until("the queued message's answer", &s.rec, |events| {
        events.iter().any(
            |e| matches!(e, AgentEvent::Delta { text } if text == "ANSWERED THE QUEUED MESSAGE"),
        )
    })
    .await;
    wait_idle("the last turn", &rt, &op()).await;
    let seen = std::fs::read_to_string(s.root.join("stdin.1")).unwrap();
    assert!(
        !seen.contains(r#""op":"steer""#),
        "something steered into the parent: {seen}"
    );
    let lines = submits(&s.root, 1);
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(
        submit_text(&lines[1]).contains("status=\"done\""),
        "{}",
        lines[1]
    );
    assert!(
        submit_text(&lines[2]).contains("and meanwhile, what is two plus two?"),
        "{}",
        lines[2]
    );
    assert!(
        !s.rec.events().iter().any(
            |e| matches!(e, AgentEvent::Inbound { text, .. } if text.contains("<delegate-report"))
        ),
        "the report was echoed as an inbound message"
    );
    assert_eq!(
        s.rec.notes("still working"),
        0,
        "the watchdog fired under a delegate"
    );
    assert_eq!(
        s.rec.notes("aborting"),
        0,
        "the watchdog aborted under a delegate"
    );
    maintenance.abort();
}

/// Every `TurnFinished` of the child is the user's spend.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn delegate_spend_is_metered() {
    let s = stack("spend", THREE_TURNS, "text", |_| {}).await;
    let before = s.rt.status_report_for(&op()).unwrap();
    start(&s, &[]).await;
    wait_until("the child's turn", &s.rec, |events| {
        events.iter().any(
            |e| matches!(e, AgentEvent::ToolFinished { tool, ok: true, .. } if tool == "delegate"),
        )
    })
    .await;
    let after = s.rt.status_report_for(&op()).unwrap();
    // The child's declared cost lands on the parent. The parent's own
    // turns are priced from the scenario's 25 tokens ($0.00001 each), and
    // which of them has settled by either read is a race: the first
    // turn's charge may land after `wait_idle`, the report turn may start
    // before `after` is read. So a floor, not an equality.
    let delta = after.spent_usd - before.spent_usd;
    assert!(
        (0.01..0.02).contains(&delta),
        "the child's cost was not metered: {} -> {}",
        before.spent_usd,
        after.spent_usd
    );
    assert!(
        after.spent_tokens >= before.spent_tokens + 30,
        "{} -> {}",
        before.spent_tokens,
        after.spent_tokens
    );
    // …and it is persisted, not only in memory.
    let saved = s.store.meta_get("budget").unwrap().unwrap();
    assert!(saved.contains("0.01"), "{saved}");
    report_turn(&s, 1, "REPORT TURN RAN").await;
}

/// The deadline covers the cards: a child blocked on an open card is
/// killed at it, the card is denied (audited) and settled, and the report
/// says so.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn delegate_deadline_covers_the_cards() {
    let s = stack("deadline", THREE_TURNS, "ask", |cfg| {
        cfg.delegate.timeout_secs = 1
    })
    .await;
    let short = start(&s, &[]).await;
    let (card, _) = wait_for_card(&s, |q| q.starts_with(&format!("delegate {short}: "))).await;
    let report = report_turn(&s, 1, "REPORT TURN RAN").await;
    assert!(
        report.contains("status=\"timeout\" denied_asks=\"1\"")
            && report.contains("did not finish within 1 s"),
        "{report}"
    );
    assert!(!s.target.exists());
    wait_until("the card to settle", &s.rec, |events| {
        events.iter().any(|e| matches!(e, AgentEvent::ApprovalSettled { id, status } if id == &card && status == "Denied"))
    }).await;
    let audit = s.store.recent_audit(50).unwrap();
    assert!(
        audit
            .iter()
            .any(|row| row.action == actions::APPROVAL_DECIDE
                && row.subject == card
                && row
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.contains("hit its deadline"))),
        "{audit:?}"
    );
    let runs = delegate_runs(&s.store);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].stop.as_deref(), Some("timeout"));
}

/// `/new` kills the session's live delegates: nothing of the child — its
/// report least of all — reaches the fresh conversation.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn new_session_kills_the_live_delegates() {
    let s = stack("new", THREE_TURNS, "wedge", |cfg| {
        cfg.delegate.timeout_secs = 60
    })
    .await;
    start(&s, &[]).await;
    wait_until("the child's prompt", &s.rec, |_| {
        !submits(&s.root, 2).is_empty()
    })
    .await;
    let fresh = s.rt.new_session(&op(), false).await.unwrap();
    wait_until("the delegate's row to close", &s.rec, |events| {
        events.iter().any(
            |e| matches!(e, AgentEvent::ToolFinished { tool, ok: false, .. } if tool == "delegate"),
        )
    })
    .await;
    assert_eq!(s.rt.session_status_for(&op()), SessionStatus::Idle);
    assert_eq!(
        s.store.queue_len(&fresh).unwrap(),
        0,
        "a report reached the new session"
    );
    let runs = delegate_runs(&s.store);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "failed");
    assert_eq!(rt_live_children(&s), 0);
}

fn rt_live_children(s: &Stack) -> usize {
    // A killed child frees its pool slot at once: only the parent's worker
    // (none, after `/new`) can be live.
    s.rt.live_worker_count()
}

/// A private conversation may delegate: the report comes back inside it,
/// and stays private — the turn row keeps no text, nothing is indexed.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_private_session_delegates_and_keeps_its_report_private() {
    let root = fresh_root("private");
    let store = Arc::new(Store::open(&root.join("state.db")).unwrap());
    let rec = Arc::new(Recorder::default());
    let mut cfg = DaemonConfig {
        workspace: root.join("ws"),
        sandbox: "off".into(),
        ..DaemonConfig::default()
    };
    cfg.delegate.enabled = true;
    let rt = Runtime::new(
        cfg,
        Paths::new(root.clone()),
        Arc::clone(&store),
        mock_port(&root, THREE_TURNS),
        Arc::clone(&rec) as Arc<dyn Surface>,
    )
    .unwrap();
    rt.new_session(&op(), true).await.unwrap();
    let sid = rt.session_id_for(&op()).unwrap();
    let s = Stack {
        rt,
        store,
        rec,
        root: root.clone(),
        target: root.join("ws").join("note.txt"),
    };
    s.rt.handle_message("a private request", "console")
        .await
        .unwrap();
    wait_until("the parent's turn", &s.rec, |events| {
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::TurnFinished { .. }))
    })
    .await;
    wait_idle("the parent's turn", &s.rt, &op()).await;

    start(&s, &[]).await;
    let submit = report_turn(&s, 1, "REPORT TURN RAN").await;
    assert!(
        submit.contains("<delegate-report") && submit.contains("delegate says hi"),
        "{submit}"
    );
    let turns = s.store.latest_turns_for_session(&sid, 10, 0).unwrap();
    assert!(turns.len() >= 2, "{turns:?}");
    assert!(
        turns.iter().all(|t| t.inbound_text.is_empty()),
        "a private turn kept its text: {turns:?}"
    );
    assert!(
        s.store.search_episodes("says", 10).unwrap().is_empty(),
        "the report was indexed"
    );
}

/// `/stop` aborts the parent's turn only: the delegate runs on, the
/// session stays busy behind the aborted turn, a message queues, and the
/// child's report still leads the queue when it ends.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn stop_aborts_the_parent_turn_only() {
    let root = fresh_root("stop");
    let store = Arc::new(Store::open(&root.join("state.db")).unwrap());
    let rec = Arc::new(Recorder::default());
    let mut cfg = DaemonConfig {
        workspace: root.join("ws"),
        sandbox: "off".into(),
        ..DaemonConfig::default()
    };
    cfg.delegate.enabled = true;
    let rt = Runtime::new(
        cfg,
        Paths::new(root.clone()),
        Arc::clone(&store),
        mock_port(
            &root,
            r#"{"sleep_ms": 8000}, {"end_turn": "REPORT TURN RAN"}, {"text": "AND THE QUEUED ONE"}"#,
        ),
        Arc::clone(&rec) as Arc<dyn Surface>,
    )
    .unwrap();
    let s = Stack {
        rt: rt.clone(),
        store,
        rec,
        root: root.clone(),
        target: root.join("ws").join("note.txt"),
    };
    child_behavior(&s.root, "slow", "write", None);
    std::fs::write(
        s.root.join("child.env"),
        format!(
            "{}KA_DELEGATE_MOCK_SLEEP_MS=2500\n",
            std::fs::read_to_string(s.root.join("child.env")).unwrap()
        ),
    )
    .unwrap();
    rt.handle_message("a long turn, please", "console")
        .await
        .unwrap();
    let _short = start(&s, &[]).await;

    rt.stop_turn(&op(), "console").await.unwrap();
    wait_until("the aborted turn", &s.rec, |events| {
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::TurnFinished { stop, .. } if stop == "aborted"))
    })
    .await;
    rt.handle_message("queued behind the delegate", "console")
        .await
        .unwrap();
    wait_until("the queue notice", &s.rec, |events| {
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Notice { text } if text == "queued (#1)"))
    })
    .await;
    // The aborted turn did not free the session: the child still holds it.
    assert_ne!(rt.session_status_for(&op()), SessionStatus::Idle);

    wait_until("the queued message's answer", &s.rec, |events| {
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Delta { text } if text == "AND THE QUEUED ONE"))
    })
    .await;
    wait_idle("the last turn", &rt, &op()).await;
    let lines = submits(&s.root, 1);
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(
        submit_text(&lines[1]).contains("<delegate-report"),
        "{}",
        lines[1]
    );
    assert!(
        submit_text(&lines[2]).contains("queued behind the delegate"),
        "{}",
        lines[2]
    );
}

//! Asks nobody should wait for are declined the moment they arrive
//! (`runtime/events.rs`, `InstantDenial`): a cron or briefing turn that
//! carries no task contract has nobody to answer, and `mode = "allow"`
//! keeps the sandbox by declining the engine's grant-only ask. The
//! scripted speaker stands in for the model; the engine, its permission
//! gate and its sandbox are real.

#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ka_agent_core::config::{Access, PathGrant};
use ka_agent_core::{
    ApprovalDecision, DaemonConfig, Principal, SessionStatus, TaskContract, TurnStatus,
};
use ka_agent_port::WorkerPort;
use ka_agent_runtime::event::AgentEvent;
use ka_agent_runtime::surface::Surface;
use ka_agent_runtime::{Envelope, Paths, Runtime};
use ka_agent_store::{Store, UserRow};

/// Not a test in the ordinary sense: when the port spawns this binary as
/// its worker, libtest's filter `__worker` runs the real worker loop on
/// the scenario file the parent wrote (see `tests/scout.rs`).
#[test]
#[allow(non_snake_case)]
fn mock__worker() {
    if !std::env::args().any(|a| a == "__worker") {
        return;
    }
    let scenario = std::env::args()
        .position(|a| a == "--scenario")
        .and_then(|i| std::env::args().nth(i + 1))
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("KA_DATA_DIR").map(|dir| PathBuf::from(dir).join("scenario.json"))
        });
    let Some(scenario) = scenario.filter(|p| p.exists()) else {
        return;
    };
    let _ = ka_agent_port::run_worker(ka_agent_port::WorkerRun {
        scenario: Some(scenario),
    });
}

/// The `__mcp` side of the same binary: a bridge that answers the
/// handshake at once and advertises nothing (see `tests/scout.rs`).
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
            continue;
        };
        let result = match method {
            "initialize" => serde_json::json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "serverInfo": {"name": "instant-denials-bridge", "version": "0"}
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
    fn all(&self) -> Vec<AgentEvent> {
        self.0.lock().unwrap().clone()
    }

    fn cards(&self) -> Vec<(String, String)> {
        self.all()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Approval { id, question, .. } => Some((id.clone(), question.clone())),
                _ => None,
            })
            .collect()
    }

    fn notices(&self) -> Vec<String> {
        self.all()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Notice { text } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }
}

impl Surface for Recorder {
    fn emit(&self, env: &Envelope) {
        self.0.lock().unwrap().push(env.ev.clone());
    }
}

fn fresh_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("ka-instant-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// A port that spawns this test binary as the worker on a scripted
/// scenario (see `tests/task_contracts.rs`).
fn scenario_port(root: &Path, steps: &str) -> WorkerPort {
    let paths = Paths::new(root.to_path_buf());
    let scenario = paths.ka_data().join("scenario.json");
    std::fs::create_dir_all(scenario.parent().unwrap()).unwrap();
    std::fs::write(
        &scenario,
        format!(r#"{{"steps": [{steps}], "stop": "done", "cost_usd": 0.01, "tokens": 25}}"#),
    )
    .unwrap();
    let wrapper = root.join("worker.sh");
    write_executable(
        &wrapper,
        &format!(
            "#!/bin/sh\nexec '{}' __worker\n",
            std::env::current_exe().unwrap().display()
        ),
    );
    WorkerPort {
        binary: wrapper,
        scenario_override: Some(scenario),
    }
}

fn op() -> Principal {
    Principal::operator()
}

/// A runtime on a temp root, in `ask` mode under the real sandbox, whose
/// worker plays `steps`.
fn runtime(
    tag: &str,
    steps: &str,
    tune: impl FnOnce(&mut DaemonConfig),
) -> (Runtime, Arc<Store>, Arc<Recorder>, PathBuf) {
    let root = fresh_root(tag);
    std::fs::create_dir_all(root.join("ws")).unwrap();
    let port = scenario_port(&root, steps);
    let store = Arc::new(Store::open(&root.join("state.db")).unwrap());
    let operator = UserRow {
        username: ka_agent_core::OPERATOR_USER.to_string(),
        display_name: ka_agent_core::OPERATOR_USER.to_string(),
        pw_hash: None,
        role: "admin".to_string(),
        quota_daily_usd: None,
        disabled: false,
        created_ms: ka_agent_core::now_ms(),
        created_by: None,
    };
    store.ensure_user(&operator).unwrap();
    let rec = Arc::new(Recorder::default());
    let mut cfg = DaemonConfig {
        workspace: root.join("ws"),
        sandbox: "fs".into(),
        ..DaemonConfig::default()
    };
    tune(&mut cfg);
    let rt = Runtime::new(
        cfg,
        Paths::new(root.clone()),
        Arc::clone(&store),
        port,
        Arc::clone(&rec) as Arc<dyn Surface>,
    )
    .unwrap();
    (rt, store, rec, root)
}

async fn wait_until(tag: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {tag}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn idle(rt: &Runtime) {
    wait_until("the session to go idle", || {
        rt.session_status_for(&op()) == SessionStatus::Idle
    })
    .await;
}

/// The `n`-th approval card; on timeout, everything the surface was told
/// instead of a bare message.
async fn card(rec: &Recorder, n: usize) -> (String, String) {
    match tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(found) = rec.cards().get(n).cloned() {
                break found;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    {
        Ok(found) => found,
        Err(_) => panic!("no card #{n} — events: {:#?}", rec.all()),
    }
}

/// The scripted model writes `path` with the file tool.
fn writes(path: &str) -> String {
    format!(r#"{{"call":{{"tool":"write","args":{{"path":"{path}","content":"x"}}}}}}"#)
}

/// The scripted model writes `path` from bash with a redirect — the shape
/// the engine computes a sandbox grant from (a `touch <path>` argument it
/// cannot read, and the sandbox then refuses the write with no ask at all).
fn redirects(path: &Path) -> String {
    format!(
        r#"{{"call":{{"tool":"bash","args":{{"command":"echo x > '{}'"}}}}}}"#,
        path.display()
    )
}

/// The scripted model stops here, with an answer of its own (a turn that
/// ends with no text is asked again by the runtime).
const END_TURN: &str = r#"{"end_turn":"done"}"#;

const UNATTENDED: &str = "a scheduled turn has nobody to answer";
const SANDBOX_KEPT: &str = "sandbox kept in allow mode";

fn contract(allowed: &[&str], forbidden: &[&str]) -> TaskContract {
    let owned = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    TaskContract::new("changelog only", &owned(allowed), &owned(forbidden), &[]).unwrap()
}

/// A cron without a task contract has nobody to answer. Its ask is
/// declined the moment it arrives: no card, the write does not land, the
/// creator is told why once, the denial is on the audit trail, and the
/// session is never parked in `awaiting_approval`.
#[tokio::test]
async fn a_cron_without_a_contract_is_declined_on_arrival() {
    let steps = format!(
        "{}, {END_TURN}, {{\"text\":\"done\"}}",
        writes("outside.txt")
    );
    let (rt, store, rec, root) = runtime("cron-unattended", &steps, |_| {});
    rt.handle_cron_message("update the changelog", "cron", &op(), None, None)
        .await
        .unwrap();

    idle(&rt).await;
    assert!(
        !root.join("ws/outside.txt").exists(),
        "the unattended write landed"
    );
    assert!(
        rec.cards().is_empty(),
        "a cron asked a person: {:#?}",
        rec.all()
    );
    assert_eq!(
        rec.notices()
            .iter()
            .filter(|n| n.contains(UNATTENDED))
            .count(),
        1,
        "one notice to the creator: {:?}",
        rec.notices()
    );
    let audit = store.recent_audit(20).unwrap();
    assert!(
        audit.iter().any(|r| r
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("deny: a schedule started this turn"))),
        "the denial is on the audit trail: {audit:?}"
    );
    let sid = rt.session_id_for(&op()).unwrap();
    assert!(store.pending_approvals(&sid).unwrap().is_empty());
    assert_eq!(
        store.latest_turns_for_session(&sid, 1, 0).unwrap()[0].status,
        TurnStatus::Done,
        "the cron turn still completes"
    );
}

/// A contracted cron asked to be asked: its contract ask is a card, and
/// nothing is declined on arrival.
#[tokio::test]
async fn a_contracted_cron_ask_stays_a_card() {
    let steps = format!(
        "{}, {END_TURN}, {{\"text\":\"done\"}}",
        writes("outside.txt")
    );
    let (rt, _store, rec, _root) = runtime("cron-contract", &steps, |_| {});
    rt.handle_cron_message(
        "update the changelog",
        "cron",
        &op(),
        None,
        Some(contract(&["ok.txt"], &[])),
    )
    .await
    .unwrap();

    let (id, question) = card(&rec, 0).await;
    assert!(TaskContract::is_contract_ask(&question), "{question}");
    assert!(
        rec.notices().iter().all(|n| !n.contains(UNATTENDED)),
        "{:?}",
        rec.notices()
    );
    rt.decide(&id, ApprovalDecision::Deny, "console")
        .await
        .unwrap();
    idle(&rt).await;
}

/// A chat turn is attended: the same write is an ordinary card.
#[tokio::test]
async fn a_chat_turn_keeps_asking() {
    let steps = format!(
        "{}, {END_TURN}, {{\"text\":\"done\"}}",
        writes("outside.txt")
    );
    let (rt, _store, rec, root) = runtime("chat-asks", &steps, |_| {});
    rt.handle_message("write it", "console").await.unwrap();

    let (id, question) = card(&rec, 0).await;
    assert!(!TaskContract::is_contract_ask(&question), "{question}");
    rt.decide(&id, ApprovalDecision::Allow, "console")
        .await
        .unwrap();
    idle(&rt).await;
    assert!(root.join("ws/outside.txt").exists(), "the approved write");
    assert!(
        rec.notices().iter().all(|n| !n.contains(UNATTENDED)),
        "{:?}",
        rec.notices()
    );
}

/// `mode = "allow"` keeps the sandbox: bash that needs a path beyond the
/// workspace and its grants gets no card — the grant-only ask is declined
/// on arrival, the command runs confined and the write does not land. The
/// target sits under the home directory, not `/tmp`: a bubblewrap sandbox
/// gives bash a private `/tmp`, where a write lands unseen and needs no
/// grant at all.
#[tokio::test]
async fn allow_mode_keeps_the_sandbox_and_declines_the_grant_ask() {
    let outside = PathBuf::from(std::env::var_os("HOME").expect("HOME"))
        .join(format!(".ka-agent-instant-denials-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&outside);
    std::fs::create_dir_all(&outside).unwrap();
    let target = outside.join("x");
    let steps = format!("{}, {END_TURN}, {{\"text\":\"done\"}}", redirects(&target));
    let (rt, store, rec, _root) = runtime("allow-sandbox", &steps, |cfg| cfg.mode = "allow".into());
    rt.handle_message("touch it", "console").await.unwrap();

    idle(&rt).await;
    assert!(rec.cards().is_empty(), "allow mode asked: {:#?}", rec.all());
    assert!(
        !target.exists(),
        "allow mode wrote outside the workspace and its grants"
    );
    assert!(
        rec.notices().iter().any(|n| n.contains(SANDBOX_KEPT)),
        "the operator is not told why it failed: {:?}",
        rec.notices()
    );
    let audit = store.recent_audit(20).unwrap();
    assert!(
        audit.iter().any(|r| r
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("deny: allow mode keeps the sandbox"))),
        "{audit:?}"
    );
    let _ = std::fs::remove_dir_all(&outside);
}

/// The way to write outside the workspace in `allow` mode is a grant: with
/// one, the same command runs, no card and no notice.
#[tokio::test]
async fn allow_mode_with_a_path_grant_writes_outside() {
    let outside = fresh_root("allow-grant");
    let target = outside.join("x");
    let steps = format!("{}, {END_TURN}, {{\"text\":\"done\"}}", redirects(&target));
    let grant_dir = outside.clone();
    let (rt, _store, rec, _root) = runtime("allow-granted", &steps, move |cfg| {
        cfg.mode = "allow".into();
        cfg.grants.path = vec![PathGrant {
            dir: grant_dir,
            access: Access::Allow,
        }];
    });
    rt.handle_message("touch it", "console").await.unwrap();

    idle(&rt).await;
    assert!(target.exists(), "the granted write did not land");
    assert!(rec.cards().is_empty(), "{:#?}", rec.all());
    assert!(
        rec.notices().iter().all(|n| !n.contains(SANDBOX_KEPT)),
        "{:?}",
        rec.notices()
    );
}

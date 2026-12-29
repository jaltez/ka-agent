//! Task contracts end to end, on the real engine (the scripted speaker
//! stands in for the model). A trigger fire's contract is bound at open on
//! its own worker; a cron's is bound on the live worker for its turn alone
//! — loaded before the prompt, lifted after it. Neither is waived by the
//! session's mode, by an allow rule or by a grant, and a contracted turn
//! never runs when its contract could not be set.

#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ka_agent_core::{
    ApprovalDecision, DaemonConfig, Principal, SessionStatus, TaskContract, TriggerKind,
    TriggerMemoryScope, TriggerSpec, TurnStatus,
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

/// Everything the runtime told the surface, in order.
#[derive(Default)]
struct Recorder(Mutex<Vec<Envelope>>);

impl Recorder {
    fn all(&self) -> Vec<AgentEvent> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|env| env.ev.clone())
            .collect()
    }

    fn envelopes(&self) -> Vec<Envelope> {
        self.0.lock().unwrap().clone()
    }

    /// The approval cards so far: (id, question).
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

    fn errors(&self) -> Vec<String> {
        self.all()
            .iter()
            .filter_map(|e| match e {
                AgentEvent::Error { message, .. } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }
}

impl Surface for Recorder {
    fn emit(&self, env: &Envelope) {
        self.0.lock().unwrap().push(env.clone());
    }
}

fn fresh_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("ka-contract-{tag}-{}", std::process::id()));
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
/// scenario (see `tests/trigger_regressions.rs`).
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

fn user(username: &str, role: &str) -> UserRow {
    UserRow {
        username: username.to_string(),
        display_name: username.to_string(),
        pw_hash: None,
        role: role.to_string(),
        quota_daily_usd: None,
        disabled: false,
        created_ms: ka_agent_core::now_ms(),
        created_by: None,
    }
}

fn op() -> Principal {
    Principal::operator()
}

/// A runtime on a temp root whose worker plays `steps`.
fn runtime(tag: &str, steps: &str) -> (Runtime, Arc<Store>, Arc<Recorder>, PathBuf) {
    let root = fresh_root(tag);
    std::fs::create_dir_all(root.join("ws")).unwrap();
    let port = scenario_port(&root, steps);
    let store = Arc::new(Store::open(&root.join("state.db")).unwrap());
    store
        .ensure_user(&user(ka_agent_core::OPERATOR_USER, "admin"))
        .unwrap();
    let rec = Arc::new(Recorder::default());
    let cfg = DaemonConfig {
        workspace: root.join("ws"),
        sandbox: "off".into(),
        ..DaemonConfig::default()
    };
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

/// A runtime whose engine runs a `stop` hook: it runs after `turn_finished`
/// and before the engine's `idle`, so that gap is an observable window.
fn runtime_with_stop_hook(
    tag: &str,
    steps: &str,
    command: &str,
) -> (Runtime, Arc<Store>, Arc<Recorder>, PathBuf) {
    let root = fresh_root(tag);
    std::fs::create_dir_all(root.join("ws")).unwrap();
    let port = scenario_port(&root, steps);
    let store = Arc::new(Store::open(&root.join("state.db")).unwrap());
    store
        .ensure_user(&user(ka_agent_core::OPERATOR_USER, "admin"))
        .unwrap();
    let rec = Arc::new(Recorder::default());
    let mut cfg = DaemonConfig {
        workspace: root.join("ws"),
        sandbox: "off".into(),
        ..DaemonConfig::default()
    };
    cfg.hooks.push(ka_agent_core::config::HookSpec {
        on: "stop".into(),
        command: command.into(),
        ..Default::default()
    });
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

/// The scripted model writes `path`.
fn writes(path: &str) -> String {
    format!(r#"{{"call":{{"tool":"write","args":{{"path":"{path}","content":"x"}}}}}}"#)
}

/// The scripted model stops here, with an answer of its own (a turn that
/// ends with no text is asked again by the runtime).
const END_TURN: &str = r#"{"end_turn":"done"}"#;

fn contract(allowed: &[&str], forbidden: &[&str]) -> TaskContract {
    let owned = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    TaskContract::new("changelog only", &owned(allowed), &owned(forbidden), &[]).unwrap()
}

fn webhook(hook: &str) -> TriggerSpec {
    TriggerSpec {
        kind: TriggerKind::Webhook,
        text: "triage the CI event".into(),
        source: "operator".into(),
        session_id: String::new(),
        role: None,
        username: None,
        tools: Vec::new(),
        error_streak: 0,
        recurrence_ms: None,
        at_local: None,
        weekdays: Vec::new(),
        month_day: None,
        gate: None,
        hook_path: Some(hook.into()),
        secret: None,
        filter: None,
        max_body_bytes: None,
        preflight: false,
        memory_scope: TriggerMemoryScope::Automation,
        contract: None,
    }
}

async fn idle(rt: &Runtime) {
    wait_until("the session to go idle", || {
        rt.session_status_for(&op()) == SessionStatus::Idle
    })
    .await;
}

/// A webhook fire has nobody to answer a contract ask: a write outside the
/// bounds is denied, a forbidden one refused outright, and no card ever
/// reaches a person. The fire itself completes.
#[tokio::test]
async fn a_trigger_fire_is_denied_outside_its_contract_and_never_asks() {
    let steps = format!(
        "{}, {}, {{\"text\":\"done\"}}",
        writes("outside.txt"),
        writes("secret.txt")
    );
    let (rt, store, rec, root) = runtime("trigger", &steps);
    let mut spec = webhook("ci/ping");
    spec.contract = Some(contract(&["ok.txt"], &["secret.txt"]));
    let task_id = rt.add_trigger(spec, None, &op()).unwrap();
    let task = store.get_task(&task_id).unwrap().unwrap();
    let spec = TriggerSpec::from_payload(task.payload.as_deref().unwrap()).unwrap();
    let lineage = ka_agent_core::SessionId(spec.session_id.clone());

    rt.arm_trigger(&task, &spec, r#"{"status":"passed"}"#)
        .unwrap();
    rt.fire_due_tasks().await.unwrap();
    wait_until("the fire to settle", || {
        store
            .latest_turns_for_session(&lineage, 1, 0)
            .unwrap()
            .first()
            .is_some_and(|t| t.status.is_terminal())
    })
    .await;

    let turns = store.latest_turns_for_session(&lineage, 5, 0).unwrap();
    assert_eq!(turns[0].status, TurnStatus::Done, "{:?}", turns[0]);
    let ws = root.join("ws");
    assert!(
        !ws.join("outside.txt").exists(),
        "the out-of-bounds write ran"
    );
    assert!(!ws.join("secret.txt").exists(), "the forbidden write ran");
    assert!(
        rec.cards().is_empty(),
        "a fire asked a person: {:?}",
        rec.all()
    );
    let audit = store.recent_audit(20).unwrap();
    assert!(
        audit
            .iter()
            .any(|r| r.detail.as_deref().is_some_and(
                |d| d.contains("a trigger turn may not ask") && d.contains("CONTRACT")
            )),
        "the denial is on the audit trail: {audit:?}"
    );
    wait_until("the run row", || {
        !store.runs_for(task_id.as_str(), 5).unwrap().is_empty()
    })
    .await;
    let runs = store.runs_for(task_id.as_str(), 5).unwrap();
    assert_ne!(runs[0].status, "failed", "{runs:?}");
}

/// A cron fires into the user's own session. Its contract is loaded for
/// that turn, its ask is a person's to answer (no rule, no session-allow),
/// and the turns after it are the conversation's own again: the very
/// write the contract questioned is an ordinary ask one turn later.
#[tokio::test]
async fn a_cron_runs_under_its_contract_for_its_turn_alone() {
    let steps = format!(
        "{}, {END_TURN}, {}, {END_TURN}, {}",
        writes("outside.txt"),
        writes("outside.txt"),
        writes("free.txt")
    );
    let (rt, _store, rec, root) = runtime("cron", &steps);
    let ws = root.join("ws");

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
    assert!(question.contains("outside.txt"), "{question}");
    assert!(
        rec.notices().iter().any(|n| n == "contract · allow ok.txt"),
        "the turn says what it runs under: {:?}",
        rec.notices()
    );
    // Nothing remembers a contract ask: both grants refuse it, with a reason.
    for refused in [
        rt.decide_always(&id, "console").await.unwrap_err(),
        rt.decide_for_session(&id, "console").await.unwrap_err(),
    ] {
        assert!(
            refused.to_string().contains("task-contract ask"),
            "{refused}"
        );
    }
    rt.decide(&id, ApprovalDecision::Deny, "console")
        .await
        .unwrap();
    idle(&rt).await;
    assert!(!ws.join("outside.txt").exists(), "the refused write ran");

    // The conversation's own turns. The same write is an ordinary
    // permission ask now — allowed, it lands.
    if let Err(e) = rt.handle_message_as("two", "console", &op()).await {
        panic!("turn two: {e} — events so far: {:#?}", rec.all());
    }
    let (id, question) = card(&rec, 1).await;
    assert!(
        !TaskContract::is_contract_ask(&question),
        "the contract outlived its turn: {question}"
    );
    rt.decide(&id, ApprovalDecision::Allow, "console")
        .await
        .unwrap();
    idle(&rt).await;
    assert!(ws.join("outside.txt").exists());
    rt.handle_message_as("three", "console", &op())
        .await
        .unwrap();
    let (id, _) = card(&rec, 2).await;
    rt.decide(&id, ApprovalDecision::Allow, "console")
        .await
        .unwrap();
    idle(&rt).await;
    assert!(ws.join("free.txt").exists());
    assert_eq!(rec.cards().len(), 3, "{:?}", rec.all());
    assert!(
        !rec.errors()
            .iter()
            .any(|e| e.contains("task contract") || e.contains("did not run")),
        "{:?}",
        rec.errors()
    );
}

/// A contracted message that lands while the session is busy is never
/// steered into the running reply: it waits in the queue and runs as a
/// turn of its own, under its own bounds.
#[tokio::test]
async fn a_cron_that_waits_in_the_queue_keeps_its_contract() {
    let steps = format!(
        r#"{{"sleep_ms":1500}}, {{"text":"first"}}, {END_TURN}, {}, {END_TURN}"#,
        writes("outside.txt")
    );
    let (rt, store, rec, root) = runtime("queued", &steps);
    let ws = root.join("ws");

    rt.handle_message_as("first", "console", &op())
        .await
        .unwrap();
    rt.handle_cron_message(
        "update the changelog",
        "cron",
        &op(),
        Some(vec!["write".into()]),
        Some(contract(&["ok.txt"], &[])),
    )
    .await
    .unwrap();
    // It took the queue, tools and all — not the running reply.
    assert_eq!(
        store
            .queue_len(
                &store
                    .latest_session_for_user(ka_agent_core::OPERATOR_USER)
                    .unwrap()
                    .unwrap()
                    .id
            )
            .unwrap(),
        1
    );
    assert!(
        !rec.notices().iter().any(|n| n.contains("steered")),
        "{:?}",
        rec.notices()
    );

    let (id, question) = card(&rec, 0).await;
    assert!(
        TaskContract::is_contract_ask(&question) && question.contains("outside.txt"),
        "{question}"
    );
    rt.decide(&id, ApprovalDecision::Deny, "console")
        .await
        .unwrap();
    idle(&rt).await;
    assert!(!ws.join("outside.txt").exists());
    assert_eq!(rec.cards().len(), 1, "{:?}", rec.all());
}

/// A contract that cannot hold never lets its turn start: the message is
/// refused with the reason, nothing reaches the engine, and the session
/// is left idle.
#[tokio::test]
async fn a_turn_never_runs_under_a_contract_that_cannot_hold() {
    let steps = format!("{}, {END_TURN}", writes("outside.txt"));
    let (rt, store, rec, root) = runtime("invalid", &steps);
    // A payload edited by hand: a contract with no clause confines nothing.
    let hollow = TaskContract {
        outcome: "anything goes".into(),
        ..TaskContract::default()
    };
    let refused = rt
        .handle_cron_message("update the changelog", "cron", &op(), None, Some(hollow))
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("at least one clause"),
        "{refused}"
    );
    assert_eq!(rt.session_status_for(&op()), SessionStatus::Idle);
    assert!(
        rec.errors()
            .iter()
            .any(|e| e.contains("the turn did not run")),
        "{:?}",
        rec.errors()
    );
    // The turn is on record as interrupted, and nothing was written.
    let sid = store
        .latest_session_for_user(ka_agent_core::OPERATOR_USER)
        .unwrap()
        .unwrap()
        .id;
    let turns = store.latest_turns_for_session(&sid, 5, 0).unwrap();
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert_eq!(turns[0].status, TurnStatus::Interrupted);
    assert!(!root.join("ws/outside.txt").exists());
}

/// The session returns to `idle` at `turn_finished`, while the engine's own
/// `idle` — the delivery boundary, and the word a contract command waits
/// for — can come later (stop hooks run in between). A message sent in
/// that gap is claimed before that `idle` arrives. The `idle` still
/// belongs to the turn the engine ran: its text is delivered under that
/// turn's id (never the newly claimed turn's), and it marks the engine
/// idle for the new turn — whose contract lift otherwise waited out its
/// thirty-second timeout ("the engine is still busy") and refused the
/// message. (Found as a load-sensitive flake of the cron contract test
/// above; reproduced four-up under load.)
#[tokio::test]
async fn an_idle_after_the_next_turn_was_claimed_still_settles_the_engine() {
    let (rt, store, rec, _root) = runtime_with_stop_hook(
        "idle-late",
        r#"{"end_turn":"first"}, {"end_turn":"second"}"#,
        "sleep 1",
    );
    rt.handle_cron_message(
        "changelog",
        "cron",
        &op(),
        None,
        Some(contract(&["ok.txt"], &[])),
    )
    .await
    .unwrap();
    // The turn is `turn_finished` (the session reads idle) while its stop
    // hook still holds the engine's `idle` for a second.
    idle(&rt).await;
    let started = Instant::now();
    rt.handle_message_as("two", "console", &op())
        .await
        .expect("the next message is taken");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the next message waited on the contract ack timeout: {:?}",
        started.elapsed()
    );
    // The session settled `idle` at the turn's `turn_finished`; its answer
    // is delivered at the engine's own `idle`, still behind the stop hook.
    wait_until("the second answer", || {
        rec.all()
            .iter()
            .any(|e| matches!(e, AgentEvent::FinalChunk { text, .. } if text.contains("second")))
    })
    .await;
    let events = rec.all();
    let sid = store
        .latest_session_for_user(ka_agent_core::OPERATOR_USER)
        .unwrap()
        .unwrap()
        .id;
    let turns = store.latest_turns_for_session(&sid, 5, 0).unwrap();
    let cron_turn = turns
        .iter()
        .find(|t| t.inbound_text == "changelog")
        .expect("the cron turn");
    let next_turn = turns
        .iter()
        .find(|t| t.inbound_text == "two")
        .expect("the next turn");
    // The first answer is the cron turn's, delivered once under its id —
    // never re-labelled with the turn claimed while its `idle` was out.
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::FinalChunk { turn, text, .. }
                if turn == cron_turn.id.as_str() && text.contains("first"))),
        "the first answer is attributed to the turn that produced it: {events:#?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::FinalChunk { turn, text, .. }
                if turn == next_turn.id.as_str() && text.contains("second"))),
        "the second turn's answer: {events:#?}"
    );
    let first_envelope = rec
        .envelopes()
        .into_iter()
        .find(|e| matches!(&e.ev, AgentEvent::FinalChunk { text, .. } if text.contains("first")))
        .expect("the first answer's envelope");
    assert_eq!(
        first_envelope.turn.as_deref(),
        Some(cron_turn.id.as_str()),
        "the idle's events carry the engine turn's id: {first_envelope:?}"
    );
    assert_eq!(
        first_envelope.source.as_deref(),
        Some("cron"),
        "the idle's events carry the engine turn's source: {first_envelope:?}"
    );
}

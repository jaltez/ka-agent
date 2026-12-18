//! Automatic dream passes (`[memory.dream] auto`): with `auto` on, the
//! maintenance tick dreams an idle session by itself — once.
//!
//! Scripted-worker e2e tests in the `tests/scout.rs` pattern: the port
//! spawns this test binary as the dream child on a scripted scenario, the
//! session is seeded idle with enough turns, and the assertions are about
//! what the daemon did unasked — one pass and no second, the processed
//! marker, the `runs` row, the `dream.auto` audit row, a candidate staged
//! and nothing accepted — the switches and gates that keep it from running
//! at all, and that the command and the tick share one pass.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use ka_agent_core::config::RoleSpec;
use ka_agent_core::{
    ADMIN_ROLE, AuditRecord, BudgetState, BudgetVerdict, DaemonConfig, OPERATOR_USER, OutboxChunk,
    Principal, Session, Turn, TurnStatus, day_key,
};
use ka_agent_port::WorkerPort;
use ka_agent_runtime::event::AgentEvent;
use ka_agent_runtime::surface::Surface;
use ka_agent_runtime::{Envelope, Paths, Runtime};
use ka_agent_store::{RunRow, Store};

/// Not a test in the ordinary sense: when the port spawns this binary as its
/// worker, libtest's filter `__worker` lands here and runs the real worker
/// loop on the scripted scenario.
#[test]
#[allow(non_snake_case)]
fn mock__worker() {
    if !std::env::args().any(|a| a == "__worker") {
        return;
    }
    // A member's child runs under its own `KA_DATA_DIR`, so the wrapper
    // names the scenario itself; the operator's child finds it in its own.
    let scenario = std::env::var_os("DREAM_AUTO_SCENARIO")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("KA_DATA_DIR").map(|dir| PathBuf::from(dir).join("scenario.json"))
        });
    let Some(scenario) = scenario.filter(|path| path.exists()) else {
        return;
    };
    let _ = ka_agent_port::run_worker(ka_agent_port::WorkerRun {
        scenario: Some(scenario),
    });
}

/// The `__mcp` side of the same binary (see `tests/scout.rs`): a bridge
/// that answers the handshake at once and advertises no tools, so the
/// child's turn never waits out the engine's connect timeout.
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
                "serverInfo": {"name": "dream-test-bridge", "version": "0"}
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

/// The daemon's one automatic-pass slot is per process, so the tests that
/// may start a pass take turns.
static ONE_PASS_AT_A_TIME: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// What the scripted dream child proposes: one durable fact.
const DREAM_FACT: &str =
    r#"{"text": "FACT: The staging server is staging.example.com | FILE: environment"}"#;

/// Everything the runtime told the surface, in order.
#[derive(Default)]
struct Recorder(std::sync::Mutex<Vec<AgentEvent>>);

impl Surface for Recorder {
    fn emit(&self, env: &Envelope) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(env.ev.clone());
    }
}

impl Recorder {
    fn events(&self) -> Vec<AgentEvent> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

fn fresh_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("ka-dream-auto-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// A port that spawns this test binary as the worker on a scripted
/// scenario. The wrapper logs every launch (`<root>/worker-spawned`, one
/// line each), so a test can prove no child was launched.
#[cfg(unix)]
fn scenario_port(root: &Path, steps: &str, stop: &str) -> WorkerPort {
    let scenario = Paths::new(root.to_path_buf())
        .ka_data()
        .join("scenario.json");
    std::fs::create_dir_all(scenario.parent().unwrap()).unwrap();
    std::fs::write(
        &scenario,
        format!(r#"{{"steps": [{steps}], "stop": "{stop}", "cost_usd": 0.0, "tokens": 10}}"#),
    )
    .unwrap();
    let wrapper = root.join("worker.sh");
    write_executable(
        &wrapper,
        &format!(
            "#!/bin/sh\necho run >> '{}'\nexport DREAM_AUTO_SCENARIO='{}'\nexec '{}' __worker\n",
            root.join("worker-spawned").display(),
            scenario.display(),
            std::env::current_exe().unwrap().display()
        ),
    );
    WorkerPort {
        binary: wrapper,
        scenario_override: Some(scenario),
    }
}

/// A session of `username`, idle for four hours, whose settled turns each
/// carry a user line and an answer: what a dream reads.
fn seed_idle_session(
    store: &Store,
    username: &str,
    role: &str,
    workspace: PathBuf,
    turns: usize,
) -> Session {
    let mut session = Session::new_for_user(workspace, username, role);
    session.updated_ms = ka_agent_core::now_ms() - 4 * 3_600_000;
    store.insert_session(&session).unwrap();
    for i in 0..turns {
        let mut turn = Turn::new(
            session.id.clone(),
            format!("question {i}: when does the deploy key rotate?"),
        );
        turn.status = TurnStatus::Done;
        turn.stop = Some("done".into());
        store.insert_turn(&turn).unwrap();
        store
            .push_chunk(&OutboxChunk::new(
                turn.id,
                0,
                format!("answer {i}: the deploy key rotates on Fridays"),
            ))
            .unwrap();
    }
    session
}

/// A runtime with dream on and automatic, over the operator's idle session
/// (six turns: `min_turns` needs three, the warm-up gate five) and the
/// scripted worker. `setup` tunes the config and may seed the store before
/// the daemon boots.
#[cfg(unix)]
fn dream_runtime(
    tag: &str,
    steps: &str,
    stop: &str,
    setup: impl FnOnce(&mut DaemonConfig, &Store),
) -> (Runtime, Arc<Store>, Arc<Recorder>, Session, PathBuf) {
    let root = fresh_root(tag);
    let port = scenario_port(&root, steps, stop);
    let store = Arc::new(Store::open(&root.join("state.db")).unwrap());
    let session = seed_idle_session(&store, OPERATOR_USER, ADMIN_ROLE, root.join("ws"), 6);
    let mut cfg = DaemonConfig {
        workspace: root.join("ws"),
        sandbox: "off".into(),
        ..DaemonConfig::default()
    };
    cfg.memory.dream.enabled = true;
    cfg.memory.dream.auto = true;
    cfg.memory.dream.min_turns = 3;
    cfg.memory.dream.timeout_secs = 30;
    setup(&mut cfg, &store);
    let rec = Arc::new(Recorder::default());
    let rt = Runtime::new(
        cfg,
        Paths::new(root.clone()),
        Arc::clone(&store),
        port,
        Arc::clone(&rec) as Arc<dyn Surface>,
    )
    .unwrap();
    (rt, store, rec, session, root)
}

/// How many workers the wrapper launched.
fn spawns(root: &Path) -> usize {
    std::fs::read_to_string(root.join("worker-spawned"))
        .map(|log| log.lines().count())
        .unwrap_or(0)
}

fn dream_runs(store: &Store) -> Vec<RunRow> {
    store
        .recent_runs(50)
        .unwrap()
        .into_iter()
        .filter(|run| run.kind == "memory_dream")
        .collect()
}

fn audit(store: &Store, action: &str) -> Vec<AuditRecord> {
    store
        .recent_audit(200)
        .unwrap()
        .into_iter()
        .filter(|row| row.action == action)
        .collect()
}

fn marker(store: &Store, username: &str, session: &Session) -> Option<String> {
    store
        .meta_get(&format!("memory.dream.{username}.{}", session.id.as_str()))
        .unwrap()
}

/// The user's candidates a dream staged.
fn staged(store: &Store, username: &str) -> usize {
    store
        .pending_candidates_for_user(username)
        .unwrap()
        .into_iter()
        .filter(|candidate| candidate.source == "dream")
        .count()
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// One tick, then long enough for a started child to show: no worker was
/// launched, none took a pool slot, and nothing of a pass was written.
#[cfg(unix)]
async fn tick_and_expect_nothing(rt: &Runtime, store: &Store, root: &Path, session: &Session) {
    rt.dream_auto_tick();
    let mut slot_taken = false;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        slot_taken |= rt.live_worker_count() > 0;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(spawns(root), 0, "the tick launched a dream child");
    assert!(!slot_taken, "a dream child took a pool slot");
    assert!(dream_runs(store).is_empty(), "{:?}", dream_runs(store));
    assert!(
        audit(store, "dream.auto").is_empty(),
        "{:?}",
        audit(store, "dream.auto")
    );
    assert!(audit(store, "memory.dream").is_empty());
    assert!(marker(store, &session.username, session).is_none());
    assert_eq!(staged(store, &session.username), 0);
}

/// Auto on: the maintenance tick finds the idle session by itself and runs
/// exactly one pass — the command's marker, `runs` row and staged
/// candidate, plus one `dream.auto` row — and the ticks after it do
/// nothing. Nothing is accepted.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_idle_session_is_dreamed_once_by_the_maintenance_tick() {
    let _turns = ONE_PASS_AT_A_TIME.lock().await;
    let (rt, store, rec, session, root) = dream_runtime("once", DREAM_FACT, "done", |_, _| {});
    let maintenance = tokio::spawn({
        let rt = rt.clone();
        async move { rt.run_maintenance(Duration::from_millis(200)).await }
    });
    wait_until("the automatic pass", || {
        audit(&store, "dream.auto").len() == 1
    })
    .await;
    // Several more ticks while the loop runs: the marker holds the session.
    tokio::time::sleep(Duration::from_millis(900)).await;
    maintenance.abort();

    assert_eq!(spawns(&root), 1, "the session was dreamed more than once");
    let runs = dream_runs(&store);
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].status, "succeeded");
    assert_eq!(runs[0].ref_id.as_deref(), Some(session.id.as_str()));
    assert_eq!(
        marker(&store, OPERATOR_USER, &session),
        Some(session.updated_ms.to_string())
    );
    let rows = audit(&store, "dream.auto");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].username, OPERATOR_USER);
    assert_eq!(rows[0].role, ADMIN_ROLE);
    assert_eq!(rows[0].subject, session.id.as_str());
    assert!(
        rows[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("succeeded: 1 candidate(s)")),
        "{rows:?}"
    );
    // The command's own audit row is not written for an automatic pass.
    assert!(audit(&store, "memory.dream").is_empty());
    let candidates = store.pending_candidates_for_user(OPERATOR_USER).unwrap();
    assert_eq!(candidates.len(), 1, "{candidates:?}");
    assert_eq!(candidates[0].source, "dream");
    assert_eq!(
        candidates[0].text,
        "The staging server is staging.example.com"
    );
    // Staged only: stable memory did not change.
    assert!(
        rt.memory_store(OPERATOR_USER)
            .unwrap()
            .entries()
            .unwrap()
            .is_empty()
    );
    assert_eq!(rt.live_worker_count(), 0, "the child outlived the pass");
    assert!(
        !rec.events()
            .iter()
            .any(|event| matches!(event, AgentEvent::Error { .. })),
        "{:?}",
        rec.events()
    );
}

/// Auto off: an eligible idle session is left alone — the command stays
/// the only trigger.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn auto_off_runs_nothing() {
    let _turns = ONE_PASS_AT_A_TIME.lock().await;
    let (rt, store, _rec, session, root) =
        dream_runtime("auto-off", DREAM_FACT, "done", |cfg, _| {
            cfg.memory.dream.auto = false
        });
    tick_and_expect_nothing(&rt, &store, &root, &session).await;
}

/// `[memory.dream] enabled = false` wins over `auto`.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_disabled_dream_runs_nothing_however_auto_is_set() {
    let _turns = ONE_PASS_AT_A_TIME.lock().await;
    let (rt, store, _rec, session, root) =
        dream_runtime("disabled", DREAM_FACT, "done", |cfg, _| {
            cfg.memory.dream.enabled = false
        });
    tick_and_expect_nothing(&rt, &store, &root, &session).await;
}

/// A user whose budget window is spent gets no pass: the B15c gate holds
/// for a pass nobody asked for.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_spent_budget_gets_no_pass() {
    let _turns = ONE_PASS_AT_A_TIME.lock().await;
    let (rt, store, _rec, session, root) =
        dream_runtime("budget", DREAM_FACT, "done", |cfg, store| {
            cfg.budgets.daily_tokens = Some(1_000);
            // The operator's saved window, as a previous daemon left it: today,
            // with the token cap already reached.
            let spent = BudgetState {
                day: day_key(ka_agent_core::now_ms()),
                spent_usd: 0.0,
                spent_tokens: 1_000,
                daily_usd_cap: None,
                daily_token_cap: Some(1_000),
            };
            store
                .meta_set("budget", &serde_json::to_string(&spent).unwrap())
                .unwrap();
        });
    assert_eq!(
        rt.budget_verdict_for(OPERATOR_USER),
        BudgetVerdict::Exceeded
    );
    tick_and_expect_nothing(&rt, &store, &root, &session).await;
}

/// The command and the tick run the same pass. A manual `/memory dream`
/// writes the command's own audit row beside the shared marker, `runs` row
/// and staged candidate — and the tick after it finds nothing to do.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_command_pass_leaves_the_tick_nothing_to_do() {
    let _turns = ONE_PASS_AT_A_TIME.lock().await;
    let (rt, store, _rec, session, root) =
        dream_runtime("manual-first", DREAM_FACT, "done", |_, _| {});
    let report = rt.run_dream_for(&Principal::operator()).await.unwrap();
    assert_eq!(report.session.as_deref(), Some(session.id.as_str()));
    assert_eq!(report.candidates, 1);
    assert_eq!(report.duplicates, 0);
    assert_eq!(audit(&store, "memory.dream").len(), 1);
    assert!(audit(&store, "dream.auto").is_empty());
    let runs = dream_runs(&store);
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].status, "succeeded");
    assert_eq!(
        marker(&store, OPERATOR_USER, &session),
        Some(session.updated_ms.to_string())
    );
    assert_eq!(staged(&store, OPERATOR_USER), 1);

    // The session is processed: the tick launches nothing and records nothing.
    rt.dream_auto_tick();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(spawns(&root), 1, "the tick dreamed a processed session");
    assert_eq!(dream_runs(&store).len(), 1);
    assert!(audit(&store, "dream.auto").is_empty());
}

/// The pass needs a pool slot. While the only slot is taken (here by a
/// slow scout) the tick starts nothing and records no failure; the first
/// tick with room dreams the session.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_full_pool_starts_no_pass_and_records_no_failure() {
    let _turns = ONE_PASS_AT_A_TIME.lock().await;
    let steps = &format!(r#"{{"sleep_ms": 1500}}, {DREAM_FACT}"#);
    let (rt, store, _rec, session, root) = dream_runtime("pool", steps, "done", |cfg, _| {
        cfg.runtime.max_workers = 1;
        cfg.scout.enabled = true;
        cfg.scout.timeout_secs = 30;
    });
    let scout = tokio::spawn({
        let rt = rt.clone();
        async move { rt.run_scout(&Principal::operator(), "slow question").await }
    });
    wait_until("the scout to hold the pool", || rt.live_worker_count() == 1).await;
    rt.dream_auto_tick();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        spawns(&root),
        1,
        "the tick launched a child beside a full pool"
    );
    assert!(dream_runs(&store).is_empty(), "{:?}", dream_runs(&store));
    assert!(
        audit(&store, "dream.auto").is_empty(),
        "{:?}",
        audit(&store, "dream.auto")
    );
    assert!(marker(&store, OPERATOR_USER, &session).is_none());
    assert_eq!(rt.live_worker_count(), 1, "still the scout alone");

    scout.await.unwrap().unwrap();
    assert_eq!(rt.live_worker_count(), 0);
    rt.dream_auto_tick();
    wait_until("the pass with room", || {
        audit(&store, "dream.auto").len() == 1
    })
    .await;
    let runs = dream_runs(&store);
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].status, "succeeded");
    assert_eq!(spawns(&root), 2);
}

/// A pass that fails writes no marker: its run row says failed and its
/// audit row says why. The session then waits out the retry window — the
/// next tick starts nothing — and a later one starts a second pass.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_pass_leaves_the_session_eligible() {
    let _turns = ONE_PASS_AT_A_TIME.lock().await;
    let (rt, store, _rec, session, _root) =
        dream_runtime("retry", r#"{"text": "cut short"}"#, "error", |_, _| {});
    rt.dream_auto_tick();
    wait_until("the failed pass", || audit(&store, "dream.auto").len() == 1).await;
    let first = dream_runs(&store);
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0].status, "failed");
    assert_eq!(first[0].ref_id.as_deref(), Some(session.id.as_str()));
    assert!(
        audit(&store, "dream.auto")[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("failed: ")),
        "{:?}",
        audit(&store, "dream.auto")
    );
    assert!(marker(&store, OPERATOR_USER, &session).is_none());
    assert_eq!(staged(&store, OPERATOR_USER), 0);

    // Inside the retry window: nothing starts, nothing is written.
    rt.dream_auto_tick();
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        audit(&store, "dream.auto").len(),
        1,
        "a failed pass was retried at once"
    );
    assert_eq!(dream_runs(&store).len(), 1);

    // The window over (the stamp backdated): the second pass.
    store
        .meta_set(
            &format!(
                "memory.dream.failed.{OPERATOR_USER}.{}",
                session.id.as_str()
            ),
            "0",
        )
        .unwrap();
    rt.dream_auto_tick();
    wait_until("the second pass", || audit(&store, "dream.auto").len() == 2).await;
    let runs = dream_runs(&store);
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert!(
        runs.iter().all(|run| run.status == "failed"
            && run.ref_id.as_deref() == Some(session.id.as_str())),
        "{runs:?}"
    );
    assert!(marker(&store, OPERATOR_USER, &session).is_none());
}

/// One automatic child per daemon. While the first user's pass runs a tick
/// starts nothing — not even for a second user whose session is eligible
/// too — and the tick after it dreams that user.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn one_pass_at_a_time_a_second_user_waits_for_a_later_tick() {
    let _turns = ONE_PASS_AT_A_TIME.lock().await;
    let root = fresh_root("two-users");
    // The child sleeps before it answers, so the first pass is still
    // running when the second tick fires.
    let port = scenario_port(
        &root,
        &format!(r#"{{"sleep_ms": 1500}}, {DREAM_FACT}"#),
        "done",
    );
    let store = Arc::new(Store::open(&root.join("state.db")).unwrap());
    let op_session = seed_idle_session(&store, OPERATOR_USER, ADMIN_ROLE, root.join("ws"), 6);
    let ana = Principal::new("ana", "member");
    let ana_session = seed_idle_session(
        &store,
        &ana.username,
        &ana.role,
        root.join("users/ana/workspace"),
        6,
    );
    let rec = Arc::new(Recorder::default());
    let mut cfg = DaemonConfig {
        workspace: root.join("ws"),
        sandbox: "off".into(),
        roles: vec![RoleSpec {
            name: "member".into(),
            mode: "readonly".into(),
            allow: vec!["read".into()],
            ..RoleSpec::default()
        }],
        ..DaemonConfig::default()
    };
    cfg.memory.dream.enabled = true;
    cfg.memory.dream.auto = true;
    cfg.memory.dream.min_turns = 3;
    cfg.memory.dream.timeout_secs = 30;
    let rt = Runtime::new(
        cfg,
        Paths::new(root.clone()),
        Arc::clone(&store),
        port,
        Arc::clone(&rec) as Arc<dyn Surface>,
    )
    .unwrap();
    // Her conversational state adopts the seeded session.
    rt.ensure_user_state(&ana).unwrap();

    rt.dream_auto_tick();
    rt.dream_auto_tick();
    wait_until("the first pass", || audit(&store, "dream.auto").len() == 1).await;
    // A child the second tick wrongly started would have finished with the
    // first: both sleep the same 1.5 s before answering.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(dream_runs(&store).len(), 1, "a pass ran beside the first");
    assert_eq!(audit(&store, "dream.auto").len(), 1);
    assert_eq!(rt.live_worker_count(), 0);
    assert!(marker(&store, &ana.username, &ana_session).is_none());
    assert_eq!(staged(&store, &ana.username), 0);

    rt.dream_auto_tick();
    wait_until("the second user's pass", || {
        audit(&store, "dream.auto").len() == 2
    })
    .await;
    let runs = dream_runs(&store);
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert!(runs.iter().all(|run| run.status == "succeeded"), "{runs:?}");
    for (who, session) in [(&Principal::operator(), &op_session), (&ana, &ana_session)] {
        assert_eq!(
            marker(&store, &who.username, session),
            Some(session.updated_ms.to_string()),
            "{}'s session was not processed",
            who.username
        );
        assert_eq!(staged(&store, &who.username), 1, "{}", who.username);
    }
    assert_eq!(rt.live_worker_count(), 0);
}

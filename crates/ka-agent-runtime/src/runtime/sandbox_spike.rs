//! The D11 re-measurement (ADR-0003): what `runtime.sandbox_engine` costs
//! per worker — startup and steady-state memory — measured on a RELEASE
//! build of the binary the daemon ships, through the production spawn path
//! ([`Runtime::worker_command`]).
//!
//! Not part of the suite: it needs `KA_SPIKE_BIN` and prints a table
//! instead of asserting.
//!
//! ```sh
//! cargo build --release -p ka-agent --target-dir target/spike
//! KA_SPIKE_BIN=$PWD/target/spike/release/ka-agent \
//!   cargo test -p ka-agent-runtime --lib sandbox_spike -- --ignored --nocapture
//! ```

//! The D11 gates: the sandbox may default on only when startup costs at
//! most 2x and memory at most +10 %.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use ka_agent_core::{DaemonConfig, OPERATOR_USER};
use ka_agent_port::{KaPort, PortSession, StrandSelector, WorkerEnv, WorkerPort};
use ka_agent_store::Store;

use super::Runtime;
use crate::{Envelope, Paths, Surface};

/// Workers per run (the ADR's N).
const WORKERS: usize = 8;

/// How long a spawned worker idles before its memory is read.
const SETTLE: std::time::Duration = std::time::Duration::from_secs(4);

/// Startup overhead the D11 gate allows, as a ratio of the bare run.
const STARTUP_GATE: f64 = 2.0;

/// Memory overhead the D11 gate allows, as a ratio of the bare run.
const MEMORY_GATE: f64 = 1.10;

struct Recorder;

impl Surface for Recorder {
    fn emit(&self, _env: &Envelope) {}
}

struct Sample {
    /// `open` latencies in ms, in spawn order.
    open_ms: Vec<u128>,
    /// Sum of every worker tree's resident memory, MiB.
    rss_mib: f64,
}

impl Sample {
    fn open_min(&self) -> u128 {
        self.open_ms.iter().copied().min().unwrap_or(0)
    }

    fn open_max(&self) -> u128 {
        self.open_ms.iter().copied().max().unwrap_or(0)
    }

    /// The median `open` latency (the sorted middle of an even count is
    /// the lower middle).
    fn open_med(&self) -> u128 {
        let mut sorted = self.open_ms.clone();
        sorted.sort_unstable();
        sorted.get(sorted.len() / 2).copied().unwrap_or(0)
    }

    /// Resident memory per worker tree.
    fn per_engine_mib(&self) -> f64 {
        self.rss_mib / WORKERS as f64
    }
}

/// Sum of `VmRSS` over every process whose process group is one of
/// `pgids` (Linux `/proc`). A worker's tree — the worker itself, and under
/// a sandbox the supervisors in front of it — shares the group the port
/// gave it.
fn group_rss_mib(pgids: &[u32]) -> f64 {
    let mut total = 0.0f64;
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return total;
    };
    for entry in entries.flatten() {
        // Only process entries carry a numeric name.
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|s| s.parse::<u32>().is_ok())
        {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // `pid (comm) state ppid pgrp …` — `comm` may contain spaces, so
        // the fields are read after its closing parenthesis.
        let Some((_, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let pgrp = rest
            .split_whitespace()
            .nth(2)
            .and_then(|f| f.parse::<u32>().ok());
        if !pgrp.is_some_and(|p| pgids.contains(&p)) {
            continue;
        }
        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let rss = status.lines().find_map(|line| {
            line.strip_prefix("VmRSS:")
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|kib| kib.parse::<f64>().ok())
        });
        if let Some(kib) = rss {
            total += kib / 1024.0;
        }
    }
    total
}

/// Spawn `WORKERS` idle workers on one fresh root and measure them. Every
/// directory a worker uses sits inside the user root, as `prepare_open`
/// arranges in production — the engine sandbox binds exactly that tree.
async fn measure(tag: &str, bin: &std::path::Path, sandbox: bool) -> Sample {
    let root = std::env::temp_dir().join(format!("ka-spike-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let scenario = root.join("scenario.json");
    std::fs::write(
        &scenario,
        r#"{"steps": [{"text": "ok"}], "stop": "done", "cost_usd": 0.0, "tokens": 0}"#,
    )
    .unwrap();
    let store = Arc::new(Store::open(&root.join("state.db")).unwrap());
    let mut cfg = DaemonConfig {
        workspace: root.join("ws"),
        sandbox: "off".into(),
        ..DaemonConfig::default()
    };
    cfg.runtime.sandbox_engine = sandbox;
    let rt = Runtime::new(
        cfg,
        Paths::new(root.clone()),
        store,
        WorkerPort {
            binary: bin.to_path_buf(),
            scenario_override: Some(scenario),
        },
        Arc::new(Recorder),
    )
    .unwrap();
    let user_root = rt.sh.paths.user_root(OPERATOR_USER);
    for dir in ["home", "ka", "state", "cache", "ws"] {
        std::fs::create_dir_all(user_root.join(dir)).unwrap();
    }
    let mut sessions: Vec<Arc<PortSession>> = Vec::new();
    let mut open_ms = Vec::new();
    for _ in 0..WORKERS {
        let (binary, worker_args) = rt.worker_command(OPERATOR_USER);
        let req = ka_agent_port::OpenRequest {
            workspace: user_root.join("ws"),
            strand: StrandSelector::New,
            model: Some("scen/m".to_string()),
            mode: Some("readonly".to_string()),
            engine_layer_toml: None,
            env: WorkerEnv {
                home: user_root.join("home"),
                data_dir: user_root.join("ka"),
                state_dir: user_root.join("state"),
                cache_dir: user_root.join("cache"),
                agent_data_root: user_root.clone(),
                ..ka_agent_port::WorkerEnv::default()
            },
            binary,
            worker_args,
            scenario: None,
            auto_allow: Vec::new(),
        };
        let started = std::time::Instant::now();
        let session =
            tokio::time::timeout(std::time::Duration::from_secs(60), rt.sh.port.open(req))
                .await
                .unwrap_or_else(|_| panic!("{tag}: a worker did not become ready in 60 s"))
                .unwrap_or_else(|e| panic!("{tag}: open failed: {e}"));
        open_ms.push(started.elapsed().as_millis());
        sessions.push(Arc::new(session));
    }
    tokio::time::sleep(SETTLE).await;
    let mut pgids: Vec<u32> = Vec::new();
    for session in &sessions {
        if let Some(pid) = session.pid().await {
            pgids.push(pid);
        }
    }
    assert_eq!(
        pgids.len(),
        WORKERS,
        "{tag}: a worker died before the settle"
    );
    let rss_mib = group_rss_mib(&pgids);
    for session in &sessions {
        session.kill().await;
    }
    let _ = std::fs::remove_dir_all(&root);
    Sample { open_ms, rss_mib }
}

/// The ADR-0003 table on a release binary, and the D11 verdict. Prints;
/// never asserts on the numbers.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement of a release binary: set KA_SPIKE_BIN to one"]
async fn sandbox_engine_overhead() {
    let Ok(bin) = std::env::var("KA_SPIKE_BIN") else {
        eprintln!("KA_SPIKE_BIN is not set — build a release binary and point it there");
        return;
    };
    let bin = std::path::PathBuf::from(bin);
    assert!(
        bin.is_absolute() && bin.is_file(),
        "KA_SPIKE_BIN must be an absolute path"
    );

    let bare = measure("bare", &bin, false).await;
    let bwrap = measure("bwrap", &bin, true).await;

    let startup = bwrap.open_med() as f64 / bare.open_med().max(1) as f64;
    let memory = bwrap.per_engine_mib() / bare.per_engine_mib();
    let gates = startup <= STARTUP_GATE && memory <= MEMORY_GATE;
    println!(
        "| run | open min/med/max (ms) | steady RSS, {WORKERS} workers | per engine |\n\
         | --- | --- | --- | --- |\n\
         | bare | {} / {} / {} | {:.1} MiB | {:.1} MiB |\n\
         | bwrap | {} / {} / {} | {:.1} MiB | {:.1} MiB |",
        bare.open_min(),
        bare.open_med(),
        bare.open_max(),
        bare.rss_mib,
        bare.per_engine_mib(),
        bwrap.open_min(),
        bwrap.open_med(),
        bwrap.open_max(),
        bwrap.rss_mib,
        bwrap.per_engine_mib(),
    );
    println!(
        "startup {:.1}x (gate ≤ {STARTUP_GATE}x) · memory {:+.0} % (gate ≤ +{:.0} %) → D11 {}",
        startup,
        (memory - 1.0) * 100.0,
        (MEMORY_GATE - 1.0) * 100.0,
        if gates { "PASSES" } else { "FAILS" },
    );
}

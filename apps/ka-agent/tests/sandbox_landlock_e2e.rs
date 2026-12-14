//! The engine's shell sandbox on the Landlock backend — a Linux host with
//! neither bubblewrap nor firejail — against ka 0.14's
//! `protect_git_internals`. There the engine refuses every sandboxed shell
//! call in a git repository ("landlock cannot enforce
//! protect_git_internals"); the layer Ka Agent composes opts out, so bash
//! keeps working. The real `ka-agent __worker` runs the turn, with the
//! scripted speaker standing in for the model.
//!
//! Backend detection resolves once per process from `PATH`, so the parent
//! test re-runs this binary with a `PATH` of only `sh` and `git`: detection
//! falls through to Landlock there, and in the worker it spawns (which
//! inherits the environment).

#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::time::Duration;

use ka_agent_port::KaPort;
use ka_agent_port::port::{OpenRequest, PortEvent, StrandSelector, WorkerEnv, WorkerPort};

const CHILD: &str = "KA_AGENT_TEST_LANDLOCK_CHILD";
const CHILD_TEST: &str = "child_bash_runs_in_a_git_repository";
const EVENT_TIMEOUT: Duration = Duration::from_secs(60);

/// Where `name` resolves on this process's `PATH`.
fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(name))
            .find(|full| full.is_file())
    })
}

/// The first bash call's output, as the runtime sees it.
#[derive(Debug)]
struct BashOutput {
    excerpt: String,
    is_error: bool,
}

#[test]
fn landlock_shell_keeps_working_in_a_git_repository() {
    let root = std::env::temp_dir().join(format!("ka-landlock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // `sh` for the sandbox's `sh -c`, `git` for the engine's own calls —
    // and no `bwrap`, no `firejail`.
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["sh", "git"] {
        if let Some(found) = find_on_path(name) {
            std::os::unix::fs::symlink(found, bin.join(name)).unwrap();
        }
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", CHILD_TEST, "--nocapture"])
        .env("PATH", &bin)
        .env(CHILD, "1")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&root);
    assert!(out.status.success(), "the landlock child failed:\n{text}");
    if let Some(line) = text.lines().find(|line| line.contains("skip:")) {
        eprintln!("landlock contract not exercised: {line}");
    }
}

/// Runs only under the parent's private `PATH`; a plain `cargo test` pass
/// of this binary sees bubblewrap (or no backend) and would prove nothing.
#[tokio::test]
async fn child_bash_runs_in_a_git_repository() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    if ka_sandbox::detect_tool() != Some(ka_sandbox::Tool::Landlock) {
        eprintln!("skip: landlock is not the fallback backend on this kernel");
        return;
    }
    let root = std::env::temp_dir().join(format!("ka-landlock-child-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for dir in ["home", "ka", "state", "cache"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let ws = root.join("ws");
    // A directory is all the sandbox checks: "a protectable `.git`
    // directory sits under the roots".
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    let scenario = root.join("scen.json");
    std::fs::write(
        &scenario,
        r#"{"steps":[{"call":{"tool":"bash","args":{"command":"echo landlock-ok"}}},{"text":"done"}]}"#,
    )
    .unwrap();

    // What the daemon composes for `sandbox = "fs"` on this host.
    let cfg = ka_agent_core::DaemonConfig {
        sandbox: "fs".into(),
        ..Default::default()
    };
    let no_secret = |_: &str| -> Result<String, String> { Err("no secrets in a test".into()) };
    let layer = ka_agent_port::engine_layer::compose(&cfg, None, &no_secret)
        .unwrap()
        .expect("a layer");
    let composed: toml::Value = toml::from_str(&layer).unwrap();
    assert_eq!(
        composed["sandbox"]["protect_git_internals"].as_bool(),
        Some(false),
        "{layer}"
    );
    let out = bash_output(&root, &ws, &scenario, layer).await;
    assert!(
        !out.is_error,
        "the composed layer keeps the shell working: {out:?}"
    );
    assert!(out.excerpt.contains("landlock-ok"), "{out:?}");

    // The engine's own default on this backend: refused, naming the flag.
    let strict = "[sandbox]\nmode = \"fs\"\nprotect_git_internals = true\n".to_string();
    let out = bash_output(&root, &ws, &scenario, strict).await;
    assert!(out.is_error, "{out:?}");
    assert!(out.excerpt.contains("protect_git_internals"), "{out:?}");

    let _ = std::fs::remove_dir_all(&root);
}

async fn bash_output(root: &Path, ws: &Path, scenario: &Path, layer: String) -> BashOutput {
    let req = OpenRequest {
        workspace: ws.to_path_buf(),
        strand: StrandSelector::New,
        model: None,
        mode: None,
        engine_layer_toml: Some(layer),
        env: WorkerEnv {
            home: root.join("home"),
            data_dir: root.join("ka"),
            state_dir: root.join("state"),
            cache_dir: root.join("cache"),
            agent_data_root: root.to_path_buf(),
            ..Default::default()
        },
        binary: PathBuf::from(env!("CARGO_BIN_EXE_ka-agent")),
        worker_args: vec!["__worker".to_string()],
        scenario: Some(scenario.to_path_buf()),
        auto_allow: vec!["bash".to_string()],
    };
    let port = WorkerPort {
        binary: PathBuf::new(),
        scenario_override: None,
    };
    let session = port.open(req).await.expect("open session");
    let mut rx = session.take_events();
    session
        .submit("run it".to_string(), Vec::new(), Vec::new())
        .await
        .unwrap();
    let mut started = false;
    let mut out: Option<BashOutput> = None;
    loop {
        let Some(ev) = tokio::time::timeout(EVENT_TIMEOUT, rx.recv())
            .await
            .expect("event within timeout")
        else {
            break;
        };
        match ev {
            PortEvent::Ask {
                ask_id, options, ..
            } => {
                let allow = options.iter().position(|o| o == "allow").unwrap_or(0);
                session.answer(ask_id, allow).await.unwrap();
            }
            PortEvent::TurnStarted => started = true,
            PortEvent::CallOutput {
                tool,
                excerpt,
                is_error,
                ..
            } if tool == "bash" && out.is_none() => {
                out = Some(BashOutput { excerpt, is_error });
            }
            PortEvent::EngineClosed => break,
            PortEvent::Idle if started => break,
            _ => {}
        }
    }
    let _ = session.close().await;
    out.expect("the bash call produced output")
}

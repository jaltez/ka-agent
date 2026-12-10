//! Operator hooks (plan 2.7): agent events spawn `sh -c <command>` with
//! the envelope on stdin, `KA_HOOK_EVENT` and `KA_HOOK_SUMMARY` in the env,
//! cwd = the workspace, killed — in the daemon together with every process
//! it started — at the declared timeout. Hooks observe; they never block the
//! runtime (bounded queue, at most four in flight). A private (incognito)
//! conversation's events never reach a hook: what the operator said there
//! leaves the process only toward the engine.

use std::sync::Arc;
use std::time::Duration;

use ka_agent_core::config::{AGENT_HOOK_EVENTS, HookSpec};
use tokio::sync::{Semaphore, mpsc};

use crate::event::{AgentEvent, Envelope};
use crate::surface::Surface;

/// In-flight ceiling and queue depth: a hook that wedges must never grow
/// the runtime's memory or delay an event fan-out.
const MAX_IN_FLIGHT: usize = 4;
const QUEUE_DEPTH: usize = 64;

/// How long a hook may run when its `timeout_secs` is unset.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// The agent event a hook may subscribe to, when this envelope maps to one.
fn event_name(ev: &AgentEvent) -> Option<&'static str> {
    match ev {
        AgentEvent::Inbound { .. } => Some("message_received"),
        AgentEvent::TurnFinished { .. } => Some("turn_finished"),
        AgentEvent::Approval { .. } => Some("approval_requested"),
        AgentEvent::ApprovalSettled { .. } => Some("approval_settled"),
        AgentEvent::Reminder { .. } => Some("reminder_fired"),
        AgentEvent::CronFinished { .. } => Some("cron_finished"),
        AgentEvent::Session { status } if status == "Paused" => Some("session_paused"),
        AgentEvent::MemoryProposal { .. } => Some("memory_proposed"),
        _ => None,
    }
}

/// A one-line human digest for `KA_HOOK_SUMMARY`.
fn summary(ev: &AgentEvent) -> String {
    let text = match ev {
        AgentEvent::Inbound { text, .. } => text.clone(),
        AgentEvent::TurnFinished { text, stop, .. } => format!("{stop}: {text}"),
        AgentEvent::Approval { question, .. } => question.clone(),
        AgentEvent::ApprovalSettled { id, status } => format!("{id} {status}"),
        AgentEvent::Reminder { text, .. } => text.clone(),
        AgentEvent::CronFinished { id, status } => format!("{id} {status}"),
        AgentEvent::Session { status } => status.clone(),
        AgentEvent::MemoryProposal { text, .. } => text.clone(),
        other => format!("{other:?}"),
    };
    let line = text.lines().next().unwrap_or("");
    line.chars().take(200).collect()
}

/// A sample of one agent hook event, in exactly the shape the daemon
/// sends it: `ka-agent hooks test <event>` feeds this to the matching
/// hooks, so a script that reads one field is tested against the field it
/// will really get. `None` for any other name.
pub fn synthetic(event: &str) -> Option<AgentEvent> {
    match event {
        "message_received" => Some(AgentEvent::Inbound {
            source: "console".into(),
            text: "hello — a test message".into(),
        }),
        "turn_finished" => Some(AgentEvent::TurnFinished {
            stop: "done".into(),
            cost_usd: 0.0,
            tokens: 0,
            ms: 1200,
            text: "a finished answer".into(),
        }),
        "approval_requested" => Some(AgentEvent::Approval {
            id: "appr_1933a1b2c-00-1a2b3c4d".into(),
            question: "run `ls`?".into(),
            detail: Some("a test approval".into()),
            options: vec!["allow".into(), "always".into(), "deny".into()],
            expires_at_ms: ka_agent_core::now_ms() + 900_000,
        }),
        "approval_settled" => Some(AgentEvent::ApprovalSettled {
            id: "appr_1933a1b2c-00-1a2b3c4d".into(),
            status: "Approved".into(),
        }),
        "reminder_fired" => Some(AgentEvent::Reminder {
            id: "task_1933a1b2c-00-1a2b3c4d".into(),
            text: "stretch".into(),
        }),
        "cron_finished" => Some(AgentEvent::CronFinished {
            id: "task_1933a1b2c-00-1a2b3c4d".into(),
            status: "done".into(),
        }),
        "session_paused" => Some(AgentEvent::Session {
            status: "Paused".into(),
        }),
        "memory_proposed" => Some(AgentEvent::MemoryProposal {
            id: "mem_1933a1b2c-00-1a2b3c4d".into(),
            text: "prefers concise answers".into(),
        }),
        _ => None,
    }
}

/// What one hook run produced: what the daemon logs and `ka-agent hooks
/// test` prints. The streams are capped at their first 1 KiB.
#[derive(Debug, Clone, Default)]
pub struct HookOutcome {
    /// The hook's exit code; `None` when it was killed at the timeout or
    /// died by a signal.
    pub exit: Option<i32>,
    /// Killed at the timeout.
    pub timed_out: bool,
    /// The command could not start, or its output could not be collected.
    pub spawn_error: Option<String>,
    pub stdout: String,
    pub stderr: String,
}

impl HookOutcome {
    fn first(b: &[u8]) -> String {
        String::from_utf8_lossy(b).chars().take(1024).collect()
    }

    /// The daemon's log line for this run; `None` for a hook that exited
    /// 0 and said nothing.
    pub fn log_line(&self, command: &str, timeout: Duration) -> Option<String> {
        if let Some(e) = &self.spawn_error {
            return Some(format!("hooks: cannot run {command:?}: {e}"));
        }
        if self.timed_out {
            return Some(format!("hooks: {command:?} timed out after {timeout:?}"));
        }
        let stdout = self.stdout.trim_end();
        let stderr = self.stderr.trim_end();
        if stdout.is_empty() && stderr.is_empty() && self.exit == Some(0) {
            return None;
        }
        let code = match self.exit {
            Some(code) => code.to_string(),
            None => "signal".to_string(),
        };
        let mut line = format!("hooks: {command} (exit {code})");
        if !stdout.is_empty() {
            line.push_str(&format!(": {stdout}"));
        }
        if !stderr.is_empty() {
            line.push_str(&format!(" [stderr] {stderr}"));
        }
        Some(line)
    }
}

/// The hook's own timeout: its `timeout_secs` (config already bounds it
/// to 1..=60), else the runner's default.
fn timeout_of(spec: &HookSpec) -> Duration {
    spec.timeout_secs
        .map_or(DEFAULT_TIMEOUT, |s| Duration::from_secs(s.clamp(1, 60)))
}

/// Run one hook the way the daemon runs it — the one runner both the
/// fan-out and `ka-agent hooks test` call, so a test exercises the real
/// stdin envelope, environment, working directory and timeout.
///
/// `own_group` puts the hook in its own process group, so the timeout can
/// kill everything it started; the daemon wants that, a terminal running
/// `hooks test` does not (a Ctrl-C there must still reach the hook).
pub async fn run_hook(
    spec: &HookSpec,
    env: &Envelope,
    cwd: &std::path::Path,
    own_group: bool,
) -> HookOutcome {
    let timeout = timeout_of(spec);
    let payload = serde_json::to_string(env).unwrap_or_default();
    let mut cmd = if cfg!(windows) {
        let mut c = tokio::process::Command::new("cmd");
        c.args(["/C", &spec.command]);
        c
    } else {
        let mut c = tokio::process::Command::new("sh");
        c.args(["-c", &spec.command]);
        c
    };
    cmd.current_dir(if cwd.is_dir() {
        cwd
    } else {
        std::path::Path::new(".")
    })
    .env("KA_HOOK_EVENT", spec.on.clone())
    .env("KA_HOOK_SUMMARY", summary(&env.ev))
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true);
    #[cfg(unix)]
    if own_group {
        use std::os::unix::process::CommandExt as _;
        cmd.as_std_mut().process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return HookOutcome {
                spawn_error: Some(e.to_string()),
                ..HookOutcome::default()
            };
        }
    };
    let pid = child.id();
    // The stdin write sits inside the timeout too: a hook that never
    // reads a payload larger than the pipe must not outlive its limit.
    let run = async {
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt as _;
            // A hook that exits without reading stdin closes the pipe:
            // ordinary, not a failure.
            let _ = stdin.write_all(payload.as_bytes()).await;
        }
        child.wait_with_output().await
    };
    match tokio::time::timeout(timeout, run).await {
        Ok(Ok(out)) => HookOutcome {
            exit: out.status.code(),
            stdout: HookOutcome::first(&out.stdout),
            stderr: HookOutcome::first(&out.stderr),
            ..HookOutcome::default()
        },
        Ok(Err(e)) => HookOutcome {
            spawn_error: Some(e.to_string()),
            ..HookOutcome::default()
        },
        Err(_) => {
            // Windows walks the child tree itself; elsewhere only the
            // group leader's pid names a group to kill.
            if (cfg!(windows) || own_group)
                && let Some(pid) = pid
            {
                let _ = ka_agent_port::kill_process_tree(pid);
            }
            HookOutcome {
                timed_out: true,
                ..HookOutcome::default()
            }
        }
    }
}

pub struct HookSurface {
    hooks: Vec<HookSpec>,
    workspace: std::path::PathBuf,
    tx: mpsc::Sender<(usize, Arc<Envelope>)>,
}

impl HookSurface {
    /// Build the surface and its worker task (one per host; cheap).
    pub fn start(hooks: Vec<HookSpec>, workspace: std::path::PathBuf) -> Arc<Self> {
        let hooks: Vec<HookSpec> = hooks
            .into_iter()
            .filter(|h| AGENT_HOOK_EVENTS.contains(&h.on.as_str()))
            .collect();
        let (tx, mut rx) = mpsc::channel::<(usize, Arc<Envelope>)>(QUEUE_DEPTH);
        let sem = Arc::new(Semaphore::new(MAX_IN_FLIGHT));
        let all = hooks.clone();
        let ws = workspace.clone();
        tokio::spawn(async move {
            while let Some((idx, env)) = rx.recv().await {
                let Some(spec) = all.get(idx).cloned() else {
                    continue;
                };
                let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
                    break;
                };
                let cwd = ws.clone();
                tokio::spawn(async move {
                    let out = run_hook(&spec, &env, &cwd, true).await;
                    drop(permit);
                    if let Some(line) = out.log_line(&spec.command, timeout_of(&spec)) {
                        eprintln!("{line}");
                    }
                });
            }
        });
        Arc::new(Self {
            hooks,
            workspace,
            tx,
        })
    }

    pub fn count(&self) -> usize {
        self.hooks.len()
    }
}

impl Surface for HookSurface {
    fn emit(&self, env: &Envelope) {
        // Nothing said in a private conversation leaves through a hook.
        if env.private {
            return;
        }
        let Some(name) = event_name(&env.ev) else {
            return;
        };
        for (idx, h) in self.hooks.iter().enumerate() {
            if h.on != name {
                continue;
            }
            // try_send: a full queue drops the hook run (logged), never the
            // caller.
            if self.tx.try_send((idx, Arc::new(env.clone()))).is_err() {
                eprintln!("hooks: queue full, dropped {} for {name}", h.command);
            }
        }
    }
}

impl std::fmt::Debug for HookSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HookSurface")
            .field("hooks", &self.hooks.len())
            .field("workspace", &self.workspace)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn event_names_map_as_documented() {
        assert_eq!(
            event_name(&AgentEvent::Inbound {
                source: "console".into(),
                text: "x".into()
            }),
            Some("message_received")
        );
        assert_eq!(
            event_name(&AgentEvent::Session {
                status: "Paused".into()
            }),
            Some("session_paused")
        );
        assert_eq!(
            event_name(&AgentEvent::Session {
                status: "Idle".into()
            }),
            None
        );
        assert_eq!(
            summary(&AgentEvent::Approval {
                id: "a".into(),
                question: "run rm?\nsecond line".into(),
                detail: None,
                options: vec![],
                expires_at_ms: 0,
            }),
            "run rm?"
        );
    }

    #[test]
    fn every_agent_event_has_a_sample_of_its_own_shape() {
        for event in AGENT_HOOK_EVENTS {
            let ev = synthetic(event).expect("a sample per documented event");
            assert_eq!(event_name(&ev), Some(*event), "{event}");
        }
        assert!(synthetic("pre_tool_use").is_none());
        assert!(synthetic("nope").is_none());
    }

    #[test]
    fn envelope_carries_the_event_fields_a_hook_reads() {
        let env = Envelope::new(0, synthetic("turn_finished").unwrap());
        let json = serde_json::to_value(&env).unwrap();
        assert_eq!(json["ev"], "turn_finished");
        assert_eq!(json["stop"], "done");
        assert_eq!(json["text"], "a finished answer");
        // A private conversation is marked, everything else carries no
        // extra field.
        assert!(json.get("private").is_none());
        let private = Envelope::new(0, AgentEvent::Note { text: "x".into() }).private(true);
        assert_eq!(
            serde_json::to_value(&private).unwrap()["private"],
            serde_json::Value::Bool(true)
        );
    }

    #[test]
    fn log_lines_name_what_went_wrong() {
        let mut out = HookOutcome {
            spawn_error: Some("no such file or directory".into()),
            ..HookOutcome::default()
        };
        assert_eq!(
            out.log_line("notify.sh", DEFAULT_TIMEOUT).as_deref(),
            Some("hooks: cannot run \"notify.sh\": no such file or directory")
        );
        out.spawn_error = None;
        out.timed_out = true;
        assert_eq!(
            out.log_line("notify.sh", Duration::from_secs(3)).as_deref(),
            Some("hooks: \"notify.sh\" timed out after 3s")
        );
        out.timed_out = false;
        out.exit = Some(1);
        out.stderr = "boom\n".into();
        assert_eq!(
            out.log_line("notify.sh", DEFAULT_TIMEOUT).as_deref(),
            Some("hooks: notify.sh (exit 1) [stderr] boom")
        );
        out.exit = Some(0);
        out.stderr = String::new();
        assert!(out.log_line("notify.sh", DEFAULT_TIMEOUT).is_none());
    }

    fn spec(on: &str, command: &str, timeout_secs: Option<u64>) -> HookSpec {
        HookSpec {
            on: on.into(),
            command: command.into(),
            tool: None,
            timeout_secs,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_is_killed_with_its_children_at_the_timeout() {
        // Never reads stdin, and its child sleeps far past the limit.
        let spec = spec("turn_finished", "sleep 30", Some(1));
        let env = Envelope::new(0, synthetic("turn_finished").unwrap());
        let started = std::time::Instant::now();
        let out = run_hook(&spec, &env, std::path::Path::new("."), true).await;
        assert!(out.timed_out, "{out:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert!(
            out.log_line(&spec.command, timeout_of(&spec))
                .is_some_and(|l| l.contains("timed out"))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_that_ignores_stdin_still_runs_clean() {
        let spec = spec("message_received", "printf '%s' \"$KA_HOOK_SUMMARY\"", None);
        let env = Envelope::new(0, synthetic("message_received").unwrap());
        let out = run_hook(&spec, &env, std::path::Path::new("."), true).await;
        assert_eq!(out.exit, Some(0), "{out:?}");
        assert_eq!(out.stdout, "hello — a test message");
        assert!(!out.timed_out && out.spawn_error.is_none(), "{out:?}");
        assert_eq!(
            out.log_line(&spec.command, DEFAULT_TIMEOUT).as_deref(),
            Some("hooks: printf '%s' \"$KA_HOOK_SUMMARY\" (exit 0): hello — a test message")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_quiet_hook_leaves_no_log_line() {
        let quiet = spec("reminder_fired", "true", None);
        let env = Envelope::new(0, synthetic("reminder_fired").unwrap());
        let out = run_hook(&quiet, &env, std::path::Path::new("."), true).await;
        assert_eq!(out.exit, Some(0), "{out:?}");
        assert!(out.log_line(&quiet.command, DEFAULT_TIMEOUT).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hook_receives_the_envelope_on_stdin() {
        let spec = spec("approval_requested", "head -c 40", Some(5));
        let env = Envelope::new(0, synthetic("approval_requested").unwrap());
        let out = run_hook(&spec, &env, std::path::Path::new("."), true).await;
        assert_eq!(out.exit, Some(0), "{out:?}");
        assert!(out.stdout.starts_with("{\"seq\":"), "{}", out.stdout);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_command_is_the_shells_exit() {
        let spec = spec("reminder_fired", "definitely-not-a-command-ka", None);
        let env = Envelope::new(0, synthetic("reminder_fired").unwrap());
        let out = run_hook(&spec, &env, std::path::Path::new("."), false).await;
        assert_eq!(out.exit, Some(127), "{out:?}");
        assert!(out.stderr.contains("not found"), "{out:?}");
    }

    #[tokio::test]
    async fn a_private_envelope_never_reaches_a_hook() {
        let (tx, mut rx) = mpsc::channel(4);
        let surface = HookSurface {
            hooks: vec![spec("message_received", "true", None)],
            workspace: ".".into(),
            tx,
        };
        let inbound = |text: &str| AgentEvent::Inbound {
            source: "console".into(),
            text: text.into(),
        };
        surface.emit(&Envelope::new(0, inbound("told in private")).private(true));
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        surface.emit(&Envelope::new(1, inbound("hello")));
        let (idx, env) = rx.try_recv().expect("an ordinary message reaches its hook");
        assert_eq!(idx, 0);
        assert!(!env.private);
        assert_eq!(event_name(&env.ev), Some("message_received"));
    }
}

//! `ka-agent notify|ask|hooks` (plan 2.7): the local triggers a script or
//! editor uses to reach the running agent, and hook introspection.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use ka_agent_core::DaemonConfig;
use ka_agent_core::config::{AGENT_HOOK_EVENTS, ENGINE_HOOK_EVENTS};
use ka_agent_runtime::paths::Paths;
use ka_agent_runtime::{Envelope, hooks};

use crate::admin;
use crate::cli::HooksAction;

fn read_text(words: &[String]) -> Result<String, String> {
    let joined = words.join(" ");
    let text = if joined.trim() == "-" {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
            .map_err(|e| format!("stdin: {e}"))?;
        buf
    } else {
        joined
    };
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err("empty text".into());
    }
    if text.len() > 8 * 1024 {
        return Err("text is over 8 KiB".into());
    }
    Ok(text)
}

fn running(paths: &Paths) -> bool {
    admin::is_running(paths)
}

fn fail(msg: impl std::fmt::Display) -> std::process::ExitCode {
    eprintln!("ka-agent: {msg}");
    std::process::ExitCode::FAILURE
}

pub fn notify(text: &[String], _config: PathBuf) -> std::process::ExitCode {
    let paths = Paths::new(Paths::default_root());
    let text = match read_text(text) {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    if !running(&paths) {
        return fail("not running — start it with `ka-agent run` or `ka-agent service install`");
    }
    match admin::request(&paths, &serde_json::json!({"op": "notify", "text": text})) {
        // The daemon's `{"error": …}` replies arrive here as `Err`.
        Ok(_) => std::process::ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}

pub fn ask(
    text: &[String],
    wait: bool,
    background: bool,
    _config: PathBuf,
) -> std::process::ExitCode {
    let paths = Paths::new(Paths::default_root());
    let text = match read_text(text) {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    if !running(&paths) {
        return fail(crate::daemon::not_running_text());
    }
    // A script asking a question wants the answer: without a TTY on
    // stdout (a pipe, a CI job), wait for the turn instead of returning
    // silently (F1). `--wait` is still honored on a terminal.
    let wait = wait || !std::io::IsTerminal::is_terminal(&std::io::stdout());
    let request = serde_json::json!({
        "op": "ask",
        "text": text,
        "background": background,
        "wait": wait,
    });
    // A waiting ask holds its reply for as long as a turn may run; the
    // 3 s a status query gets would cut a real answer off.
    let reply = if wait {
        admin::request_within(
            &paths,
            &request,
            Duration::from_secs(ka_agent_runtime::ask::WAIT_CAP_SECS + 30),
        )
    } else {
        admin::request(&paths, &request)
    };
    match reply {
        Ok(v) if v.get("ok").and_then(serde_json::Value::as_bool) == Some(true) => {
            if let Some(reply) = v
                .get("reply")
                .and_then(|r| r.as_str())
                .filter(|r| !r.trim().is_empty())
            {
                println!("{reply}");
            } else if v.get("queued").and_then(|q| q.as_bool()) == Some(true) {
                println!(
                    "· queued behind the running turn — the reply lands in your chat/Telegram; --wait prints it here"
                );
            } else if !wait {
                println!(
                    "· submitted — the reply lands in your chat/Telegram; --wait prints it here"
                );
            }
            std::process::ExitCode::SUCCESS
        }
        Ok(v) => fail(daemon_error(&v)),
        Err(e) => fail(e),
    }
}

/// A reply that is neither `ok` nor an `error`-keyed failure, as text.
fn daemon_error(v: &serde_json::Value) -> String {
    match v.get("error") {
        Some(serde_json::Value::String(s)) => s.clone(),
        _ => v.to_string(),
    }
}

pub fn hooks(action: HooksAction, config: PathBuf) -> std::process::ExitCode {
    let cfg = match DaemonConfig::load(&config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ka-agent: {}", crate::config_problem(&config, &e));
            return std::process::ExitCode::FAILURE;
        }
    };
    match action {
        HooksAction::List => {
            if cfg.hooks.is_empty() {
                println!("no hooks (add [[hooks]] to {})", config.display());
                return std::process::ExitCode::SUCCESS;
            }
            for h in &cfg.hooks {
                let class = if ENGINE_HOOK_EVENTS.contains(&h.on.as_str()) {
                    "engine"
                } else {
                    "agent"
                };
                let tool = h
                    .tool
                    .as_deref()
                    .map(|t| format!(" tool={t}"))
                    .unwrap_or_default();
                println!("{} ({class}){tool} · {}", h.on, h.command);
            }
            std::process::ExitCode::SUCCESS
        }
        HooksAction::Test { event } => test_hooks(&cfg, &event, &config),
    }
}

/// `ka-agent hooks test <event>`: run the agent hooks on `<event>` with a
/// sample of the real envelope, through the daemon's own runner (same
/// stdin, environment, working directory and timeout), and say what each
/// did.
fn test_hooks(cfg: &DaemonConfig, event: &str, config: &Path) -> std::process::ExitCode {
    let sample = match hooks::synthetic(event) {
        Some(sample) => sample,
        None if ENGINE_HOOK_EVENTS.contains(&event) => {
            println!(
                "{event} is an engine hook: the engine runs it itself, there is nothing to test \
                 here. Agent events:"
            );
            println!("  {}", AGENT_HOOK_EVENTS.join(" · "));
            return std::process::ExitCode::SUCCESS;
        }
        None => {
            eprintln!("ka-agent: unknown hook event {event:?}");
            eprintln!("agent events: {}", AGENT_HOOK_EVENTS.join(" · "));
            eprintln!(
                "engine events (run by the engine itself): {}",
                ENGINE_HOOK_EVENTS.join(" · ")
            );
            return std::process::ExitCode::FAILURE;
        }
    };
    let matching: Vec<_> = cfg.hooks.iter().filter(|h| h.on == event).collect();
    if matching.is_empty() {
        println!(
            "no {event} hooks in {} — add one with [[hooks]] on = \"{event}\"",
            config.display()
        );
        return std::process::ExitCode::SUCCESS;
    }
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return fail("cannot build async runtime");
    };
    let envelope = Envelope::new(0, sample);
    let mut failed = false;
    for h in &matching {
        // Not its own process group here: a Ctrl-C must still reach it.
        let out = rt.block_on(hooks::run_hook(h, &envelope, &cfg.workspace_path(), false));
        if let Some(e) = &out.spawn_error {
            eprintln!("{}: cannot run — {e}", h.command);
            failed = true;
        } else if out.timed_out {
            let limit = h
                .timeout_secs
                .map_or(hooks::DEFAULT_TIMEOUT, Duration::from_secs);
            eprintln!(
                "{}: timed out after {}s — raise its timeout_secs (up to 60) or fix the command",
                h.command,
                limit.as_secs()
            );
            failed = true;
        } else {
            let mut line = format!(
                "{}: exit {}",
                h.command,
                out.exit.map_or("signal".into(), |c| c.to_string())
            );
            if !out.stdout.trim_end().is_empty() {
                line.push_str(&format!(" · stdout: {}", out.stdout.trim_end()));
            }
            if !out.stderr.trim_end().is_empty() {
                line.push_str(&format!(" · stderr: {}", out.stderr.trim_end()));
            }
            println!("{line}");
            failed |= out.exit != Some(0);
        }
    }
    if failed {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}

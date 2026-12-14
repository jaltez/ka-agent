//! `ka-agent watch …`: watches from the shell, on the rules and the words
//! of `/watch` — a webhook lane (`add webhook`: each POST starts a turn), a
//! schedule that runs outside the chat with machine memory only (`add
//! schedule`), or a shell watcher (`add watcher`: a command on a schedule,
//! no model), plus list, pause, resume, run, runs, rm and a webhook's
//! memory scope. The rows live in the store; the daemon reads them at fire
//! time, so no restart is needed. Everything is written straight to the
//! store, the daemon running or not. The shell is the operator's own
//! surface, so a watcher may be created here.

use std::path::PathBuf;
use std::process::ExitCode;

use ka_agent_core::ids::short_id;
use ka_agent_core::{OPERATOR_USER, Session, Task, TaskContract, TriggerMemoryScope, TriggerSpec};
use ka_agent_runtime::paths::Paths;
use ka_agent_runtime::trigger_ops::{self, Watch, WebhookArgs};
use ka_agent_store::Store;

use crate::cli::{WatchAction, WatchAdd};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("ka-agent: {msg}");
    ExitCode::FAILURE
}

pub fn watch_action(action: Option<WatchAction>) -> ExitCode {
    let (paths, store, now) = match crate::cron_cli::open() {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    let tick = tick_note(&paths);
    match action.unwrap_or(WatchAction::List { json: false }) {
        WatchAction::List { json } => match list(&store, &now, json) {
            Ok(code) => code,
            Err(e) => fail(e),
        },
        WatchAction::Add { kind } => {
            let report = match kind {
                WatchAdd::Webhook {
                    hook_path,
                    prompt,
                    secret,
                    filter,
                    max_body_kib,
                    tools,
                    preflight,
                    allow,
                    forbid,
                    confirm,
                    outcome,
                } => {
                    let prompt = prompt.join(" ");
                    let contract = if allow.is_empty()
                        && forbid.is_empty()
                        && confirm.is_empty()
                        && outcome.is_none()
                    {
                        None
                    } else {
                        match TaskContract::new(
                            outcome.as_deref().unwrap_or(""),
                            &allow,
                            &forbid,
                            &confirm,
                        ) {
                            Ok(contract) => Some(contract),
                            Err(e) => return fail(format!("task contract: {e}")),
                        }
                    };
                    trigger_ops::body_cap_kib(max_body_kib).and_then(|max_body_bytes| {
                        add_webhook(
                            &store,
                            &paths,
                            &WebhookArgs {
                                hook_path: &hook_path,
                                prompt: &prompt,
                                secret: secret.as_deref(),
                                filter: filter.as_deref(),
                                max_body_bytes,
                                tools: parse_tools(tools.as_deref()),
                                preflight,
                                contract,
                            },
                        )
                    })
                }
                WatchAdd::Schedule { words, gate, tools } => add_schedule(
                    &store,
                    &paths,
                    &now,
                    &words,
                    gate.as_deref(),
                    tools.as_deref(),
                ),
                WatchAdd::Watcher {
                    words,
                    wake,
                    command,
                } => add_watcher(&store, &paths, &now, &words, &command, wake),
            };
            match report {
                Ok(report) => {
                    println!("{report}");
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        WatchAction::Rm { id } => op(&store, &id, |w| {
            trigger_ops::remove_watch(&store, w).map(|()| "removed".into())
        }),
        WatchAction::Pause { id } => op(&store, &id, |w| {
            trigger_ops::pause_watch(&store, w).map(|()| "paused".into())
        }),
        WatchAction::Resume { id } => op(&store, &id, |w| {
            trigger_ops::resume_watch(&store, w, &now).map(|(what, next)| {
                next.map_or_else(
                    || format!("resumed — {what}"),
                    |ms| {
                        format!(
                            "resumed — {what} {}",
                            ka_agent_core::when::describe(ms, &now)
                        )
                    },
                )
            })
        }),
        WatchAction::Run { id } => op(&store, &id, |w| {
            trigger_ops::fire_watch(&store, w)
                .map(|()| format!("armed — fires on the next tick{tick}"))
        }),
        WatchAction::Runs { id, json } => match runs(&store, &id, &now, json) {
            Ok(code) => code,
            Err(e) => fail(e),
        },
        WatchAction::Scope { id, scope } => {
            let Some(scope) = TriggerMemoryScope::parse(&scope.trim().to_ascii_lowercase()) else {
                return fail("scope must be `automation` or `creator`");
            };
            let short = match trigger_ops::resolve_for(&store, &id, OPERATOR_USER)
                .and_then(|t| trigger_ops::set_scope(&store, &t, scope).map(|()| t))
            {
                Ok(task) => short_id(task.id.as_str()).to_string(),
                Err(e) => return fail(e),
            };
            println!("trigger {short} memory scope {}", scope.as_str());
            ExitCode::SUCCESS
        }
    }
}

/// What a run from the shell says when the daemon is not there to fire it.
fn tick_note(paths: &Paths) -> &'static str {
    if crate::admin::is_running(paths) {
        ""
    } else {
        " (fires while Ka is running)"
    }
}

/// The one live watch `query` names (the full id, a prefix, or the short
/// tail the list shows). Ambiguity is refused, never guessed. The shell is
/// the operator's: everyone's watches are in reach.
fn op(store: &Store, id: &str, f: impl FnOnce(&Watch) -> Result<String, String>) -> ExitCode {
    let watch = match trigger_ops::resolve_watch(store, id, OPERATOR_USER) {
        Ok(w) => w,
        Err(e) => return fail(e),
    };
    match f(&watch) {
        Ok(what) => {
            println!(
                "{} {} {what}",
                watch.noun(),
                short_id(watch.task().id.as_str())
            );
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

fn parse_tools(tools: Option<&str>) -> Vec<String> {
    tools
        .map(|list| {
            list.split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// The operator's workspace (a trigger's lineage session lives there, as
/// `Runtime::add_trigger` puts it).
fn operator_workspace(paths: &Paths) -> PathBuf {
    ka_agent_core::DaemonConfig::load(&crate::default_config_path())
        .map(|c| c.workspace_path())
        .unwrap_or_else(|_| {
            paths
                .root()
                .join("roles")
                .join(ka_agent_core::ADMIN_ROLE)
                .join("workspace")
        })
}

/// A fresh lineage session for an operator-owned trigger, recorded in the
/// store.
fn lineage_session(store: &Store, paths: &Paths) -> Result<Session, String> {
    let session = Session::new_for_user(
        operator_workspace(paths),
        OPERATOR_USER,
        ka_agent_core::ADMIN_ROLE,
    );
    store
        .insert_session(&session)
        .map_err(|e| format!("session: {e}"))?;
    Ok(session)
}

fn insert(
    store: &Store,
    session: &Session,
    title: String,
    spec: TriggerSpec,
    first_at: Option<i64>,
) -> Result<Task, String> {
    let mut task = Task::new(title, "trigger", false);
    task.session = Some(session.id.clone());
    task.scheduled_at_ms = first_at;
    task.payload = Some(spec.to_payload());
    store
        .insert_task(&task)
        .map_err(|e| format!("store: {e}"))?;
    Ok(task)
}

/// `add webhook <hook-path> <prompt…>`. Returns the report: the URL, the
/// authorization, and the secret still to set.
fn add_webhook(store: &Store, paths: &Paths, args: &WebhookArgs<'_>) -> Result<String, String> {
    let mut spec = trigger_ops::webhook_spec(store, "operator", args)?;
    // The shell is the operator's: the trigger is theirs by name.
    spec.username = Some(OPERATOR_USER.to_string());
    let title = format!("hook {}", spec.hook_path.as_deref().unwrap_or("?"));
    let session = lineage_session(store, paths)?;
    spec.session_id = session.id.0.clone();
    let task = insert(store, &session, title, spec.clone(), None)?;
    let contract = spec
        .contract
        .as_ref()
        .map_or_else(String::new, |c| format!("\n{}", c.note()));
    Ok(format!(
        "{}{contract}",
        trigger_ops::webhook_created(store, &task.id, &spec)
    ))
}

/// `add schedule <every …> <prompt…>`: the `/cron` grammar, firing into
/// the trigger's own session instead of a chat. Returns the report.
fn add_schedule(
    store: &Store,
    paths: &Paths,
    now: &jiff::Zoned,
    words: &[String],
    gate: Option<&str>,
    tools: Option<&str>,
) -> Result<String, String> {
    let split = match ka_agent_core::split_contract_argv(words) {
        Ok(split) => split,
        Err(e) => return Err(format!("task contract: {e}")),
    };
    let words: Vec<&str> = split.words.iter().map(String::as_str).collect();
    let (mut spec, first_at) = trigger_ops::schedule_spec(
        &words,
        "operator",
        now,
        gate.map(str::to_string),
        parse_tools(tools),
    )?;
    spec.contract = match split.contract {
        Some(contract) => Some(contract.finished(&spec.text)?),
        None => None,
    };
    spec.username = Some(OPERATOR_USER.to_string());
    let session = lineage_session(store, paths)?;
    spec.session_id = session.id.0.clone();
    let task = insert(
        store,
        &session,
        spec.text.clone(),
        spec.clone(),
        Some(first_at),
    )?;
    let contract = spec
        .contract
        .as_ref()
        .map_or_else(String::new, |c| format!("\n{}", c.note()));
    Ok(format!(
        "{}{}{contract}",
        trigger_ops::schedule_created(&task.id, first_at, now, quiet_hours_hold(first_at)),
        tick_note(paths)
    ))
}

/// `add watcher <when> <name> -- <command>`: a shell command on a
/// schedule. The shell is the operator's own surface, so it may schedule
/// one — nothing else that is not the operator may.
fn add_watcher(
    store: &Store,
    paths: &Paths,
    now: &jiff::Zoned,
    words: &[String],
    command: &[String],
    wake: bool,
) -> Result<String, String> {
    let command = command
        .iter()
        .map(String::as_str)
        .skip_while(|word| *word == "--")
        .collect::<Vec<_>>()
        .join(" ");
    if command.trim().is_empty() {
        return Err("the watcher needs a command after -- (every 5m build -- make test)".into());
    }
    // A watcher runs no model turn, so there is nothing for a contract to
    // bound: its flags are refused, and `command` (everything after `--`)
    // is never looked at for them.
    match ka_agent_core::split_contract_argv(words) {
        Ok(split) if split.contract.is_none() => {}
        Ok(_) => {
            return Err(
                "a shell watcher runs no model turn, so a contract bounds nothing — drop \
                 --allow, --forbid, --confirm and --outcome"
                    .into(),
            );
        }
        Err(_) => {
            return Err(
                "a shell watcher takes no contract flags — --allow, --forbid, --confirm and \
                 --outcome are refused"
                    .into(),
            );
        }
    }
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let (mut spec, name, first_at) =
        trigger_ops::watcher_spec(&words, "operator", &command, wake, now)?;
    spec.username = Some(OPERATOR_USER.to_string());
    let mut task = Task::new(name.clone(), "cron", false);
    task.scheduled_at_ms = Some(first_at);
    task.payload = Some(spec.to_payload());
    store
        .insert_task(&task)
        .map_err(|e| format!("store: {e}"))?;
    Ok(format!(
        "{}{}",
        trigger_ops::watcher_created(
            &task.id,
            &name,
            &spec,
            first_at,
            now,
            quiet_hours_hold(first_at),
            wake,
        ),
        tick_note(paths)
    ))
}

/// When quiet hours release a first fire at `at_ms` — the runtime's own
/// rule, read here from the file (the daemon may not be running).
fn quiet_hours_hold(at_ms: i64) -> Option<i64> {
    let cfg = ka_agent_core::DaemonConfig::load(&crate::default_config_path()).ok()?;
    let at = jiff::Timestamp::from_millisecond(at_ms)
        .ok()?
        .to_zoned(cfg.time_zone());
    cfg.notify.quiet_until(&at)
}

fn list(store: &Store, now: &jiff::Zoned, json: bool) -> Result<ExitCode, String> {
    let triggers = store.trigger_tasks().map_err(|e| e.to_string())?;
    let watchers: Vec<Task> = store
        .cron_tasks()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(trigger_ops::is_watcher)
        .collect();
    if json {
        let watchers: Vec<serde_json::Value> = watchers
            .iter()
            .map(|t| {
                serde_json::json!({
                    "id": t.id.as_str(),
                    "title": t.title,
                    "status": format!("{:?}", t.status).to_lowercase(),
                    "next_ms": t.scheduled_at_ms,
                    "wake": t.payload.as_deref().and_then(ka_agent_core::CronSpec::from_payload)
                        .is_some_and(|s| s.gate_must_print),
                })
            })
            .collect();
        let rows: Vec<serde_json::Value> = triggers
            .iter()
            .map(|task| {
                let spec = task.payload.as_deref().and_then(TriggerSpec::from_payload);
                serde_json::json!({
                    "id": task.id.as_str(),
                    "title": task.title,
                    "status": format!("{:?}", task.status).to_lowercase(),
                    "kind": spec.as_ref().map(|s| format!("{:?}", s.kind).to_lowercase()),
                    "memory_scope": spec.as_ref().map(|s| s.effective_memory_scope().as_str()),
                    "hook_path": spec.as_ref().and_then(|s| s.hook_path.as_deref()),
                    "next_ms": task.scheduled_at_ms,
                    "contract": spec.as_ref().and_then(|s| s.contract.clone()),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({ "ok": true, "watchers": watchers, "triggers": rows })
        );
        return Ok(ExitCode::SUCCESS);
    }
    if triggers.is_empty() && watchers.is_empty() {
        println!(
            "no live watches — `ka-agent watch add webhook <path> <what to do with each POST>`, \
             `add schedule every <when> <prompt>`, or `add watcher every <when> <name> -- \
             <command>`"
        );
        return Ok(ExitCode::SUCCESS);
    }
    let base = trigger_ops::hook_base(store);
    for task in &watchers {
        println!("{}", trigger_ops::watcher_line(task, now));
    }
    for task in &triggers {
        println!("{}", trigger_ops::list_line(task, now, base.as_deref()));
    }
    Ok(ExitCode::SUCCESS)
}

fn runs(store: &Store, id: &str, now: &jiff::Zoned, json: bool) -> Result<ExitCode, String> {
    let watch = trigger_ops::resolve_watch(store, id, OPERATOR_USER)?;
    let runs = store
        .runs_for(watch.task().id.as_str(), 20)
        .map_err(|e| e.to_string())?;
    if json {
        let rows: Vec<serde_json::Value> = runs
            .iter()
            .map(|r| {
                serde_json::json!({"at_ms": r.started_ms, "status": r.status, "detail": r.error_message})
            })
            .collect();
        println!("{}", serde_json::json!({ "ok": true, "runs": rows }));
    } else if runs.is_empty() {
        println!("no runs yet");
    } else {
        println!("{}", trigger_ops::runs_text(&runs, now));
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{WebhookArgs, add_schedule, add_watcher, add_webhook, quiet_hours_hold};
    use ka_agent_core::{ADMIN_ROLE, CronSpec, OPERATOR_USER, TriggerKind, TriggerSpec};
    use ka_agent_runtime::paths::Paths;
    use ka_agent_runtime::trigger_ops;
    use ka_agent_store::Store;

    fn paths() -> Paths {
        let dir = std::env::temp_dir().join(format!(
            "ka-watch-cli-{}-{}",
            std::process::id(),
            ka_agent_core::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Paths::new(dir)
    }

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    fn webhook<'a>(path: &'a str, prompt: &'a str) -> WebhookArgs<'a> {
        WebhookArgs {
            hook_path: path,
            prompt,
            ..WebhookArgs::default()
        }
    }

    #[test]
    fn a_webhook_needs_a_good_path_a_prompt_and_a_free_lane() {
        let store = Store::open_in_memory().unwrap();
        let paths = paths();
        assert!(
            add_webhook(&store, &paths, &webhook("bad path!", "triage it"))
                .unwrap_err()
                .contains("1–3 segments")
        );
        assert!(
            add_webhook(&store, &paths, &webhook("ci/ping", "  "))
                .unwrap_err()
                .contains("needs a prompt")
        );
        assert!(
            add_webhook(
                &store,
                &paths,
                &WebhookArgs {
                    filter: Some("(["),
                    ..webhook("ci/ping", "triage it")
                }
            )
            .unwrap_err()
            .contains("regular expression")
        );
        let report = add_webhook(&store, &paths, &webhook("/ci/ping", "triage it")).unwrap();
        assert!(
            report.starts_with("trigger ")
                && report.contains("/api/hook/ci/ping")
                && report.contains("secret trigger.ci-ping: NOT SET"),
            "{report}"
        );
        let task = store.trigger_tasks().unwrap().remove(0);
        let spec = TriggerSpec::from_payload(task.payload.as_deref().unwrap()).unwrap();
        assert_eq!(spec.kind, TriggerKind::Webhook);
        assert_eq!(spec.hook_path.as_deref(), Some("ci/ping"));
        assert_eq!(spec.username.as_deref(), Some(OPERATOR_USER));
        // Every fire submits into the lineage session the row names.
        assert_eq!(spec.session_id, task.session.as_ref().unwrap().0);
        // Its lineage session exists, in the operator's name.
        let session = store.get_session(&task.session.clone().unwrap()).unwrap();
        assert_eq!(session.username, OPERATOR_USER);
        assert_eq!(session.role, ADMIN_ROLE);
        // The same path twice is refused, naming the trigger that owns it.
        let again = add_webhook(&store, &paths, &webhook("ci/ping", "triage it")).unwrap_err();
        assert!(
            again.contains(ka_agent_core::ids::short_id(task.id.as_str())),
            "{again}"
        );
    }

    #[test]
    fn a_schedule_trigger_follows_the_cron_grammar_and_the_operator_owns_it() {
        let store = Store::open_in_memory().unwrap();
        let paths = paths();
        let now: jiff::Zoned = "2026-10-29T10:00:00+01:00[Europe/Madrid]".parse().unwrap();
        assert!(
            add_schedule(
                &store,
                &paths,
                &now,
                &words("every fortnight x"),
                None,
                None
            )
            .is_err()
        );
        let report = add_schedule(
            &store,
            &paths,
            &now,
            &words("every weekday at 9 check the build"),
            Some("test -f lock"),
            Some("read, bash"),
        )
        .unwrap();
        assert!(report.contains("first tomorrow 09:00"), "{report}");
        let task = store.trigger_tasks().unwrap().remove(0);
        let spec = TriggerSpec::from_payload(task.payload.as_deref().unwrap()).unwrap();
        assert_eq!(spec.kind, TriggerKind::Schedule);
        assert_eq!(spec.gate.as_deref(), Some("test -f lock"));
        assert_eq!(spec.tools, ["read", "bash"]);
        assert_eq!(task.title, "check the build");
        assert!(task.scheduled_at_ms.is_some());
        assert_eq!(
            spec.session_id,
            task.session.as_ref().unwrap().0,
            "the lineage session is pinned"
        );
    }

    #[test]
    fn a_watcher_from_the_shell_is_the_operators_and_needs_a_command() {
        let store = Store::open_in_memory().unwrap();
        let paths = paths();
        let now: jiff::Zoned = "2026-10-29T10:00:00+01:00[Europe/Madrid]".parse().unwrap();
        assert!(
            add_watcher(
                &store,
                &paths,
                &now,
                &words("every 1h build"),
                &words("--"),
                false
            )
            .unwrap_err()
            .contains("needs a command")
        );
        let report = add_watcher(
            &store,
            &paths,
            &now,
            &words("every 1h build"),
            &words("-- make test"),
            false,
        )
        .unwrap();
        assert!(report.starts_with("watching build ("), "{report}");
        assert!(report.contains("no model"), "{report}");
        let task = store.cron_tasks().unwrap().remove(0);
        let spec = CronSpec::from_payload(task.payload.as_deref().unwrap()).unwrap();
        assert!(spec.mode.is_shell_watch());
        assert_eq!(spec.text, "make test");
        assert_eq!(spec.username.as_deref(), Some(OPERATOR_USER));
        assert_eq!(task.title, "build");
        assert!(trigger_ops::is_watcher(&task));
        // Its kind is told apart in the listing, and it answers to the operations.
        assert!(trigger_ops::watcher_line(&task, &now).contains("(no model)"));
        let found = trigger_ops::resolve_watch(
            &store,
            ka_agent_core::ids::short_id(task.id.as_str()),
            OPERATOR_USER,
        )
        .unwrap();
        assert_eq!(found.noun(), "watch");
        // A wake-watch is a gated agent cron instead.
        add_watcher(
            &store,
            &paths,
            &now,
            &words("every 1h ci"),
            &words("-- git fetch"),
            true,
        )
        .unwrap();
        let loud = store
            .cron_tasks()
            .unwrap()
            .into_iter()
            .find(|t| t.title == "ci")
            .unwrap();
        let spec = CronSpec::from_payload(loud.payload.as_deref().unwrap()).unwrap();
        assert_eq!(spec.gate.as_deref(), Some("git fetch"));
        assert!(spec.gate_must_print);
    }

    #[test]
    fn the_operations_answer_in_the_watch_vocabulary() {
        let store = Store::open_in_memory().unwrap();
        let paths = paths();
        let now: jiff::Zoned = "2026-10-29T10:00:00+01:00[Europe/Madrid]".parse().unwrap();
        add_webhook(&store, &paths, &webhook("ci/ping", "triage")).unwrap();
        add_schedule(
            &store,
            &paths,
            &now,
            &words("every day at 9 hi"),
            None,
            None,
        )
        .unwrap();
        let mut tasks = store.trigger_tasks().unwrap();
        let schedule = tasks.pop().unwrap();
        let hook = tasks.pop().unwrap();
        let short =
            |t: &ka_agent_core::Task| ka_agent_core::ids::short_id(t.id.as_str()).to_string();
        let find = |t: &ka_agent_core::Task| {
            trigger_ops::resolve_watch(&store, &short(t), OPERATOR_USER).unwrap()
        };

        // A webhook does not "run" on command; a schedule does.
        assert!(
            trigger_ops::fire_watch(&store, &find(&hook))
                .unwrap_err()
                .contains("POSTs")
        );
        assert!(trigger_ops::fire_watch(&store, &find(&schedule)).is_ok());
        // Paused, either refuses until resumed.
        trigger_ops::pause_watch(&store, &find(&schedule)).unwrap();
        assert!(trigger_ops::fire_watch(&store, &find(&schedule)).is_err());
        assert!(
            trigger_ops::resume_watch(&store, &find(&schedule), &now)
                .unwrap()
                .1
                .is_some()
        );
        trigger_ops::pause_watch(&store, &find(&hook)).unwrap();
        assert!(
            trigger_ops::resume_watch(&store, &find(&hook), &now)
                .unwrap()
                .1
                .is_none()
        );
        // The scope is a webhook's alone, and removal closes out.
        assert!(
            trigger_ops::set_scope(
                &store,
                &schedule,
                ka_agent_core::TriggerMemoryScope::Creator
            )
            .is_err()
        );
        assert!(
            trigger_ops::resolve_watch(&store, "zzzzzzzz", OPERATOR_USER)
                .unwrap_err()
                .contains("nothing watched matches")
        );
        trigger_ops::remove_watch(&store, &find(&hook)).unwrap();
        assert_eq!(store.trigger_tasks().unwrap().len(), 1);
    }

    #[test]
    fn quiet_hours_come_from_the_config_file() {
        // No config, no hold: the first fire stands as scheduled.
        assert_eq!(quiet_hours_hold(ka_agent_core::now_ms() + 3_600_000), None);
    }
}

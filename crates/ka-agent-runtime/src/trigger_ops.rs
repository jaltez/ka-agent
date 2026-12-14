//! Watches as every surface touches them — the triggers of ADR-0005 and
//! the shell watchers of v3 #1: the rules for creating one, the words that
//! report it, and the operations on a live one. `ka-agent watch …` works
//! straight on the store (the daemon running or not); `/watch` creates
//! through the runtime, as its creator. One vocabulary, one set of
//! refusals.

use ka_agent_core::ids::{id_matches, short_id};
use ka_agent_core::{CronSpec, Task, TaskId, TaskStatus, TriggerKind, TriggerSpec};
use ka_agent_store::{RunRow, Store};

use crate::cron_ops;

/// A webhook trigger as its creator describes it.
#[derive(Debug, Default)]
pub struct WebhookArgs<'a> {
    /// The path under `/api/hook/` (`ci/ping`).
    pub hook_path: &'a str,
    /// What the agent does with each delivery; the body is appended to it.
    pub prompt: &'a str,
    /// Secret-store name of the bearer token (default `trigger.<hook-path>`).
    pub secret: Option<&'a str>,
    /// The body must match this regular expression for the turn to run.
    pub filter: Option<&'a str>,
    /// Largest body accepted, in bytes (16 KiB by default, 64 KiB at most).
    pub max_body_bytes: Option<usize>,
    /// Tools the turn may use; the creator's role is the ceiling.
    pub tools: Vec<String>,
    /// Let the cheap no-tool pass decide first whether a delivery is worth a
    /// turn.
    pub preflight: bool,
    /// What each fired turn may do. A webhook fire has nobody to answer a
    /// contract ask: a write outside `allowed_paths` is denied.
    pub contract: Option<ka_agent_core::TaskContract>,
}

/// `1–3` segments of letters, digits, `-` and `_`: the path is a URL piece
/// and becomes a secret-store name.
pub fn valid_hook_path(path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    (1..=3).contains(&segments.len())
        && segments.iter().all(|s| {
            !s.is_empty()
                && s.len() <= 32
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
}

/// The hook path as it is stored and as the URL carries it: the slashes
/// around it dropped.
pub fn normalize_hook_path(raw: &str) -> Result<String, String> {
    let path = raw.trim().trim_matches('/');
    if !valid_hook_path(path) {
        return Err(format!(
            "hook path {raw:?}: 1–3 segments of letters, digits, `-` and `_`, e.g. `ci/ping`"
        ));
    }
    Ok(path.to_string())
}

fn valid_secret_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

/// Whether a webhook trigger's body filter compiles. Checked when the
/// trigger is created, so a typo is refused there and not answered with a
/// server error on every delivery.
pub fn check_filter(pattern: &str) -> Result<(), String> {
    regex::Regex::new(pattern)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The default `secret:` ref for a webhook trigger (ADR-0005 §4):
/// `trigger.<hook-path>`, with path separators flattened to dashes — secret
/// refs are flat `secrets/` filenames, and a hook path may carry slashes
/// (`ci/ping`, `github/label`).
pub fn default_secret_name(prefix: &str) -> String {
    format!("trigger.{}", prefix.replace(['/', ':'], "-"))
}

/// The secret a webhook trigger answers to, by name.
pub fn secret_name(spec: &TriggerSpec) -> String {
    spec.secret
        .clone()
        .unwrap_or_else(|| default_secret_name(spec.hook_path.as_deref().unwrap_or("")))
}

/// Whether that secret is set where the hook lane reads it.
pub fn secret_is_set(name: &str) -> bool {
    ka_agent_core::secret::resolve(name, &ka_agent_core::layout::default_root().join("secrets"))
        .is_ok()
}

/// The address the panel answers on, as the running daemon publishes it;
/// `None` when Ka is not running or its panel is off (the hook lane is the
/// panel's).
pub fn hook_base(store: &Store) -> Option<String> {
    store
        .meta_get("web.url")
        .ok()
        .flatten()
        .map(|u| u.trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty())
}

/// Check a webhook trigger's arguments against the store and build its
/// spec. The lineage session is the caller's to pin: `Runtime::add_trigger`
/// creates it under the creator. `Err` says what is wrong, in the creator's
/// terms.
pub fn webhook_spec(
    store: &Store,
    source: &str,
    args: &WebhookArgs<'_>,
) -> Result<TriggerSpec, String> {
    let hook_path = normalize_hook_path(args.hook_path)?;
    let text = args.prompt.trim();
    if text.is_empty() {
        return Err(
            "a webhook trigger needs a prompt: what to do with each delivery (its body is \
             appended to it)"
                .into(),
        );
    }
    // A path answers one trigger; a second one would shadow or collide.
    for task in store.trigger_tasks().map_err(|e| format!("store: {e}"))? {
        let Some(spec) = task.payload.as_deref().and_then(TriggerSpec::from_payload) else {
            continue;
        };
        if spec.kind == TriggerKind::Webhook
            && spec.hook_path.as_deref() == Some(hook_path.as_str())
        {
            let short = short_id(task.id.as_str());
            return Err(format!(
                "hook path {hook_path:?} is already watched by trigger {short} — remove that \
                 one first (/watch rm {short}, or ka-agent watch rm {short})"
            ));
        }
    }
    if let Some(pattern) = args.filter.map(str::trim).filter(|p| !p.is_empty())
        && let Err(e) = check_filter(pattern)
    {
        return Err(format!(
            "the filter must be a regular expression the delivery's body is matched against \
             ({e})"
        ));
    }
    let secret = args
        .secret
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| default_secret_name(&hook_path));
    if !valid_secret_name(&secret) {
        return Err(format!(
            "secret name {secret:?}: [a-z0-9._-] only (it names a file under secrets/)"
        ));
    }
    // The prompt is what the trigger is for: a contract with no outcome
    // of its own takes it from there.
    let contract = match args.contract.clone() {
        Some(mut contract) => {
            contract.default_outcome(text.trim());
            contract
                .validate()
                .map_err(|e| format!("task contract: {e}"))?;
            Some(contract)
        }
        None => None,
    };
    Ok(TriggerSpec {
        kind: TriggerKind::Webhook,
        text: text.to_string(),
        source: source.to_string(),
        session_id: String::new(),
        role: None,
        username: None,
        tools: args.tools.clone(),
        error_streak: 0,
        recurrence_ms: None,
        at_local: None,
        weekdays: Vec::new(),
        month_day: None,
        gate: None,
        hook_path: Some(hook_path),
        secret: Some(secret),
        filter: args
            .filter
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string),
        max_body_bytes: args.max_body_bytes,
        preflight: args.preflight,
        memory_scope: ka_agent_core::TriggerMemoryScope::Automation,
        contract,
    })
}

/// A schedule trigger from the `/cron` grammar (`words`), plus its first
/// fire time. The lineage session is the caller's to pin.
pub fn schedule_spec(
    words: &[&str],
    source: &str,
    now: &jiff::Zoned,
    gate: Option<String>,
    tools: Vec<String>,
) -> Result<(TriggerSpec, i64), String> {
    let (cron, first_at) = CronSpec::from_words(words, source, now)?;
    let mut spec = TriggerSpec::from_schedule(cron, String::new());
    spec.gate = gate;
    spec.tools = tools;
    Ok((spec, first_at))
}

/// What creating a webhook trigger says: where to POST, how to
/// authenticate, and the secret still to set — while it is unset the lane
/// answers 404.
pub fn webhook_created(store: &Store, id: &TaskId, spec: &TriggerSpec) -> String {
    let hook_path = spec.hook_path.as_deref().unwrap_or("?");
    let secret = secret_name(spec);
    let where_to = match hook_base(store) {
        Some(base) => format!("POST {base}/api/hook/{hook_path}"),
        None => format!(
            "POST <panel address>/api/hook/{hook_path} — Ka is not running or its panel is off, \
             so no address is published yet"
        ),
    };
    let secret_state = if secret_is_set(&secret) {
        format!("secret {secret}: set")
    } else {
        format!(
            "secret {secret}: NOT SET — the hook answers 404 until: ka-agent secret set {secret}"
        )
    };
    [
        format!(
            "trigger {} created — webhook {hook_path}",
            short_id(id.as_str())
        ),
        where_to,
        format!(
            "Authorization: Bearer <{secret}> · X-Event-ID: <unique per delivery; a repeat is \
             ignored>"
        ),
        secret_state,
    ]
    .join("\n")
}

/// What creating a schedule trigger says. `hold` is when quiet hours
/// release its first fire.
pub fn schedule_created(
    id: &TaskId,
    first_at: i64,
    now: &jiff::Zoned,
    hold: Option<i64>,
) -> String {
    let mut said = format!(
        "trigger {} created — schedule · first {}",
        short_id(id.as_str()),
        ka_agent_core::when::describe(first_at, now)
    );
    if let Some(until) = hold {
        said.push_str(&format!(
            " — held until {} by quiet hours",
            ka_agent_core::when::describe(until, now)
        ));
    }
    said.push_str(
        "\n  it runs in its own session with machine memory only (nothing from your chat)",
    );
    said
}

/// The cadence of a schedule trigger (`daily 09:00`, `mon 09:00`,
/// `every 1h`, or nothing for a one-shot).
pub fn cadence(spec: &TriggerSpec) -> String {
    cadence_words(
        spec.at_local.as_deref(),
        &spec.day_rule(),
        spec.recurrence_ms,
    )
}

/// One line for a live trigger: what it watches, where it stands, and its
/// next fire. `base` is the panel's address, when the daemon publishes one.
pub fn list_line(task: &Task, now: &jiff::Zoned, base: Option<&str>) -> String {
    let short = short_id(task.id.as_str());
    let Some(spec) = task.payload.as_deref().and_then(TriggerSpec::from_payload) else {
        return format!("[{short}] (unreadable payload)");
    };
    let paused = if task.status == TaskStatus::Interrupted {
        " [paused]"
    } else {
        ""
    };
    // A contracted trigger shows what bounds it.
    let contract = spec
        .contract
        .as_ref()
        .map(|c| format!(" · contract=[{}]", c.summary()))
        .unwrap_or_default();
    match spec.kind {
        TriggerKind::Webhook => {
            let path = spec.hook_path.as_deref().unwrap_or("?");
            let secret = secret_name(&spec);
            let state = if secret_is_set(&secret) {
                "set".to_string()
            } else {
                format!("NOT SET — `ka-agent secret set {secret}`")
            };
            let where_to = match base {
                Some(base) => format!("POST {base}/api/hook/{path}"),
                None => format!("POST <panel address>/api/hook/{path}"),
            };
            format!(
                "[{short}] webhook {path} · {where_to} · secret {secret} ({state}){paused}{contract}"
            )
        }
        TriggerKind::Schedule => {
            let next = match (task.status == TaskStatus::Queued, task.scheduled_at_ms) {
                (true, Some(at)) => format!(" · next {}", ka_agent_core::when::describe(at, now)),
                _ => String::new(),
            };
            let when = cadence(&spec);
            format!(
                "[{short}] schedule {when}{next} — {}{paused}{contract}",
                task.title
            )
        }
    }
}

/// The one live trigger `query` names (the full id, a prefix, or the short
/// tail every listing shows) among `username`'s. Ambiguity is refused,
/// never guessed.
pub fn resolve_for(store: &Store, query: &str, username: &str) -> Result<Task, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("missing id".into());
    }
    let tasks = if username == ka_agent_core::OPERATOR_USER {
        store.trigger_tasks()
    } else {
        store.trigger_tasks_for_user(username)
    }
    .map_err(|e| format!("store: {e}"))?;
    let mut hits = tasks
        .into_iter()
        .filter(|t| id_matches(t.id.as_str(), query));
    let task = hits.next().ok_or_else(|| {
        format!(
            "no trigger matches {query:?} — a removed one cannot be changed; the list shows the \
             live ones"
        )
    })?;
    if hits.next().is_some() {
        return Err(format!(
            "{query:?} matches several triggers — use more of the id (the list shows them)"
        ));
    }
    Ok(task)
}

/// Pause (kept, not armed until resumed). A paused webhook keeps
/// collecting its deliveries.
pub fn pause(store: &Store, task: &Task) -> Result<(), String> {
    cron_ops::pause(store, task)
}

/// Remove for good.
pub fn remove(store: &Store, task: &Task) -> Result<(), String> {
    store
        .set_task_status(&task.id, "cancelled")
        .map_err(|e| format!("remove: {e}"))
}

/// Lift a pause: a schedule trigger at its next occurrence (missed ones
/// skipped), a webhook for its next delivery. Returns what to expect and
/// when.
pub fn resume(
    store: &Store,
    task: &Task,
    now: &jiff::Zoned,
) -> Result<(&'static str, Option<i64>), String> {
    let spec = task.payload.as_deref().and_then(TriggerSpec::from_payload);
    let (what, next) = match spec.as_ref().map(|s| s.kind) {
        Some(TriggerKind::Schedule) => {
            let next = cron_ops::next_resume(
                spec.as_ref().and_then(|s| s.at_local.as_deref()),
                spec.as_ref().and_then(|s| s.recurrence_ms),
                spec.as_ref().map(|s| s.day_rule()),
                task.scheduled_at_ms,
                now,
            )?;
            ("next", Some(next))
        }
        _ => ("waiting for the next delivery", None),
    };
    store
        .requeue_task(&task.id, next.unwrap_or_else(ka_agent_core::now_ms))
        .map_err(|e| format!("resume: {e}"))?
        .then_some((what, next))
        .ok_or_else(|| {
            format!(
                "{} is firing right now — resume it once that run is over",
                short_id(task.id.as_str())
            )
        })
}

/// Fire on the next tick, then again on schedule. A webhook refuses: it
/// fires when something POSTs to it. A paused trigger refuses, as
/// `cron run` does (a run would silently lift the pause).
pub fn fire_now(store: &Store, task: &Task) -> Result<(), String> {
    let short = short_id(task.id.as_str());
    let spec = task.payload.as_deref().and_then(TriggerSpec::from_payload);
    if spec
        .as_ref()
        .is_some_and(|s| s.kind == TriggerKind::Webhook)
    {
        return Err(format!(
            "{short} is a webhook — it fires when something POSTs to it (the list shows the \
             address)"
        ));
    }
    if task.status == TaskStatus::Interrupted {
        return Err(format!(
            "{short} is paused — resume it to re-arm it on its schedule"
        ));
    }
    store
        .requeue_task(&task.id, ka_agent_core::now_ms())
        .map_err(|e| format!("run: {e}"))?
        .then_some(())
        .ok_or_else(|| format!("{short} is firing right now — its next run is already set"))
}

/// Which memory a webhook's fires read: machine facts only, or the
/// creator's own (opt-in). A schedule trigger is always `automation`.
pub fn set_scope(
    store: &Store,
    task: &Task,
    scope: ka_agent_core::TriggerMemoryScope,
) -> Result<(), String> {
    let Some(mut spec) = task.payload.as_deref().and_then(TriggerSpec::from_payload) else {
        return Err(format!(
            "trigger {} has no readable payload",
            short_id(task.id.as_str())
        ));
    };
    if spec.kind == TriggerKind::Schedule {
        return Err(
            "schedule triggers always run automation memory; the scope is webhook-only".into(),
        );
    }
    spec.memory_scope = scope;
    store
        .update_task_payload(&task.id, &spec.to_payload())
        .map_err(|e| e.to_string())
}

/// One line per run (`/watch runs <id>`, `ka-agent watch runs <id>`).
pub fn runs_text(runs: &[RunRow], now: &jiff::Zoned) -> String {
    runs.iter()
        .map(|r| {
            let detail = r
                .error_message
                .as_deref()
                .map(|d| format!(" — {d}"))
                .unwrap_or_default();
            format!(
                "{}  {}{detail}",
                ka_agent_core::when::describe(r.started_ms, now),
                r.status
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A schedule in words: `daily 09:00`, `mon 09:00`, `every 1h`, or nothing
/// for a one-shot.
pub fn cadence_words(
    at_local: Option<&str>,
    day_rule: &ka_agent_core::when::DayRule,
    recurrence_ms: Option<i64>,
) -> String {
    if let Some(at) = at_local {
        return format!("{} {at}", day_rule.describe());
    }
    match recurrence_ms {
        Some(rec) if rec > 0 => {
            format!("every {}", ka_agent_core::fmt_interval(rec))
        }
        _ => String::new(),
    }
}

/// A webhook's size cap from the KiB a surface was given: 16–64, in bytes;
/// `None` when none was given. Every surface asks here, so the chat
/// command, the shell, the web form and the model's tool refuse alike.
pub fn body_cap_kib(kib: Option<u64>) -> Result<Option<usize>, String> {
    const FLOOR: u64 = (ka_agent_core::TriggerSpec::DEFAULT_BODY_BYTES / 1024) as u64;
    const CEILING: u64 = (ka_agent_core::TriggerSpec::MAX_BODY_BYTES / 1024) as u64;
    match kib {
        None => Ok(None),
        Some(k) if (FLOOR..=CEILING).contains(&k) => Ok(Some(k as usize * 1024)),
        Some(k) => Err(format!("the size cap is {FLOOR}–{CEILING} KiB, not {k}")),
    }
}

/// What a wake-watch asks when its command prints; the command's output
/// rides along in `<gate-output>`.
pub fn wake_prompt(name: &str) -> String {
    format!(
        "Your {name:?} watcher ran its command and it printed something. Read the output below \
         and act on it if it calls for anything; if it needs no action, say so in one line."
    )
}

/// A shell watcher from its parts: `words` are the `/cron` schedule
/// followed by the name (`every 5m build`). Without `wake` it is the
/// built-in no-model kind; with it, a gated agent cron that runs only when
/// the command printed. Returns the spec (the name is its title) and the
/// first fire. Who may create one is the caller's to check: it is a shell
/// command, the operator's alone.
pub fn watcher_spec(
    words: &[&str],
    source: &str,
    command: &str,
    wake: bool,
    now: &jiff::Zoned,
) -> Result<(CronSpec, String, i64), String> {
    let (mut spec, first_at) = CronSpec::from_words(words, source, now)?;
    let name = spec.text.trim().to_string();
    if name.is_empty() {
        return Err("a watcher needs a name after its schedule (every 5m build)".into());
    }
    if wake {
        spec.gate = Some(command.to_string());
        spec.gate_must_print = true;
        spec.text = wake_prompt(&name);
    } else {
        spec.mode = ka_agent_core::CronMode::NoAgent(ka_agent_core::SHELL_WATCH.to_string());
        spec.text = command.to_string();
    }
    Ok((spec, name, first_at))
}

/// What creating a shell watcher says. `hold` is when quiet hours release
/// its first fire.
pub fn watcher_created(
    id: &TaskId,
    name: &str,
    spec: &CronSpec,
    first_at: i64,
    now: &jiff::Zoned,
    hold: Option<i64>,
    wake: bool,
) -> String {
    let when = cadence_words(
        spec.at_local.as_deref(),
        &spec.day_rule(),
        spec.recurrence_ms,
    );
    let mut said = format!(
        "watching {name} ({}) {} — first {}",
        short_id(id.as_str()),
        if when.is_empty() { "once" } else { &when },
        ka_agent_core::when::describe(first_at, now)
    );
    if let Some(until) = hold {
        said.push_str(&format!(
            " — held until {} by quiet hours",
            ka_agent_core::when::describe(until, now)
        ));
    }
    said.push_str(if wake {
        " · asks the model only when the command prints"
    } else {
        " · runs the command with no model; you hear from it only when it prints"
    });
    said
}

/// One line for a live shell watcher (a cron row): its cadence, next fire,
/// name, and whether a model is ever asked.
pub fn watcher_line(task: &Task, now: &jiff::Zoned) -> String {
    let spec = task.payload.as_deref().and_then(CronSpec::from_payload);
    let kind = if spec.as_ref().is_some_and(|s| s.gate_must_print) {
        "wakes the model"
    } else {
        "no model"
    };
    let next = task
        .scheduled_at_ms
        .map(|at| format!(" · next {}", ka_agent_core::when::describe(at, now)))
        .unwrap_or_default();
    let paused = if task.status == TaskStatus::Interrupted {
        " [paused]"
    } else {
        ""
    };
    let when = spec
        .as_ref()
        .map(|s| cadence_words(s.at_local.as_deref(), &s.day_rule(), s.recurrence_ms))
        .unwrap_or_default();
    format!(
        "[{}] {when}{next} — {} ({kind}){paused}",
        short_id(task.id.as_str()),
        task.title
    )
}

/// A live watch an id names: a trigger (webhook or schedule), or a shell
/// watcher (a cron row).
#[derive(Debug)]
pub enum Watch {
    Trigger(Task),
    Watcher(Task),
}

impl Watch {
    pub fn task(&self) -> &Task {
        match self {
            Self::Trigger(task) | Self::Watcher(task) => task,
        }
    }

    /// What replies call it.
    pub fn noun(&self) -> &'static str {
        match self {
            Self::Trigger(_) => "trigger",
            Self::Watcher(_) => "watch",
        }
    }
}

/// Whether a cron row is a shell watcher (`/watch … -- <command>`, either
/// kind).
pub fn is_watcher(task: &Task) -> bool {
    task.payload
        .as_deref()
        .and_then(CronSpec::from_payload)
        .is_some_and(|s| s.mode.is_shell_watch() || s.gate_must_print)
}

/// The one live watch `query` names among `username`'s — the full id, a
/// prefix, or the short tail every listing shows. The operator reaches
/// every subject's. Anything but exactly one match is refused, never
/// guessed: a plain cron that shares the prefix is no watch and does not
/// count, two watches of either kind do.
pub fn resolve_watch(store: &Store, query: &str, username: &str) -> Result<Watch, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("missing id".into());
    }
    let operator = username == ka_agent_core::OPERATOR_USER;
    let triggers = if operator {
        store.trigger_tasks()
    } else {
        store.trigger_tasks_for_user(username)
    }
    .map_err(|e| format!("store: {e}"))?;
    let triggers: Vec<Task> = triggers
        .into_iter()
        .filter(|t| id_matches(t.id.as_str(), query))
        .collect();
    let crons = if operator {
        store.cron_tasks()
    } else {
        store.cron_tasks_for_user(username)
    }
    .map_err(|e| format!("store: {e}"))?;
    let watchers: Vec<Task> = crons
        .into_iter()
        .filter(|t| id_matches(t.id.as_str(), query) && is_watcher(t))
        .collect();
    match (triggers.as_slice(), watchers.as_slice()) {
        ([], []) => Err(format!(
            "nothing watched matches {query:?} — a removed one cannot be changed; the list \
             shows the live ones"
        )),
        ([trigger], []) => Ok(Watch::Trigger(trigger.clone())),
        ([], [watcher]) => Ok(Watch::Watcher(watcher.clone())),
        _ => Err(format!(
            "{query:?} matches several watches — use more of the id (the list shows them)"
        )),
    }
}

/// Pause a watch (kept, not fired until resumed). A paused webhook keeps
/// collecting its deliveries.
pub fn pause_watch(store: &Store, watch: &Watch) -> Result<(), String> {
    match watch {
        Watch::Trigger(task) => pause(store, task),
        Watch::Watcher(task) => cron_ops::pause(store, task),
    }
}

/// Remove a watch for good.
pub fn remove_watch(store: &Store, watch: &Watch) -> Result<(), String> {
    match watch {
        Watch::Trigger(task) => remove(store, task),
        Watch::Watcher(task) => cron_ops::remove(store, task),
    }
}

/// Lift the pause on a watch: a schedule trigger or a watcher at its next
/// occurrence (missed ones skipped), a webhook for its next delivery.
/// Returns what to expect and when.
pub fn resume_watch(
    store: &Store,
    watch: &Watch,
    now: &jiff::Zoned,
) -> Result<(&'static str, Option<i64>), String> {
    match watch {
        Watch::Trigger(task) => resume(store, task, now),
        Watch::Watcher(task) => cron_ops::resume(store, task, now).map(|next| ("next", Some(next))),
    }
}

/// Fire a watch on the next tick, then again on schedule. A webhook
/// refuses: it fires when something POSTs to it. A paused one refuses, as
/// `cron run` does (a run would silently lift the pause).
pub fn fire_watch(store: &Store, watch: &Watch) -> Result<(), String> {
    let short = short_id(watch.task().id.as_str());
    if watch.task().status == TaskStatus::Interrupted {
        return Err(format!(
            "{short} is paused — resume it to re-arm it on its schedule"
        ));
    }
    match watch {
        Watch::Trigger(task) => fire_now(store, task),
        Watch::Watcher(task) => cron_ops::trigger(store, task),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn watcher(name: &str, wake: bool) -> Task {
        let now: jiff::Zoned = "2026-10-29T10:00:00+01:00[Europe/Madrid]".parse().unwrap();
        let words = ["every", "1h", name];
        let (spec, title, first_at) =
            watcher_spec(&words, "console", "make test", wake, &now).unwrap();
        assert_eq!(title, name);
        let mut task = Task::new(title, "cron", false);
        task.scheduled_at_ms = Some(first_at);
        task.payload = Some(spec.to_payload());
        task
    }

    #[test]
    fn a_watcher_spec_names_its_kind_and_keeps_the_grammar() {
        let now: jiff::Zoned = "2026-10-29T10:00:00+01:00[Europe/Madrid]".parse().unwrap();
        let (quiet, name, first) = watcher_spec(
            &["every", "1h", "build"],
            "console",
            "make test",
            false,
            &now,
        )
        .unwrap();
        assert_eq!(name, "build");
        assert!(quiet.mode.is_shell_watch());
        assert_eq!(quiet.text, "make test");
        assert!(first > now.timestamp().as_millisecond());
        assert_eq!(
            cadence_words(
                quiet.at_local.as_deref(),
                &quiet.day_rule(),
                quiet.recurrence_ms
            ),
            "every 1h"
        );
        let (loud, _, _) =
            watcher_spec(&["every", "1h", "ci"], "console", "git fetch", true, &now).unwrap();
        assert_eq!(loud.mode, ka_agent_core::CronMode::Agent);
        assert_eq!(loud.gate.as_deref(), Some("git fetch"));
        assert!(loud.gate_must_print);
        assert!(loud.text.starts_with("Your \"ci\" watcher"));
        // The name is the schedule's last words; without one there is no watcher.
        assert!(watcher_spec(&["every", "1h"], "console", "x", false, &now).is_err());
        assert!(watcher_spec(&["every", "fortnight"], "console", "x", false, &now).is_err());
    }

    #[test]
    fn the_size_cap_is_the_same_on_every_surface() {
        assert_eq!(body_cap_kib(None).unwrap(), None);
        for kib in [16, 32, 64] {
            assert_eq!(body_cap_kib(Some(kib)).unwrap(), Some(kib as usize * 1024));
        }
        assert!(body_cap_kib(Some(8)).unwrap_err().contains("16–64"));
        assert!(body_cap_kib(Some(65)).is_err());
    }

    #[test]
    fn a_watch_id_resolves_a_trigger_or_a_watcher_and_never_guesses() {
        let store = Store::open_in_memory().unwrap();
        let session = ka_agent_core::Session::new_for_user(
            std::env::temp_dir(),
            ka_agent_core::OPERATOR_USER,
            ka_agent_core::ADMIN_ROLE,
        );
        store.insert_session(&session).unwrap();
        let hook = {
            let spec = webhook_spec(
                &store,
                "console",
                &WebhookArgs {
                    hook_path: "ci/ping",
                    prompt: "triage",
                    ..WebhookArgs::default()
                },
            )
            .unwrap();
            let mut task = Task::new("hook ci/ping".into(), "trigger", false);
            task.session = Some(session.id.clone());
            task.payload = Some(spec.to_payload());
            store.insert_task(&task).unwrap();
            task
        };
        let build = watcher("build", false);
        store.insert_task(&build).unwrap();
        // A plain cron is no watch.
        let plain = Task::new("plain".into(), "cron", false);
        store.insert_task(&plain).unwrap();

        let found = resolve_watch(
            &store,
            ka_agent_core::ids::short_id(hook.id.as_str()),
            ka_agent_core::OPERATOR_USER,
        )
        .unwrap();
        assert_eq!(found.noun(), "trigger");
        let found = resolve_watch(
            &store,
            ka_agent_core::ids::short_id(build.id.as_str()),
            ka_agent_core::OPERATOR_USER,
        )
        .unwrap();
        assert_eq!(found.noun(), "watch");
        assert!(
            resolve_watch(
                &store,
                ka_agent_core::ids::short_id(plain.id.as_str()),
                ka_agent_core::OPERATOR_USER
            )
            .is_err()
        );
        assert!(
            resolve_watch(&store, "task_", ka_agent_core::OPERATOR_USER)
                .unwrap_err()
                .contains("matches several watches")
        );
        assert!(
            resolve_watch(&store, "zzzzzzzz", ka_agent_core::OPERATOR_USER)
                .unwrap_err()
                .contains("nothing watched matches")
        );
        // A member reaches none of the operator's.
        assert!(
            resolve_watch(
                &store,
                ka_agent_core::ids::short_id(hook.id.as_str()),
                "ana"
            )
            .is_err()
        );
        // The operations answer through either kind.
        let found = resolve_watch(
            &store,
            ka_agent_core::ids::short_id(build.id.as_str()),
            ka_agent_core::OPERATOR_USER,
        )
        .unwrap();
        assert!(fire_watch(&store, &found).is_ok());
        pause_watch(&store, &found).unwrap();
        let paused = resolve_watch(
            &store,
            ka_agent_core::ids::short_id(build.id.as_str()),
            ka_agent_core::OPERATOR_USER,
        )
        .unwrap();
        assert!(
            fire_watch(&store, &paused)
                .unwrap_err()
                .contains("is paused — resume it")
        );
        assert!(
            resume_watch(
                &store,
                &paused,
                &jiff::Timestamp::now().to_zoned(jiff::tz::TimeZone::UTC)
            )
            .unwrap()
            .1
            .is_some()
        );
        remove_watch(&store, &paused).unwrap();
        assert!(
            resolve_watch(
                &store,
                ka_agent_core::ids::short_id(build.id.as_str()),
                ka_agent_core::OPERATOR_USER
            )
            .is_err()
        );
    }

    #[test]
    fn a_list_line_shows_a_trigger_s_contract() {
        let store = Store::open_in_memory().unwrap();
        let mut args = WebhookArgs {
            hook_path: "ci/ping",
            prompt: "triage",
            ..WebhookArgs::default()
        };
        args.contract = Some(
            ka_agent_core::TaskContract::new(
                "triage",
                &["out.rs".to_string()],
                &[],
                &["bash".to_string()],
            )
            .unwrap(),
        );
        let mut task = Task::new("hook ci/ping".into(), "trigger", false);
        task.payload = Some(
            webhook_spec(&store, "operator", &args)
                .unwrap()
                .to_payload(),
        );
        let now = jiff::Zoned::now();
        let line = list_line(&task, &now, None);
        assert!(
            line.ends_with(" · contract=[allow out.rs · confirm bash]"),
            "{line}"
        );
        // A trigger's outcome comes from its prompt when it gave none.
        let spec = TriggerSpec::from_payload(task.payload.as_deref().unwrap()).unwrap();
        assert_eq!(spec.contract.unwrap().outcome, "triage");
        // A trigger without one says nothing about it.
        args.contract = None;
        task.payload = Some(
            webhook_spec(&store, "operator", &args)
                .unwrap()
                .to_payload(),
        );
        let line = list_line(&task, &now, None);
        assert!(!line.contains("contract"), "{line}");
    }

    #[test]
    fn a_hook_path_is_a_url_piece_three_segments_deep_at_most() {
        assert!(valid_hook_path("ci/ping_v2") && valid_hook_path("a"));
        assert!(!valid_hook_path("a/b/c/d"));
        assert!(!valid_hook_path("bad path!"));
        assert!(!valid_hook_path(""));
        assert_eq!(normalize_hook_path(" /ci/ping/ ").unwrap(), "ci/ping");
        assert!(normalize_hook_path("nope//x").is_err());
    }

    #[test]
    fn a_filter_must_compile_and_a_secret_name_must_be_a_file_name() {
        assert!(check_filter(r#""status":"failed""#).is_ok());
        assert!(check_filter("([)").is_err());
        let store = Store::open_in_memory().unwrap();
        let args = WebhookArgs {
            hook_path: "ci/ping",
            prompt: "triage it",
            secret: Some("not a file name"),
            ..WebhookArgs::default()
        };
        assert!(
            webhook_spec(&store, "operator", &args)
                .unwrap_err()
                .contains("[a-z0-9._-] only")
        );
    }

    #[test]
    fn a_webhook_spec_needs_a_prompt_and_a_free_lane() {
        let store = Store::open_in_memory().unwrap();
        let args = WebhookArgs {
            hook_path: "ci/ping",
            prompt: "   ",
            ..WebhookArgs::default()
        };
        assert!(
            webhook_spec(&store, "operator", &args)
                .unwrap_err()
                .contains("needs a prompt")
        );
        let spec = webhook_spec(
            &store,
            "telegram:42",
            &WebhookArgs {
                hook_path: "/ci/ping",
                prompt: " triage the CI event ",
                filter: Some("passed"),
                ..WebhookArgs::default()
            },
        )
        .unwrap();
        assert_eq!(spec.hook_path.as_deref(), Some("ci/ping"));
        assert_eq!(spec.text, "triage the CI event");
        assert_eq!(spec.secret.as_deref(), Some("trigger.ci-ping"));
        assert_eq!(spec.filter.as_deref(), Some("passed"));
        assert_eq!(spec.source, "telegram:42");
        assert_eq!(spec.kind, TriggerKind::Webhook);
        // Once it is live the lane is taken, and the refusal names the holder.
        let session = ka_agent_core::Session::new_for_user(
            std::env::temp_dir(),
            "kagent",
            ka_agent_core::ADMIN_ROLE,
        );
        store.insert_session(&session).unwrap();
        let mut task = Task::new("hook ci/ping".into(), "trigger", false);
        task.session = Some(session.id.clone());
        task.payload = Some(spec.clone().to_payload());
        store.insert_task(&task).unwrap();
        let taken = WebhookArgs {
            hook_path: "ci/ping",
            prompt: "x",
            ..WebhookArgs::default()
        };
        let again = webhook_spec(&store, "operator", &taken).unwrap_err();
        assert!(
            again.contains(&short_id(task.id.as_str()).to_string()),
            "{again}"
        );
    }
}

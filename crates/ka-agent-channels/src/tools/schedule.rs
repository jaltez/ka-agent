//! `cron_list` / `cron_manage`: scheduled jobs and inbound triggers. Split
//! from the old combined `cron_manage` (2.3): listing is a read, changes
//! are `Schedule`. The model may schedule agent jobs and create triggers
//! (`watch`, `webhook`); it may never create a shell watcher — that is a
//! shell command, the operator's alone.

use ka_agent_runtime::trigger_ops::{self, WebhookArgs};
use ka_agent_store::Store;
use serde_json::{Value, json};

use super::{ToolCtx, ToolFuture, turn_principal};

/// Shortest recurrence the model may schedule: every fire is a full agent
/// turn, so a runaway `every 1s` would burn the budget in minutes.
use ka_agent_core::task::MIN_CRON_EVERY_MS as MIN_MODEL_CRON_EVERY_MS;
/// Live jobs the model may hold at once, crons and triggers together (the
/// operator's own do not count).
const MAX_MODEL_JOBS: usize = 50;

pub(crate) fn list_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "description": "a cron or trigger id or prefix: its last runs instead of the list"}
        }
    })
}

pub(crate) fn list<'a>(ctx: &'a ToolCtx, args: Value) -> ToolFuture<'a> {
    Box::pin(async move {
        // With an id, the question is "did it fire?": its last runs.
        if let Some(id) = args["id"]
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            return runs_of(ctx, id);
        }
        // A subject sees only their own jobs; the operator every subject's.
        let who = turn_principal(ctx);
        let (crons, triggers) = if who.is_admin() {
            (ctx.store.cron_tasks(), ctx.store.trigger_tasks())
        } else {
            (
                ctx.store.cron_tasks_for_user(&who.username),
                ctx.store.trigger_tasks_for_user(&who.username),
            )
        };
        let crons = crons.map_err(|e| format!("store: {e}"))?;
        let triggers = triggers.map_err(|e| format!("store: {e}"))?;
        let now = ctx.runtime.now_zoned();
        let mut out = String::new();
        if !crons.is_empty() {
            out.push_str(&crate::commands::cron_list_text(&crons, &now));
        }
        if !triggers.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            let base = trigger_ops::hook_base(&ctx.store);
            out.push_str("triggers:\n");
            out.push_str(
                &triggers
                    .iter()
                    .map(|t| trigger_ops::list_line(t, &now, base.as_deref()))
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        if out.is_empty() {
            Ok("no crons".to_string())
        } else {
            Ok(out)
        }
    })
}

pub(crate) fn manage_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["schedule", "watch", "webhook", "pause", "resume", "remove", "trigger"],
                "description": "what to do: schedule = an agent job on a schedule; watch = the same prompt as a trigger that runs in its own session with machine memory only; webhook = each POST to a lane starts a turn"
            },
            "text": {"type": "string", "description": "the prompt a scheduled run sends (schedule, watch) or what to do with each delivery (webhook)"},
            "in": {"type": "string", "description": "one-shot delay, e.g. '10m' (schedule, watch)"},
            "every": {"type": "string", "description": "interval, e.g. '1h' (schedule, watch; min 60s)"},
            "repeat": {"type": "string", "description": "local-time recurrence, e.g. 'every day at 08:00' (schedule, watch)"},
            "at": {"type": "string", "description": "absolute RFC 3339 with the operator offset (schedule, watch)"},
            "path": {"type": "string", "description": "webhook path under /api/hook, e.g. 'ci/ping' (webhook)"},
            "filter": {"type": "string", "description": "regex the delivery body must match, else nothing runs (webhook, optional)"},
            "max_body_kib": {"type": "integer", "description": "largest delivery accepted, in KiB, 16-64 (webhook, optional)"},
            "preflight": {"type": "boolean", "description": "let a cheap no-tool pass decide first whether a delivery is worth a turn (webhook, optional)"},
            "allow": {"type": "array", "items": {"type": "string"}, "description": "task contract, optional (schedule, watch, webhook): workspace-relative globs the job's turns may write (e.g. [\"CHANGELOG.md\", \"src/**\"]); a write anywhere else asks, and a webhook or schedule fire, where nobody can answer, is denied. Needs 'forbid' or 'confirm' otherwise it is the contract's whole clause set"},
            "forbid": {"type": "array", "items": {"type": "string"}, "description": "task contract: globs the job's turns never write, in any mode (e.g. [\".env*\",\".git/**\"])"},
            "confirm": {"type": "array", "items": {"type": "string"}, "description": "task contract: tools that always ask a person under this job (e.g. [\"bash\", \"github__*\"]). Path clauses do not bind shell commands: add \"bash\" here to gate them"},
            "outcome": {"type": "string", "description": "task contract: what the job is for, one line shown to the model each turn; defaults to 'text' (optional)"},
            "id": {"type": "string", "description": "cron or trigger id or prefix (pause/resume/remove/trigger)"}
        },
        "required": ["action"]
    })
}

/// The contract the model gave, if any: at least one clause, the outcome
/// defaulting to the prompt. A refused contract is the error — never an
/// unconstrained job.
fn contract_of(args: &Value, prompt: &str) -> Result<Option<ka_agent_core::TaskContract>, String> {
    let lists: Vec<Vec<String>> = ["allow", "forbid", "confirm"]
        .iter()
        .map(|key| match &args[key] {
            Value::Null => Ok(Vec::new()),
            Value::Array(items) => items
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("'{key}' is a list of strings"))
                })
                .collect(),
            _ => Err(format!("'{key}' is a list of strings")),
        })
        .collect::<Result<_, _>>()?;
    let outcome = match &args["outcome"] {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        _ => return Err("'outcome' is a string".into()),
    };
    if lists.iter().all(Vec::is_empty) && outcome.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        ka_agent_core::TaskContract::new(outcome, &lists[0], &lists[1], &lists[2])?
            .finished(prompt)?,
    ))
}

/// The schedule the model gave: exactly one of `in`, `every`, `repeat` or
/// `at`.
struct When {
    recurrence_ms: Option<i64>,
    first_at_ms: i64,
    /// The anchored local-time rule (`repeat`).
    anchored: Option<(ka_agent_core::when::DayRule, (u8, u8))>,
}

impl When {
    /// How a reply names it.
    fn said(&self) -> String {
        match (&self.anchored, self.recurrence_ms) {
            (Some((rule, (hh, mm))), _) => format!("{} at {hh:02}:{mm:02}", rule.describe()),
            (None, Some(ms)) => format!("every {}", crate::commands::fmt_interval(ms)),
            (None, None) => "once".to_string(),
        }
    }
}

fn parse_when(args: &Value, now: &jiff::Zoned) -> Result<When, String> {
    let every = args["every"].as_str();
    let once = args["in"].as_str();
    let at = args["at"].as_str();
    let mut anchored: Option<(ka_agent_core::when::DayRule, (u8, u8))> = None;
    if let Some(repeat) = args["repeat"].as_str() {
        if every.is_some() || once.is_some() || at.is_some() {
            return Err("give 'repeat' alone (not with 'in', 'every' or 'at')".into());
        }
        let words: Vec<&str> = repeat.split_whitespace().collect();
        let words = words.strip_prefix(&["every"]).unwrap_or(&words);
        let (rule, clock, used) = ka_agent_core::when::parse_recurrence(words).ok_or_else(|| {
            format!(
                "bad 'repeat' {repeat:?}: use e.g. 'every weekday at 9', 'every mon,wed at 18:00', \
                 'every month on the 1st at 9'"
            )
        })?;
        if used != words.len() {
            return Err(format!(
                "bad 'repeat' {repeat:?}: unexpected words after the time"
            ));
        }
        anchored = Some((rule, clock));
    }
    let (recurrence_ms, first_at_ms) = match (every, once, at) {
        _ if anchored.is_some() => {
            let (rule, (hh, mm)) = anchored.clone().ok_or("internal: repeat")?;
            (
                Some(86_400_000),
                ka_agent_core::when::next_local(hh, mm, &rule, now),
            )
        }
        (Some(d), None, None) => {
            let ms = ka_agent_core::parse_duration(d)
                .ok_or_else(|| format!("bad duration {d:?}; use Ns, Nm, Nh or Nd"))?;
            if ms < MIN_MODEL_CRON_EVERY_MS {
                return Err(format!(
                    "'every' must be at least {}s — each run is a full agent turn",
                    MIN_MODEL_CRON_EVERY_MS / 1000
                ));
            }
            (Some(ms as i64), ka_agent_core::now_ms() + ms as i64)
        }
        (None, Some(d), None) => {
            let ms = ka_agent_core::parse_duration(d)
                .ok_or_else(|| format!("bad duration {d:?}; use Ns, Nm, Nh or Nd"))?;
            (None, ka_agent_core::now_ms() + ms as i64)
        }
        (None, None, Some(rfc3339)) => {
            let ts: jiff::Timestamp = rfc3339.parse().map_err(|e| {
                format!(
                    "bad 'at' {rfc3339:?}: {e} (use RFC 3339 with offset, e.g. \
                     2026-10-20T09:00:00+02:00)"
                )
            })?;
            if ts.as_millisecond() <= ka_agent_core::now_ms() {
                return Err("'at' is in the past".into());
            }
            (None, ts.as_millisecond())
        }
        _ => {
            return Err(
                "give exactly one of 'in' (one-shot), 'every' (interval), 'repeat' (local-time days) or 'at' (absolute RFC 3339)".into(),
            );
        }
    };
    Ok(When {
        recurrence_ms,
        first_at_ms,
        anchored,
    })
}

/// The creator of a job the model asks for, once the two refusals pass: a
/// private conversation schedules nothing (the job would outlive it), and
/// a scheduled job's turn schedules nothing more (a cron that creates
/// crons runs away).
fn guard_new_job(ctx: &ToolCtx) -> Result<ka_agent_core::Principal, String> {
    let who = turn_principal(ctx);
    if ctx.runtime.session_private_for(&who) {
        return Err(
            "this is a private conversation — nothing it schedules may outlive it; /new first"
                .into(),
        );
    }
    // The turn source is the live one — no store meta row in between.
    if ctx
        .runtime
        .current_turn_source_for(&who)
        .is_some_and(|s| s == "cron" || s.starts_with("cron:"))
    {
        return Err(
            "refused: this turn was started by a scheduled job, and scheduled jobs cannot schedule more (ask the operator to add it)".into(),
        );
    }
    Ok(who)
}

/// Live jobs the model itself created, crons and triggers alike.
fn live_model_jobs(store: &Store) -> Result<usize, String> {
    let crons = store
        .cron_tasks()
        .map_err(|e| format!("store: {e}"))?
        .iter()
        .filter(|t| {
            t.payload
                .as_deref()
                .and_then(ka_agent_core::CronSpec::from_payload)
                .is_some_and(|c| c.source == "kagent")
        })
        .count();
    let triggers = store
        .trigger_tasks()
        .map_err(|e| format!("store: {e}"))?
        .iter()
        .filter(|t| {
            t.payload
                .as_deref()
                .and_then(ka_agent_core::TriggerSpec::from_payload)
                .is_some_and(|s| s.source == "kagent")
        })
        .count();
    Ok(crons + triggers)
}

/// `schedule`: a cron the creator's role runs on its schedule. `watch`:
/// the same prompt as a schedule trigger — its own session, machine
/// memory only, nothing back into the conversation.
fn schedule_job(ctx: &ToolCtx, args: &Value, as_trigger: bool) -> Result<String, String> {
    let who = guard_new_job(ctx)?;
    let text = args["text"].as_str().ok_or("missing 'text'")?;
    if text.trim().is_empty() {
        return Err("text must not be empty".into());
    }
    let when = parse_when(args, &ctx.runtime.now_zoned())?;
    let contract = contract_of(args, text)?;
    let live = live_model_jobs(&ctx.store)?;
    if live >= MAX_MODEL_JOBS {
        return Err(format!(
            "{live} model-scheduled jobs are live (limit {MAX_MODEL_JOBS}) — remove some first"
        ));
    }
    // The job belongs to the turn's role: a subject's scheduled prompt
    // must fire as that subject, never as the operator.
    let mut spec = ka_agent_core::CronSpec {
        text: text.to_string(),
        source: "kagent".into(),
        recurrence_ms: when.recurrence_ms,
        mode: ka_agent_core::CronMode::Agent,
        at_local: when
            .anchored
            .as_ref()
            .map(|(_, (hh, mm))| format!("{hh:02}:{mm:02}")),
        weekdays: Vec::new(),
        month_day: None,
        gate: None,
        role: (who.role != ka_agent_core::ADMIN_ROLE).then_some(who.role.clone()),
        username: Some(who.username.clone()),
        tools: Vec::new(),
        gate_must_print: false,
        contract: contract.clone(),
    };
    if let Some((rule, _)) = &when.anchored {
        spec.set_day_rule(rule);
    }
    if as_trigger {
        let trigger = ka_agent_core::TriggerSpec::from_schedule(spec, String::new());
        let id = ctx
            .runtime
            .add_trigger(trigger, Some(when.first_at_ms), &who)
            .map_err(|e| e.to_string())?;
        let now = ctx.runtime.now_zoned();
        let reply = format!(
            "{} ({})",
            trigger_ops::schedule_created(
                &id,
                when.first_at_ms,
                &now,
                ctx.runtime.quiet_hours_hold(when.first_at_ms),
            ),
            when.said()
        );
        Ok(ka_agent_core::reply_with_contract(reply, contract.as_ref()))
    } else {
        let mut task = ka_agent_core::Task::new(spec.text.clone(), "cron", false);
        task.scheduled_at_ms = Some(when.first_at_ms);
        task.payload = Some(spec.to_payload());
        ctx.store
            .insert_task(&task)
            .map_err(|e| format!("insert: {e}"))?;
        let reply = format!(
            "cron {} scheduled ({})",
            ka_agent_core::ids::short_id(task.id.as_str()),
            when.said()
        );
        Ok(ka_agent_core::reply_with_contract(reply, contract.as_ref()))
    }
}

/// `webhook`: each POST to `/api/hook/<path>` starts a turn with the
/// delivery appended. The lane answers 404 until the operator sets its
/// secret — the reply says which.
fn add_webhook(ctx: &ToolCtx, args: &Value) -> Result<String, String> {
    let who = guard_new_job(ctx)?;
    let path = args["path"]
        .as_str()
        .ok_or("missing 'path' (e.g. 'ci/ping')")?;
    let prompt = args["text"].as_str().ok_or("missing 'text'")?;
    let contract = contract_of(args, prompt)?;
    let max_body_kib = args["max_body_kib"]
        .as_u64()
        .or_else(|| args["max_body_kib"].as_str().and_then(|s| s.parse().ok()));
    let max_body_bytes =
        trigger_ops::body_cap_kib(max_body_kib).map_err(|e| format!("max_body_kib: {e}"))?;
    let spec = trigger_ops::webhook_spec(
        &ctx.store,
        "kagent",
        &WebhookArgs {
            hook_path: path,
            prompt,
            secret: None,
            filter: args["filter"].as_str(),
            max_body_bytes,
            tools: Vec::new(),
            preflight: args["preflight"].as_bool().unwrap_or(false),
            contract: contract.clone(),
        },
    )?;
    let live = live_model_jobs(&ctx.store)?;
    if live >= MAX_MODEL_JOBS {
        return Err(format!(
            "{live} model-scheduled jobs are live (limit {MAX_MODEL_JOBS}) — remove some first"
        ));
    }
    let id = ctx
        .runtime
        .add_trigger(spec.clone(), None, &who)
        .map_err(|e| e.to_string())?;
    Ok(ka_agent_core::reply_with_contract(
        trigger_ops::webhook_created(&ctx.store, &id, &spec),
        contract.as_ref(),
    ))
}

/// The cron or trigger `id` names, and what replies call it. A subject
/// only reaches their own; an admin manages all. Either side may be the
/// ambiguous one, and that is said; an id that names nothing is said too.
fn resolve_job(ctx: &ToolCtx, id: &str) -> Result<(ka_agent_core::Task, &'static str), String> {
    use ka_agent_runtime::{cron_ops, trigger_ops};
    let who = turn_principal(ctx);
    let cron = cron_ops::resolve_for(
        &ctx.store,
        id,
        (!who.is_admin()).then_some(who.username.as_str()),
    );
    let trigger = trigger_ops::resolve_for(&ctx.store, id, &who.username);
    match (cron, trigger) {
        (Ok(task), Err(_)) => Ok((task, "cron")),
        (Err(_), Ok(task)) => Ok((task, "trigger")),
        (Ok(_), Ok(_)) => Err(format!(
            "{id:?} matches both a cron and a trigger — use more of the id"
        )),
        (Err(why), Err(trigger_why)) => {
            if why.contains("matches several") {
                return Err(why);
            }
            if trigger_why.contains("matches several") {
                return Err(trigger_why);
            }
            // A subject never learns whose job an id is.
            if !who.is_admin() {
                return Err(format!(
                    "no cron {id:?} of yours matches — cron_list shows yours"
                ));
            }
            Err(format!(
                "no cron or trigger matches {id:?} — a finished or removed one cannot be \
                 changed; cron_list shows the live ones"
            ))
        }
    }
}

/// The last runs of the cron or trigger `id` names: the answer to "did it
/// fire?".
fn runs_of(ctx: &ToolCtx, id: &str) -> Result<String, String> {
    use ka_agent_runtime::trigger_ops;
    let (task, noun) = resolve_job(ctx, id)?;
    let short = ka_agent_core::ids::short_id(task.id.as_str());
    let runs = ctx
        .store
        .runs_for(task.id.as_str(), 20)
        .map_err(|e| format!("store: {e}"))?;
    if runs.is_empty() {
        return Ok(format!("{noun} {short}: no runs yet"));
    }
    Ok(format!(
        "{noun} {short}:\n{}",
        trigger_ops::runs_text(&runs, &ctx.runtime.now_zoned())
    ))
}

/// `pause` / `resume` / `remove` / `trigger` over a cron or a trigger the
/// id names.
fn operate(ctx: &ToolCtx, args: &Value, action: &str) -> Result<String, String> {
    use ka_agent_runtime::{cron_ops, trigger_ops};
    let (task, noun) = resolve_job(ctx, args["id"].as_str().unwrap_or(""))?;
    let short = ka_agent_core::ids::short_id(task.id.as_str());
    match (noun, action) {
        ("cron", "pause") => {
            cron_ops::pause(&ctx.store, &task).map(|()| format!("cron {short} paused"))
        }
        ("cron", "remove") => {
            cron_ops::remove(&ctx.store, &task).map(|()| format!("cron {short} removed"))
        }
        ("cron", "trigger") => cron_ops::trigger(&ctx.store, &task)
            .map(|()| format!("cron {short} armed; fires on the next scheduler tick")),
        ("cron", _) => {
            let now = ctx.runtime.now_zoned();
            cron_ops::resume(&ctx.store, &task, &now).map(|next| {
                format!(
                    "cron {short} resumed — next {}",
                    ka_agent_core::when::describe(next, &now)
                )
            })
        }
        ("trigger", "pause") => {
            trigger_ops::pause(&ctx.store, &task).map(|()| format!("trigger {short} paused"))
        }
        ("trigger", "remove") => {
            trigger_ops::remove(&ctx.store, &task).map(|()| format!("trigger {short} removed"))
        }
        ("trigger", "trigger") => trigger_ops::fire_now(&ctx.store, &task)
            .map(|()| format!("trigger {short} armed; fires on the next scheduler tick")),
        _ => {
            let now = ctx.runtime.now_zoned();
            trigger_ops::resume(&ctx.store, &task, &now).map(|(what, next)| {
                format!(
                    "trigger {short} resumed — {what}{}",
                    next.map(|ms| format!(" {}", ka_agent_core::when::describe(ms, &now)))
                        .unwrap_or_default()
                )
            })
        }
    }
}

pub(crate) fn manage<'a>(ctx: &'a ToolCtx, args: Value) -> ToolFuture<'a> {
    Box::pin(async move {
        let action = args["action"].as_str().ok_or("missing 'action'")?;
        match action {
            "schedule" | "watch" => schedule_job(ctx, &args, action == "watch"),
            "webhook" => add_webhook(ctx, &args),
            "pause" | "resume" | "remove" | "trigger" => operate(ctx, &args, action),
            other => Err(format!(
                "unknown action {other:?}; use schedule|watch|webhook|pause|resume|remove|trigger"
            )),
        }
    })
}

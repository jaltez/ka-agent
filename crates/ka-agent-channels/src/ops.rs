//! The operator protocol: every operation a client can ask of a host,
//! written once and served by every transport — the local admin endpoint
//! (`apps/ka-agent/src/ipc`: a socket on Unix, a pipe on Windows), the local
//! chat's host, and the web panel's JSON routes. A transport parses its
//! framing and decides who may call and which operations it serves; what an
//! operation does lives here, so no transport keeps a copy of it. The
//! contract is `docs/contract/admin-socket.md`.

use std::sync::Arc;

use ka_agent_core::{DaemonConfig, Principal};
use ka_agent_runtime::paths::Paths;
use ka_agent_runtime::{AgentEvent, Envelope, EventBus, Runtime};
use ka_agent_store::Store;
use serde::Serialize;
use serde_json::{Value, json};

use crate::commands::{self, Outcome};
use crate::refs;
use crate::tools::{self, ToolCtx};

/// The seq of an envelope meant for one client alone (a router reply, a
/// status answer): it is no bus envelope, so it takes no sequence number.
const CLIENT_SEQ: u64 = 0;

/// How many turns `history` answers with at most.
const HISTORY_MAX: usize = 100;

/// Where a line said on a stream comes from.
const CONSOLE: &str = "console";

/// Everything an operation needs from the host it runs in.
#[derive(Clone)]
pub struct OpCtx {
    pub runtime: Runtime,
    pub store: Arc<Store>,
    pub bus: Arc<EventBus>,
    /// Who the operations act for and report on.
    actor: Principal,
    /// The envelope source of what is submitted here (`cli`, `api`,
    /// `web:<user>`): the router reads it (a watcher runs a shell command,
    /// the operator's own, from local sources only) and it names where the
    /// turn's events land.
    source: String,
    /// The config file `reload` re-reads.
    config: Option<std::path::PathBuf>,
    /// The host's shutdown signal, for `shutdown`.
    shutdown: Option<tokio::sync::watch::Sender<bool>>,
}

impl OpCtx {
    /// The operator's context, submitting as `cli`.
    pub fn new(runtime: Runtime, store: Arc<Store>, bus: Arc<EventBus>) -> Self {
        Self {
            runtime,
            store,
            bus,
            actor: Principal::operator(),
            source: "cli".into(),
            config: None,
            shutdown: None,
        }
    }

    /// Submit as this source instead of `cli`.
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = source.into();
        self
    }

    /// Act for this principal instead of the operator.
    pub fn with_actor(mut self, actor: Principal) -> Self {
        self.actor = actor;
        self
    }

    /// Serve `reload` from this config file.
    pub fn with_config(mut self, config: std::path::PathBuf) -> Self {
        self.config = Some(config);
        self
    }

    /// Serve `shutdown` with the host's shutdown signal.
    pub fn with_shutdown(mut self, shutdown: tokio::sync::watch::Sender<bool>) -> Self {
        self.shutdown = Some(shutdown);
        self
    }
}

/// Run the operation `req` names (`{"op":…, …}`) and shape its reply: the
/// JSON a transport writes back as it is. `attach` is a stream a transport
/// serves itself, not an operation that runs through here.
pub async fn run(ctx: &OpCtx, req: &Value) -> Value {
    let text = |name: &str| req.get(name).and_then(|v| v.as_str()).unwrap_or_default();
    let flag = |name: &str| req.get(name).and_then(|v| v.as_bool()).unwrap_or(false);
    let number = |name: &str, default: usize| {
        req.get(name)
            .and_then(|v| v.as_u64())
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(default)
    };
    // A JSON array of strings (`[]` when absent): the form's checkbox set.
    let list = |name: &str| {
        req.get(name)
            .and_then(|v| v.as_array())
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| row.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    // The same, but absent stays absent: a field the form did not carry.
    let opt_list = |name: &str| {
        req.get(name).and_then(|v| v.as_array()).map(|rows| {
            rows.iter()
                .filter_map(|row| row.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
    };
    match req.get("op").and_then(|o| o.as_str()).unwrap_or_default() {
        "status" => status(ctx),
        "shutdown" => shutdown(ctx),
        "reload" => reload(ctx, flag("restart_worker")).await,
        "command" => command(ctx, text("text")).await,
        "notify" => notify(ctx, text("text")),
        "ask" => ask(ctx, text("text"), flag("background"), flag("wait")).await,
        "say" => said(ctx, text("text")).await,
        "history" => history(ctx, number("limit", 20)),
        // Accounts (ADR-0004): the users and groups pages, written once.
        "users" => json!({"ok": true, "report": users(ctx)}),
        "groups" => json!({"ok": true, "groups": groups(ctx)}),
        "user_invite" => match invite(ctx, text("role"), &list("groups")) {
            Ok(made) => json!({"ok": true, "invite": made}),
            Err(e) => json!({"error": e}),
        },
        "user_edit" => match user_edit(
            ctx,
            text("username"),
            text("role"),
            text("quota"),
            &list("groups"),
        ) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": e}),
        },
        "user_disable" => match user_state(ctx, text("username"), true) {
            Ok(note) => json!({"ok": true, "note": note}),
            Err(e) => json!({"error": e}),
        },
        "user_enable" => match user_state(ctx, text("username"), false) {
            Ok(note) => json!({"ok": true, "note": note}),
            Err(e) => json!({"error": e}),
        },
        "user_reset" => match user_reset(ctx, text("username")) {
            Ok(made) => json!({"ok": true, "invite": made}),
            Err(e) => json!({"error": e}),
        },
        "user_export" => match user_export(ctx, text("username")) {
            Ok(path) => json!({"ok": true, "path": path}),
            Err(e) => json!({"error": e}),
        },
        "user_purge" => match user_purge(ctx, text("username"), text("confirm")) {
            Ok(note) => json!({"ok": true, "note": note}),
            Err(e) => json!({"error": e}),
        },
        "group_save" => match group_save(
            ctx,
            text("name"),
            &list("models_allow"),
            text("models_default"),
            opt_list("members").as_deref(),
        ) {
            Ok(None) => json!({"ok": true}),
            Ok(Some(warning)) => json!({"ok": true, "warning": warning}),
            Err(e) => json!({"error": e}),
        },
        "group_delete" => match group_delete(ctx, text("name")) {
            Ok(true) => json!({"ok": true}),
            Ok(false) => json!({"error": format!("no group named {}", text("name"))}),
            Err(e) => json!({"error": e}),
        },
        // Knowledge bases and shared agents (D10).
        "knowledge" => json!({"ok": true, "kbs": knowledge(ctx)}),
        "kb_create" => match kb_create(ctx, text("name"), text("display_name"), &list("groups")) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": e}),
        },
        "kb_access" => {
            kb_access(ctx, text("kb"), &list("groups"));
            json!({"ok": true})
        }
        "kb_remove" => match kb_remove(ctx, text("kb"), text("path")) {
            Ok(KbRemoval::Kb) => json!({"ok": true, "removed": "kb"}),
            Ok(KbRemoval::Doc) => json!({"ok": true, "removed": "doc"}),
            Err(e) => json!({"error": e}),
        },
        "kb_put" => match kb_put(
            ctx,
            text("kb"),
            text("path"),
            text("title"),
            text("content"),
        ) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": e}),
        },
        "agents" => json!({"ok": true, "agents": agents(ctx)}),
        "agent_create" => match agent_create(
            ctx,
            text("name"),
            text("persona"),
            text("model"),
            &list("skills"),
            &list("kbs"),
            text("group"),
        ) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": e}),
        },
        "agent_save" => match agent_save(
            ctx,
            text("name"),
            text("persona"),
            text("model"),
            &list("skills"),
            &list("kbs"),
        ) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": e}),
        },
        "agent_delete" => match agent_delete(ctx, text("name")) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": e}),
        },
        // Configuration: the registry view and one validated save.
        "config" => json!({"ok": true, "config": config(&ctx.runtime)}),
        "config_set" => {
            let mut values: Vec<(String, String)> = Vec::new();
            if let Some(map) = req.get("values").and_then(|v| v.as_object()) {
                for (key, value) in map {
                    match value {
                        Value::String(s) => values.push((key.clone(), s.clone())),
                        Value::Number(n) => values.push((key.clone(), n.to_string())),
                        Value::Bool(b) => values.push((key.clone(), b.to_string())),
                        _ => {}
                    }
                }
            }
            match config_set(&ctx.runtime, &values, text("stamp")).await {
                Ok(saved) => json!({"ok": true, "saved": saved}),
                Err(e) => json!({"error": e}),
            }
        }
        // Status and models: the cards' extras and the session switches.
        "status_view" => match status_view(ctx) {
            Ok(view) => json!({"ok": true, "status": view}),
            Err(e) => json!({"error": e}),
        },
        "model" => json!({"ok": true, "model": model(ctx)}),
        "model_set" => match model_set(ctx, text("selector")).await {
            Ok(id) => json!({"ok": true, "id": id}),
            Err(e) => json!({"error": e}),
        },
        "model_mode" => match model_mode(ctx, text("mode")).await {
            Ok(mode) => json!({"ok": true, "mode": mode}),
            Err(e) => json!({"error": e}),
        },
        "model_effort" => match model_effort(ctx, text("level")).await {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "persona_set" => match persona_set(ctx, text("text")) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": e}),
        },
        // Queue, tasks and approvals: the live operator pages.
        "queue" => match queue(ctx) {
            Ok(items) => json!({"ok": true, "queue": items}),
            Err(e) => json!({"error": e}),
        },
        "queue_remove" => match queue_remove(ctx, text("id")) {
            Ok(removed) => json!({"ok": true, "removed": removed}),
            Err(e) => json!({"error": e}),
        },
        "queue_clear" => match queue_clear(ctx) {
            Ok(cleared) => json!({"ok": true, "cleared": cleared}),
            Err(e) => json!({"error": e}),
        },
        "tasks" => match tasks(ctx) {
            Ok(view) => json!({"ok": true, "tasks": view.tasks, "triggers": view.triggers}),
            Err(e) => json!({"error": e}),
        },
        "task_add" => match task_add(ctx, text("kind"), text("args"), text("contract")).await {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "task_webhook" => match task_webhook(
            ctx,
            text("path"),
            text("prompt"),
            text("filter"),
            text("max_body"),
            text("contract"),
        ) {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "task_trigger" => match task_trigger(ctx, text("id"), text("action")) {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "task_cron" => match task_cron(ctx, text("id"), text("action")) {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "task_cancel" => match task_cancel(ctx, text("id")) {
            Ok(ka_agent_runtime::CancelOutcome::Cancelled(_)) => {
                json!({"ok": true, "outcome": "cancelled"})
            }
            Ok(ka_agent_runtime::CancelOutcome::NotFound) => {
                json!({"ok": false, "outcome": "not_found"})
            }
            Ok(ka_agent_runtime::CancelOutcome::Ambiguous(ids)) => {
                json!({"ok": false, "outcome": "ambiguous", "ids": ids})
            }
            Err(e) => json!({"error": e}),
        },
        "task_snooze" => match task_snooze(ctx, text("id"), text("when")) {
            Ok(ka_agent_runtime::CancelOutcome::Cancelled(_)) => {
                json!({"ok": true, "outcome": "cancelled"})
            }
            Ok(ka_agent_runtime::CancelOutcome::NotFound) => {
                json!({"ok": false, "outcome": "not_found"})
            }
            Ok(ka_agent_runtime::CancelOutcome::Ambiguous(ids)) => {
                json!({"ok": false, "outcome": "ambiguous", "ids": ids})
            }
            Err(e) => json!({"error": e}),
        },
        "task_calendar" => match task_calendar(ctx, text("args")).await {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "approvals" => json!({"ok": true, "approvals": approvals(ctx)}),
        "approval_decide" => match approval_decide(ctx, text("id"), text("decision")).await {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": e}),
        },
        // Memory: the page, its editor and the review inbox.
        "memory" => match memory(ctx) {
            Ok(view) => json!({"ok": true, "memory": view}),
            Err(e) => json!({"error": e}),
        },
        "memory_remember" => match memory_remember(ctx, text("text")) {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "memory_undo" => match memory_undo(ctx) {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "memory_propose" => match memory_propose(ctx, text("text")) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": e}),
        },
        "memory_forget" => match memory_forget(ctx, text("id")) {
            Ok(removed) => json!({"ok": true, "removed": removed}),
            Err(e) => json!({"error": e}),
        },
        "memory_candidate" => match memory_candidate(ctx, text("id"), text("decision")) {
            Ok(applied) => json!({"ok": true, "applied": applied}),
            Err(e) => json!({"error": e}),
        },
        // Keys, extensions and skills.
        "keys" => json!({"ok": true, "keys": keys(ctx)}),
        "keys_provider" => match keys_provider(ctx, text("name"), text("value")) {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "keys_secret" => match keys_secret(ctx, text("name"), text("value")) {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "keys_secret_rm" => match keys_secret_rm(ctx, text("name")) {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "mcp_add" => match mcp_add(
            ctx,
            text("name"),
            text("kind"),
            text("command"),
            text("url"),
            text("env"),
        )
        .await
        {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "mcp_rm" => match mcp_rm(ctx, text("name")).await {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "extensions" => json!({"ok": true, "extensions": extensions(ctx)}),
        "logs" => json!({"ok": true, "logs": logs(ctx)}),
        "skills" => json!({"ok": true, "skills": skills(ctx)}),
        "skill_toggle" => {
            match skill_toggle(ctx, text("name"), text("role"), text("enable") == "1") {
                Ok(reply) => json!({"ok": true, "reply": reply}),
                Err(e) => json!({"error": e}),
            }
        }
        "tools_disable" => match tools_disable(ctx, text("specs")).await {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        // Grants, profiles, roles and identities.
        "grants" => json!({"ok": true, "grants": grants(ctx)}),
        "grant_add" => match grant_add(ctx, text("scope")) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": e}),
        },
        "grant_rm" => match grant_rm(ctx, text("scope")) {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": e}),
        },
        "profiles" => json!({"ok": true, "profiles": profiles(ctx)}),
        "role_edit" => match role_edit(ctx, req.get("name").and_then(|v| v.as_str())) {
            Ok(view) => json!({"ok": true, "role": view}),
            Err(e) => json!({"error": e}),
        },
        "role_save" => {
            // Accept a JSON array or the panel's comma-separated string.
            let field = |name: &str| -> Vec<String> {
                match req.get(name) {
                    Some(Value::Array(values)) => values
                        .iter()
                        .filter_map(|v| v.as_str())
                        .map(str::to_string)
                        .collect(),
                    Some(Value::String(raw)) => raw
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect(),
                    _ => Vec::new(),
                }
            };
            let draft = RoleDraft {
                original: text("original").to_string(),
                name: text("name").to_string(),
                mode: text("mode").to_string(),
                allow: field("allow"),
                disable: field("disable"),
                workspace: Some(text("workspace").to_string()),
                budget_daily_usd: match req.get("budget") {
                    Some(Value::Number(n)) => n.as_f64(),
                    Some(Value::String(s)) if !s.trim().is_empty() => s.trim().parse().ok(),
                    _ => None,
                },
                commands: field("commands"),
            };
            match role_save(ctx, draft).await {
                Ok(reply) => json!({"ok": true, "reply": reply}),
                Err(e) => json!({"error": e}),
            }
        }
        "role_delete" => match role_delete(ctx, text("name"), text("force") == "1").await {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "identity_link" => match identity_link(ctx, text("channel"), text("address"), text("role"))
        {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "identity_unlink" => match identity_unlink(ctx, text("channel"), text("address")) {
            Ok(reply) => json!({"ok": true, "reply": reply}),
            Err(e) => json!({"error": e}),
        },
        "identity_role" => match identity_role(ctx, text("channel"), text("address"), text("role"))
        {
            Ok(()) => json!({"ok": true}),
            Err(e) => json!({"error": e}),
        },
        // The panel's read views, for a client that renders them without
        // the HTML (the `/history`, `/usage`, `/audit`, `/intents` and
        // `/contacts` pages).
        "history_view" => json!({
            "ok": true,
            "history": history_view(&ctx.runtime, &ctx.actor, req.get("q").and_then(|v| v.as_str())),
        }),
        "usage" => json!({"ok": true, "usage": usage(&ctx.runtime, &ctx.store)}),
        "audit" => json!({"ok": true, "audit": audit(&ctx.runtime, &ctx.store)}),
        "intents" => json!({"ok": true, "intents": intents(&ctx.store)}),
        "contacts" => json!({"ok": true, "contacts": contacts(&ctx.runtime, &ctx.store)}),
        // Live sidebar badges: absolute counts, so a client that also
        // applies the event deltas cannot double-count.
        "badges" => {
            let chrome = chrome(&ctx.runtime);
            json!({
                "ok": true,
                "badges": {
                    "approvals": chrome.approvals,
                    "review": chrome.review,
                    "queued": chrome.queued,
                },
            })
        }
        "tool_list" => tool_list(ctx, text("user")).await,
        "tool_call" => {
            let args = req.get("args").cloned().unwrap_or(Value::Null);
            tool_call(ctx, text("name"), args, text("user")).await
        }
        _ => json!({"error": "unknown op"}),
    }
}

/// `status`: the actor's full status report.
pub fn status(ctx: &OpCtx) -> Value {
    match ctx.runtime.status_report_for(&ctx.actor) {
        Ok(report) => json!({"ok": true, "report": report}),
        Err(e) => json!({"error": e.to_string()}),
    }
}

/// The same report as the `hello` envelope a stream client is greeted with.
/// `Err` carries the reason the report failed.
pub fn hello(ctx: &OpCtx) -> Result<Envelope, String> {
    ctx.runtime
        .status_report_for(&ctx.actor)
        .map(|report| {
            Envelope::new(
                CLIENT_SEQ,
                AgentEvent::Hello {
                    report: Box::new(report),
                },
            )
        })
        .map_err(|e| format!("status: {e}"))
}

/// `shutdown`: graceful stop; the process exits 0 and the service manager
/// brings it back.
pub fn shutdown(ctx: &OpCtx) -> Value {
    match &ctx.shutdown {
        Some(shutdown) => {
            let _ = shutdown.send(true);
            json!({"ok": true, "shutting_down": true})
        }
        None => not_served("shutdown"),
    }
}

/// `reload`: re-read the config file and apply it live.
pub async fn reload(ctx: &OpCtx, restart_worker: bool) -> Value {
    let Some(config) = &ctx.config else {
        return not_served("reload");
    };
    match DaemonConfig::load(config) {
        Ok(cfg) => {
            let report = ctx.runtime.reload_config(cfg, restart_worker).await;
            json!({"ok": true, "report": report})
        }
        Err(e) => json!({"error": e.to_string()}),
    }
}

/// `command`: one router command, as the actor would type it.
pub async fn command(ctx: &OpCtx, text: &str) -> Value {
    match commands::route(&ctx.runtime, &ctx.source, text).await {
        Outcome::Reply(reply) => json!({"ok": true, "reply": reply}),
        Outcome::Silent => json!({"ok": true, "reply": ""}),
        Outcome::NotACommand => json!({"error": "not a command"}),
    }
}

/// One line as typed, as `source` for the context's actor.
enum Line {
    /// The router answered this client alone.
    Reply(String),
    /// A command that says nothing.
    Silent,
    /// A message to the model: its text with the `@references` expanded,
    /// and those references.
    Message {
        text: String,
        refs: Vec<refs::RefSource>,
    },
}

async fn line(ctx: &OpCtx, source: &str, text: &str) -> Line {
    match commands::route(&ctx.runtime, source, text).await {
        Outcome::Reply(reply) => Line::Reply(reply),
        Outcome::Silent => Line::Silent,
        Outcome::NotACommand => {
            let (text, refs) = refs::expand(
                &ctx.store,
                &ctx.runtime.file_scope_for(&ctx.actor),
                &ctx.actor,
                text,
            )
            .await;
            Line::Message { text, refs }
        }
    }
}

/// A line said on a terminal stream, from `console`: a router command
/// answers this client, anything else goes to the model. The envelope for
/// this client alone, when it has one.
pub async fn say(ctx: &OpCtx, text: &str) -> Option<Envelope> {
    match line(ctx, CONSOLE, text).await {
        Line::Reply(text) => Some(Envelope::new(CLIENT_SEQ, AgentEvent::Reply { text })),
        Line::Silent => None,
        Line::Message { text, refs: _ } => ctx
            .runtime
            .handle_message(&text, CONSOLE)
            .await
            .err()
            .map(|e| {
                Envelope::new(
                    CLIENT_SEQ,
                    AgentEvent::Error {
                        class: "internal".into(),
                        message: e.to_string(),
                        retryable: false,
                    },
                )
            }),
    }
}

/// `say`: one line as typed, from the context's source. A router command's
/// reply, or `ok` once the model has the message, its references staged for
/// the turn that submits them.
pub async fn said(ctx: &OpCtx, text: &str) -> Value {
    if text.trim().is_empty() {
        return json!({"error": "say needs a text"});
    }
    match line(ctx, &ctx.source, text).await {
        Line::Reply(reply) => json!({"ok": true, "reply": reply}),
        Line::Silent => json!({"ok": true, "reply": ""}),
        Line::Message { text, refs } => {
            refs::stage_sources(&ctx.store, &ctx.source, &refs);
            match ctx.runtime.handle_message(&text, &ctx.source).await {
                Ok(()) => json!({"ok": true}),
                Err(e) => json!({"error": e.to_string()}),
            }
        }
    }
}

/// `history`: the actor's last turns, oldest first — what a chat shows on
/// arrival. The newest `limit` turns, `HISTORY_MAX` at most.
pub fn history(ctx: &OpCtx, limit: usize) -> Value {
    match ctx
        .runtime
        .recent_turns(limit.clamp(1, HISTORY_MAX), 0, &ctx.actor)
    {
        Ok(turns) => json!({
            "ok": true,
            "turns": turns
                .iter()
                .rev()
                .map(|(turn, answer)| json!({
                    "id": turn.id.as_str(),
                    "inbound": turn.inbound_text,
                    "answer": answer,
                    "created_ms": turn.created_ms,
                    "stop": turn.stop,
                }))
                .collect::<Vec<_>>(),
        }),
        Err(e) => json!({"error": e.to_string()}),
    }
}

// ---------------------------------------------------------------------------
// Accounts (ADR-0004): the users and groups pages of the panel, written once
// here so a program holding an admin token reaches the same actions through
// `/v1/op`, and the page keeps only the markup.
// ---------------------------------------------------------------------------

/// One account as the panel and a client see it.
#[derive(Debug, Clone, Serialize)]
pub struct UserView {
    pub username: String,
    pub display_name: String,
    pub role: String,
    pub disabled: bool,
    pub quota_daily_usd: Option<f64>,
    /// Whether the account has a password (an invite was redeemed).
    pub password: bool,
    pub groups: Vec<String>,
    pub identity_count: usize,
    pub created_ms: i64,
}

/// One group: policy, membership and the knowledge bases it can read.
#[derive(Debug, Clone, Serialize)]
pub struct GroupView {
    pub name: String,
    pub models_allow: Vec<String>,
    pub models_default: Option<String>,
    pub members: Vec<String>,
    pub kbs: Vec<String>,
}

/// One invite: open or spent.
#[derive(Debug, Clone, Serialize)]
pub struct InviteView {
    pub role: String,
    pub groups: Vec<String>,
    pub expires_ms: i64,
    pub used: bool,
}

/// What the accounts page shows: every account, the group names, the invites.
#[derive(Debug, Clone, Serialize)]
pub struct UsersReport {
    pub users: Vec<UserView>,
    pub groups: Vec<String>,
    pub invites: Vec<InviteView>,
}

/// A freshly minted code (an invite, or a reset for one account): shown
/// once, stored as its SHA-256.
#[derive(Debug, Clone, Serialize)]
pub struct InviteMade {
    pub code: String,
    pub role: String,
    pub groups: Vec<String>,
    pub expires_ms: i64,
}

/// A one-time code: 32 hex characters from the OS entropy.
fn random_code() -> String {
    use rand_core::RngCore;
    let mut buf = [0u8; 16];
    rand_core::OsRng.fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// `users`: every account with its role, groups and identity count, the group
/// names for the editor, and the invites.
pub fn users(ctx: &OpCtx) -> UsersReport {
    let groups = ctx.store.list_groups().unwrap_or_default();
    let users = ctx
        .store
        .list_users()
        .unwrap_or_default()
        .iter()
        .map(|u| UserView {
            username: u.username.clone(),
            display_name: u.display_name.clone(),
            role: u.role.clone(),
            disabled: u.disabled,
            quota_daily_usd: u.quota_daily_usd,
            password: u.pw_hash.is_some(),
            groups: ctx.store.groups_of(&u.username).unwrap_or_default(),
            identity_count: ctx
                .store
                .identities_for_user(&u.username)
                .map(|v| v.len())
                .unwrap_or(0),
            created_ms: u.created_ms,
        })
        .collect();
    UsersReport {
        users,
        groups: groups.iter().map(|g| g.name.clone()).collect(),
        invites: ctx
            .store
            .list_invites()
            .unwrap_or_default()
            .iter()
            .map(|i| InviteView {
                role: i.role.clone(),
                groups: i.groups.clone(),
                expires_ms: i.expires_ms,
                used: i.used_ms.is_some(),
            })
            .collect(),
    }
}

/// `groups`: every group with its members and the knowledge bases it reads.
pub fn groups(ctx: &OpCtx) -> Vec<GroupView> {
    let kbs = ctx.store.list_kbs().unwrap_or_default();
    ctx.store
        .list_groups()
        .unwrap_or_default()
        .iter()
        .map(|g| GroupView {
            name: g.name.clone(),
            models_allow: g.models_allow.clone(),
            models_default: g.models_default.clone(),
            members: ctx.store.group_members(&g.name).unwrap_or_default(),
            kbs: kbs
                .iter()
                .filter(|k| {
                    ctx.store
                        .kb_access(&k.name)
                        .unwrap_or_default()
                        .contains(&g.name)
                })
                .map(|k| k.name.clone())
                .collect(),
        })
        .collect()
}

/// `user_invite`: mint a one-time code (24 h) for a new account.
pub fn invite(ctx: &OpCtx, role: &str, groups: &[String]) -> Result<InviteMade, String> {
    let role = if role.trim().is_empty() {
        "member"
    } else {
        role.trim()
    };
    let code = random_code();
    let now = ka_agent_core::now_ms();
    let invite = ka_agent_store::InviteRow {
        code_hash: sha256_hex(&code),
        role: role.to_string(),
        username: None,
        groups: groups.to_vec(),
        created_ms: now,
        expires_ms: now + 24 * 60 * 60 * 1000,
        used_ms: None,
        created_by: ctx.actor.username.clone(),
    };
    ctx.store
        .insert_invite(&invite)
        .map_err(|e| format!("invite not stored: {e}"))?;
    let mut rec = ka_agent_core::AuditRecord::new(
        &ctx.source,
        "user.invite",
        role,
        Some(format!("groups {}", groups.join(","))),
    )
    .with_user(&ctx.actor.username);
    let _ = ctx.store.append_audit(&mut rec);
    Ok(InviteMade {
        code,
        role: role.to_string(),
        groups: groups.to_vec(),
        expires_ms: invite.expires_ms,
    })
}

/// `user_edit`: role, quota and group membership in one write. `role` empty
/// keeps it, `quota` empty clears the cap.
pub fn user_edit(
    ctx: &OpCtx,
    username: &str,
    role: &str,
    quota: &str,
    groups: &[String],
) -> Result<(), String> {
    let username = username.trim();
    let Some(user) = ctx.store.get_user(username).map_err(|e| e.to_string())? else {
        return Err("no such user".to_string());
    };
    let role = role.trim();
    if !role.is_empty() && role != user.role {
        // The panel and `ka-agent user set` hold one rule: a role exists or
        // it is refused, and the operator never demotes itself (the panel
        // would lock itself out).
        if username == ka_agent_core::OPERATOR_USER {
            return Err(
                "refusing to change the operator's own role — the panel would lock itself out"
                    .to_string(),
            );
        }
        if role != ka_agent_core::ADMIN_ROLE
            && !ctx.runtime.config().roles.iter().any(|r| r.name == role)
        {
            return Err(format!(
                "role {role:?} is not defined — add a [[role]] with that name to the config first"
            ));
        }
        ctx.store
            .set_user_role(username, role)
            .map_err(|e| format!("could not save the role: {e}"))?;
    }
    let quota = quota.trim();
    let quota = if quota.is_empty() {
        None
    } else {
        match quota.parse::<f64>() {
            Ok(q) if q > 0.0 => Some(q),
            _ => {
                return Err(format!(
                    "quota {quota:?} is not a number — a daily dollar cap such as 2.50, or empty for no cap"
                ));
            }
        }
    };
    ctx.store
        .set_user_quota(username, quota)
        .map_err(|e| format!("could not save the quota: {e}"))?;
    for g in groups {
        let _ = ctx.store.ensure_group(g);
    }
    let _ = ctx.store.set_user_groups(username, groups);
    let mut rec = ka_agent_core::AuditRecord::new(&ctx.source, "user.edit", username, None)
        .with_user(&ctx.actor.username);
    let _ = ctx.store.append_audit(&mut rec);
    Ok(())
}

/// `user_disable` / `user_enable`: disable clears sessions and pauses crons;
/// enable resumes the crons this account had paused. Returns the note a
/// surface shows.
pub fn user_state(ctx: &OpCtx, username: &str, disable: bool) -> Result<String, String> {
    let username = username.trim();
    if username == ka_agent_core::OPERATOR_USER {
        return Err("refusing to disable the operator's own account".to_string());
    }
    let Some(user) = ctx.store.get_user(username).map_err(|e| e.to_string())? else {
        return Err("no such user".to_string());
    };
    let resumed = if disable {
        let _ = ctx.store.set_user_disabled(username, true);
        let _ = ctx.store.delete_web_sessions_for(username);
        // Their crons pause; the same ones, and only those, resume when the
        // account is enabled again.
        let _ = ctx.store.pause_user_crons(username);
        0
    } else {
        let _ = ctx.store.set_user_disabled(username, false);
        ctx.store.resume_user_crons(username).unwrap_or(0)
    };
    let action = if disable {
        "user.disable"
    } else {
        "user.enable"
    };
    let mut rec = ka_agent_core::AuditRecord::new(&ctx.source, action, username, None)
        .with_role(&user.role)
        .with_user(&ctx.actor.username);
    let _ = ctx.store.append_audit(&mut rec);
    Ok(if disable {
        format!("{username} disabled: sessions cleared, identities silent, crons paused")
    } else if resumed > 0 {
        format!("{username} enabled: {resumed} paused cron(s) resumed")
    } else {
        format!("{username} enabled")
    })
}

/// `user_reset`: clear the password and drop every web session, then mint a
/// reset code that only works for this username.
pub fn user_reset(ctx: &OpCtx, username: &str) -> Result<InviteMade, String> {
    let username = username.trim();
    let Some(user) = ctx.store.get_user(username).map_err(|e| e.to_string())? else {
        return Err("no such user".to_string());
    };
    let _ = ctx.store.set_user_password(username, None);
    let _ = ctx.store.delete_web_sessions_for(username);
    let code = random_code();
    let now = ka_agent_core::now_ms();
    let invite = ka_agent_store::InviteRow {
        code_hash: sha256_hex(&code),
        role: user.role.clone(),
        username: Some(username.to_string()),
        groups: Vec::new(),
        created_ms: now,
        expires_ms: now + 24 * 60 * 60 * 1000,
        used_ms: None,
        created_by: ctx.actor.username.clone(),
    };
    ctx.store
        .insert_invite(&invite)
        .map_err(|e| format!("the reset code could not be stored: {e}"))?;
    let mut rec = ka_agent_core::AuditRecord::new(&ctx.source, "user.reset", username, None)
        .with_role(&user.role)
        .with_user(&ctx.actor.username);
    let _ = ctx.store.append_audit(&mut rec);
    Ok(InviteMade {
        code,
        role: user.role,
        groups: Vec::new(),
        expires_ms: invite.expires_ms,
    })
}

/// `user_export`: write a tar of the account's data trees under backups/.
pub fn user_export(ctx: &OpCtx, username: &str) -> Result<String, String> {
    ka_agent_runtime::user_ops::export_user(&ctx.runtime.paths(), username.trim())
        .map(|p| p.display().to_string())
}

/// `user_purge`: delete the account's data trees (the account row and audit
/// stay). `confirm` must be the username typed back.
pub fn user_purge(ctx: &OpCtx, username: &str, confirm: &str) -> Result<String, String> {
    let username = username.trim();
    if confirm.trim() != username {
        return Err("type the username to confirm".to_string());
    }
    let warning = match ka_agent_runtime::user_ops::latest_export(&ctx.runtime.paths(), username) {
        Some(p) => format!(" (last export: {})", p.display()),
        None => " (no export on record — this is irreversible)".to_string(),
    };
    let removed = ka_agent_runtime::user_ops::purge_user(&ctx.runtime.paths(), username)?;
    if let Err(e) = ctx.store.delete_memory_derived_for_user(username) {
        return Err(format!(
            "purged the trees but not the derived memory rows: {e}"
        ));
    }
    // Their scheduled jobs are their data too: left alive they would fire
    // and rebuild the tree just deleted.
    let cancelled = ctx.store.cancel_user_tasks(username).unwrap_or(0);
    Ok(format!(
        "purged {}: {}{}{}",
        username,
        removed.join(", "),
        if cancelled > 0 {
            format!(" · {cancelled} scheduled job(s) cancelled")
        } else {
            String::new()
        },
        warning
    ))
}

/// `group_save`: upsert the policy and, when `members` is given, the whole
/// membership. Returns a warning when a named account does not exist.
pub fn group_save(
    ctx: &OpCtx,
    name: &str,
    models_allow: &[String],
    models_default: &str,
    members: Option<&[String]>,
) -> Result<Option<String>, String> {
    let name = name.trim().to_ascii_lowercase();
    if !ka_agent_store::valid_username(&name) {
        return Err("group name: lowercase letters, digits, dot, dash or underscore".to_string());
    }
    let default = models_default.trim();
    let mut keep = Vec::new();
    let mut unknown = Vec::new();
    for member in members.unwrap_or_default() {
        if ctx.store.get_user(member).ok().flatten().is_some() {
            keep.push(member.clone());
        } else {
            unknown.push(member.clone());
        }
    }
    ctx.store
        .upsert_group(
            &name,
            models_allow,
            (!default.is_empty()).then_some(default),
        )
        .map_err(|e| format!("could not save the group: {e}"))?;
    if members.is_some() {
        for member in &keep {
            let _ = ctx.store.add_user_group(member, &name);
        }
        if let Ok(current) = ctx.store.group_members(&name) {
            for gone in current.iter().filter(|m| !keep.contains(m)) {
                let _ = ctx.store.remove_user_group(gone, &name);
            }
        }
    }
    let mut rec = ka_agent_core::AuditRecord::new(&ctx.source, "group.edit", &name, None)
        .with_user(&ctx.actor.username);
    let _ = ctx.store.append_audit(&mut rec);
    Ok(if unknown.is_empty() {
        None
    } else {
        Some(format!(
            "no account is named {} — nobody was added for it",
            unknown.join(", ")
        ))
    })
}

/// `group_delete`: remove one group; `Ok(false)` = no such group.
pub fn group_delete(ctx: &OpCtx, name: &str) -> Result<bool, String> {
    ctx.store
        .delete_group(name)
        .map_err(|e| format!("could not delete the group: {e}"))
}

// ---------------------------------------------------------------------------
// Knowledge bases and shared agents (D10): the /kb and /agents pages, written
// once here so a program holding an admin token reaches the same actions.
// ---------------------------------------------------------------------------

/// One document as the knowledge page and a client see it.
#[derive(Debug, Clone, Serialize)]
pub struct KbDocView {
    pub path: String,
    pub title: String,
    pub bytes: u64,
    pub source: String,
}

/// One knowledge base with its sharing groups and its documents.
#[derive(Debug, Clone, Serialize)]
pub struct KbView {
    pub name: String,
    pub display_name: String,
    pub owner: String,
    pub access: Vec<String>,
    pub docs: Vec<KbDocView>,
}

/// What a removal took away.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KbRemoval {
    Kb,
    Doc,
}

/// One shared agent as the panel shows it: the definition, the caller's
/// level, its grants, and whether the caller may edit or delete it.
#[derive(Debug, Clone, Serialize)]
pub struct AgentCard {
    pub name: String,
    pub owner: String,
    pub level: String,
    pub model: Option<String>,
    pub persona: String,
    pub skills: Vec<String>,
    pub kbs: Vec<String>,
    /// `group=level`, one per grant.
    pub grants: Vec<String>,
    pub can_edit: bool,
    pub can_delete: bool,
}

/// `knowledge`: every KB with its access groups and documents.
pub fn knowledge(ctx: &OpCtx) -> Vec<KbView> {
    ctx.store
        .list_kbs()
        .unwrap_or_default()
        .iter()
        .map(|kb| KbView {
            name: kb.name.clone(),
            display_name: kb.display_name.clone(),
            owner: kb.owner_username.clone(),
            access: ctx.store.kb_access(&kb.name).unwrap_or_default(),
            docs: ctx
                .store
                .kb_list_docs(&kb.name)
                .unwrap_or_default()
                .iter()
                .map(|d| KbDocView {
                    path: d.path.clone(),
                    title: d.title.clone(),
                    bytes: d.bytes,
                    source: d.source.clone(),
                })
                .collect(),
        })
        .collect()
}

/// `kb_create`: one knowledge base, readable by `groups`.
pub fn kb_create(ctx: &OpCtx, name: &str, display: &str, groups: &[String]) -> Result<(), String> {
    let name = name.trim().to_ascii_lowercase();
    if !ka_agent_store::valid_username(&name) {
        return Err("kb name: lowercase word".to_string());
    }
    let display = display.trim();
    let display = if display.is_empty() {
        name.as_str()
    } else {
        display
    };
    match ctx.store.create_kb(&name, display, &ctx.actor.username) {
        Ok(true) => {
            let _ = ctx.store.set_kb_access(&name, groups);
            Ok(())
        }
        Ok(false) => Err("that KB already exists".to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// `kb_access`: replace a KB's sharing groups (a failed write is not fatal,
/// as on the page: the answer is `ok` either way).
pub fn kb_access(ctx: &OpCtx, kb: &str, groups: &[String]) {
    let _ = ctx.store.set_kb_access(kb.trim(), groups);
}

/// `kb_remove`: one document (with `path`) or the whole KB.
pub fn kb_remove(ctx: &OpCtx, kb: &str, path: &str) -> Result<KbRemoval, String> {
    let kb = kb.trim();
    let path = path.trim();
    if path.is_empty() {
        match ctx.store.delete_kb(kb) {
            Ok(true) => Ok(KbRemoval::Kb),
            Ok(false) => Err(format!("no knowledge base named {kb}")),
            Err(e) => Err(format!("could not delete it: {e}")),
        }
    } else {
        match ctx.store.kb_remove_doc(kb, path) {
            Ok(true) => Ok(KbRemoval::Doc),
            Ok(false) => Err(format!("no document {path} in {kb}")),
            Err(e) => Err(format!("could not remove the document: {e}")),
        }
    }
}

/// `kb_put`: one document of a KB, as text (the KB is the unit of sharing).
pub fn kb_put(ctx: &OpCtx, kb: &str, path: &str, title: &str, content: &str) -> Result<(), String> {
    let path = path.trim();
    if content.trim().is_empty() {
        return Err("no content — paste the document text in `content`".to_string());
    }
    if path.is_empty() {
        return Err("a document needs a path".to_string());
    }
    if content.len() > 10 * 1024 * 1024 {
        return Err("document exceeds 10 MiB".to_string());
    }
    let title = title.trim();
    let title = if title.is_empty() { path } else { title };
    ctx.store
        .kb_upsert_doc(
            kb,
            path,
            title,
            content,
            &sha256_hex(content),
            "upload",
            ka_agent_core::now_ms(),
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// `agents`: the shared agents the actor can see.
pub fn agents(ctx: &OpCtx) -> Vec<AgentCard> {
    ctx.store
        .agents_for_user(&ctx.actor.username, &ctx.actor.role)
        .unwrap_or_default()
        .iter()
        .map(|view| {
            let a = &view.agent;
            AgentCard {
                name: a.name.clone(),
                owner: a.owner_username.clone(),
                level: view.level.clone(),
                model: a.model.clone(),
                persona: a.persona.clone(),
                skills: a.skills.clone(),
                kbs: a.kbs.clone(),
                grants: ctx
                    .store
                    .agent_access(&a.name)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|g| format!("{}={}", g.group_name, g.level))
                    .collect(),
                can_edit: matches!(view.level.as_str(), "editor" | "owner"),
                can_delete: view.level == "owner",
            }
        })
        .collect()
}

/// `agent_create`: a shared agent owned by the actor, optionally shared with
/// one group as viewer.
pub fn agent_create(
    ctx: &OpCtx,
    name: &str,
    persona: &str,
    model: &str,
    skills: &[String],
    kbs: &[String],
    group: &str,
) -> Result<(), String> {
    let name = name.trim().to_ascii_lowercase();
    if !ka_agent_store::valid_username(&name) {
        return Err("agent name: lowercase word".to_string());
    }
    let persona = {
        let p = persona.trim();
        if p.is_empty() {
            "You are a shared team agent. Answer carefully and cite the knowledge you use."
                .to_string()
        } else {
            p.to_string()
        }
    };
    let agent = ka_agent_store::AgentRow {
        name: name.clone(),
        persona,
        model: (!model.trim().is_empty()).then(|| model.trim().to_string()),
        skills: skills.to_vec(),
        kbs: kbs.to_vec(),
        owner_username: ctx.actor.username.clone(),
        created_ms: ka_agent_core::now_ms(),
    };
    ctx.store.create_agent(&agent).map_err(|e| e.to_string())?;
    let group = group.trim();
    if !group.is_empty() {
        let _ = ctx.store.ensure_group(group);
        let _ = ctx.store.set_agent_access(
            &name,
            &[ka_agent_store::AgentAccess {
                group_name: group.to_string(),
                level: "viewer".into(),
            }],
        );
    }
    Ok(())
}

/// `agent_save`: a shared agent's definition (editor or owner).
pub fn agent_save(
    ctx: &OpCtx,
    name: &str,
    persona: &str,
    model: &str,
    skills: &[String],
    kbs: &[String],
) -> Result<(), String> {
    let name = name.trim();
    let Some(level) = ctx
        .store
        .agent_level(name, &ctx.actor.username, &ctx.actor.role)
        .ok()
        .flatten()
    else {
        return Err("no access to that agent".to_string());
    };
    if level == "viewer" {
        return Err("viewers cannot edit an agent".to_string());
    }
    let Some(mut agent) = ctx.store.get_agent(name).ok().flatten() else {
        return Err("no such agent".to_string());
    };
    agent.persona = persona.trim().to_string();
    agent.model = (!model.trim().is_empty()).then(|| model.trim().to_string());
    agent.skills = skills.to_vec();
    agent.kbs = kbs.to_vec();
    ctx.store.update_agent(&agent).map_err(|e| e.to_string())
}

/// `agent_delete`: a shared agent (owner only).
pub fn agent_delete(ctx: &OpCtx, name: &str) -> Result<(), String> {
    let name = name.trim();
    let level = ctx
        .store
        .agent_level(name, &ctx.actor.username, &ctx.actor.role)
        .ok()
        .flatten();
    if level.as_deref() != Some("owner") {
        return Err("only an owner can delete an agent".to_string());
    }
    match ctx.store.delete_agent(name) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!("no shared agent named {name}")),
        Err(e) => Err(format!("could not delete the agent: {e}")),
    }
}

// ---------------------------------------------------------------------------
// Configuration (the registry-driven form): one read model and one save for
// the config and status pages, and for a program holding an admin token.
// ---------------------------------------------------------------------------

/// A key's type as the form and a client see it: the bounds and options are
/// what a control needs.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConfigKind {
    Bool,
    Int { min: i64, max: i64 },
    Float { min: f64 },
    Enum { options: Vec<String> },
    List,
    Str,
    Table,
}

impl ConfigKind {
    /// The registry's own label (`config schema` renders the same words).
    pub fn label(&self) -> &'static str {
        match self {
            ConfigKind::Bool => "bool",
            ConfigKind::Int { .. } => "int",
            ConfigKind::Float { .. } => "float",
            ConfigKind::Enum { .. } => "enum",
            ConfigKind::List => "list",
            ConfigKind::Str => "string",
            ConfigKind::Table => "table",
        }
    }
}

/// One registered key: type, apply timing, default and current value.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigKeyView {
    pub path: String,
    pub doc: String,
    pub kind: ConfigKind,
    pub apply: String,
    pub default: String,
    pub current: String,
    /// Editable from the panel's form and this operation.
    pub web: bool,
}

/// The configuration as the pages render it.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigView {
    pub path: Option<String>,
    pub keys: Vec<ConfigKeyView>,
    /// The file's text, or why it could not be read.
    pub raw: String,
    /// Why the file does not parse, when it does not.
    pub problem: Option<String>,
    /// A save must carry this back (the form does); an empty one skips the
    /// check.
    pub stamp: String,
}

/// What a save did.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigSaved {
    /// `path = rendered value`, one per key written.
    pub applied: Vec<String>,
    /// Why a key did not land (after others did).
    pub errors: Vec<String>,
    /// Nothing changed and nothing failed.
    pub unchanged: bool,
    /// Keys that need a restart to apply.
    pub restart_required: Vec<String>,
}

/// A fingerprint of the config file as a page last saw it. The settings
/// form carries it, and a save from a page that predates a change is
/// refused instead of writing every other key back to its stale value.
fn config_stamp(path: &std::path::Path) -> String {
    std::fs::metadata(path)
        .map(|m| {
            let modified = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            format!("{}:{modified}", m.len())
        })
        .unwrap_or_else(|_| "0:0".to_string())
}

/// Why the config file cannot be read, when it cannot. A hand edit that
/// broke the TOML is said on the pages that edit the file, instead of a
/// blank form that cannot say why.
fn config_problem(path: &std::path::Path) -> Option<String> {
    ka_agent_core::config_file::read_doc(path).err().map(|e| {
        format!(
            "config.toml does not parse: {e} — fix that line (the last good file is beside it as \
             .bak); nothing can be saved here until it reads again"
        )
    })
}

/// `config`: every registered key with its current value, the raw file, and
/// the stamp a save carries.
pub fn config(runtime: &Runtime) -> ConfigView {
    use ka_agent_core::config_keys::{KEYS, Kind};
    let Some(path) = runtime.config_path() else {
        return ConfigView {
            path: None,
            keys: Vec::new(),
            raw: String::new(),
            problem: Some("the runtime has no config file".to_string()),
            stamp: "0:0".to_string(),
        };
    };
    let keys = KEYS
        .iter()
        .map(|spec| ConfigKeyView {
            path: spec.path.to_string(),
            doc: spec.doc.to_string(),
            kind: match spec.kind {
                Kind::Bool => ConfigKind::Bool,
                Kind::Int { min, max } => ConfigKind::Int { min, max },
                Kind::Float { min } => ConfigKind::Float { min },
                Kind::Enum(options) => ConfigKind::Enum {
                    options: options.iter().map(|o| o.to_string()).collect(),
                },
                Kind::List => ConfigKind::List,
                Kind::Str => ConfigKind::Str,
                Kind::Table => ConfigKind::Table,
            },
            apply: spec.apply.label().to_string(),
            default: spec.default.to_string(),
            current: ka_agent_core::config_file::get(&path, spec.path)
                .ok()
                .flatten()
                .unwrap_or_else(|| "—".to_string()),
            web: spec.web,
        })
        .collect();
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| e.to_string());
    ConfigView {
        path: Some(path.display().to_string()),
        keys,
        raw,
        problem: config_problem(&path),
        stamp: config_stamp(&path),
    }
}

/// `config_set`: one submission of the editable keys, each rendered to its
/// TOML form after validation. Every value is checked first — a refusal
/// writes nothing. `stamp` is the view's `stamp`: a page that predates a
/// file change is refused whole.
pub async fn config_set(
    runtime: &Runtime,
    values: &[(String, String)],
    stamp: &str,
) -> Result<ConfigSaved, String> {
    use ka_agent_core::config_keys::{KEYS, KeySpec};
    let Some(path) = runtime.config_path() else {
        return Err("no config file to edit".to_string());
    };
    if !stamp.trim().is_empty() && stamp.trim() != config_stamp(&path) {
        return Err(
            "the config changed since this page was loaded — nothing was written; \
                    reload the page and apply your change again"
                .to_string(),
        );
    }
    let mut pending: Vec<(&'static KeySpec, String)> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for (key, raw) in values {
        if raw.trim().is_empty() {
            continue;
        }
        let Some(spec) = KEYS.iter().find(|spec| spec.web && spec.path == key) else {
            errors.push(format!("{key}: not an editable key"));
            continue;
        };
        match render_setting(spec, raw.trim()) {
            Ok(rendered) => pending.push((spec, rendered)),
            Err(e) => errors.push(e),
        }
    }
    if !errors.is_empty() {
        return Err(format!(
            "refused, nothing was written: {}",
            errors.join("; ")
        ));
    }
    let mut applied: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for (spec, rendered) in &pending {
        // A value sent back unchanged is not a change: neither written nor
        // reported as saved.
        let unchanged = ka_agent_core::config_file::get(&path, spec.path)
            .ok()
            .flatten()
            .is_some_and(|current| ka_agent_core::config_file::same_value(&current, rendered));
        if unchanged {
            continue;
        }
        match ka_agent_core::config_file::set(&path, spec.path, rendered) {
            Ok(_) => applied.push(format!("{} = {rendered}", spec.path)),
            Err(e) => errors.push(format!("{}: {e}", spec.path)),
        }
    }
    let mut restart_required = Vec::new();
    if !applied.is_empty() {
        match ka_agent_core::DaemonConfig::load(&path) {
            Ok(cfg) => {
                let report = runtime.reload_config(cfg, false).await;
                restart_required = report.restart_required;
            }
            Err(e) => errors.push(format!("reload: {e}")),
        }
    }
    Ok(ConfigSaved {
        unchanged: applied.is_empty() && errors.is_empty(),
        applied,
        errors,
        restart_required,
    })
}

/// One value rendered to its TOML form after validation: the panel's save
/// and a token's `config_set` share this check.
fn render_setting(spec: &ka_agent_core::config_keys::KeySpec, v: &str) -> Result<String, String> {
    use ka_agent_core::config_keys::Kind;
    let refuse = |msg: String| -> Result<String, String> { Err(format!("{}: {msg}", spec.path)) };
    match spec.kind {
        Kind::Bool => match v {
            "true" | "false" => Ok(v.to_string()),
            _ => refuse("must be true or false".into()),
        },
        Kind::Int { min, max } => match v.parse::<i64>() {
            Ok(n) if (min..=max).contains(&n) => Ok(n.to_string()),
            _ => refuse(format!("must be an integer in {min}..={max}")),
        },
        Kind::Float { min } => match v.parse::<f64>() {
            Ok(n) if n.is_finite() && n >= min => Ok(n.to_string()),
            _ => refuse(format!("must be a number >= {min}")),
        },
        Kind::Enum(options) => {
            if options.contains(&v) {
                Ok(format!("{v:?}"))
            } else {
                refuse(format!("must be one of: {}", options.join(", ")))
            }
        }
        // Model selectors go through the same catalog check the CLI uses.
        Kind::Str => match spec.path {
            "model" | "background_model" => ka_agent_port::catalog::validate_selector(v)
                .map(|info| format!("{:?}", info.id))
                .map_err(|e| format!("{}: {e}", spec.path)),
            _ => Ok(format!("{v:?}")),
        },
        Kind::List => {
            let mut items = Vec::new();
            for item in list_values(v) {
                if spec.path == "fallback" {
                    let id = ka_agent_port::catalog::validate_selector(&item)
                        .map_err(|e| format!("{}: {e}", spec.path))?;
                    items.push(format!("{:?}", id.id));
                } else {
                    items.push(format!("{item:?}"));
                }
            }
            Ok(format!("[{}]", items.join(", ")))
        }
        Kind::Table => Ok(v.to_string()),
    }
}

/// A comma-separated list value, as the form's `Kind::List` box holds it
/// (brackets and quotes around the items are tolerated).
fn list_values(v: &str) -> Vec<String> {
    let inner = v
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(v);
    inner
        .split(',')
        .map(str::trim)
        .map(|s| s.trim_matches(|c| c == '"' || c == '\'').trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

// ---------------------------------------------------------------------------
// Status and models: the /status and /models pages, written once so a token
// reaches the same reads and the same switches.
// ---------------------------------------------------------------------------

/// The status page's data: the report plus what it renders beside it.
#[derive(Debug, Clone, Serialize)]
pub struct StatusView {
    pub report: ka_agent_runtime::status::StatusReport,
    /// The account the report belongs to, and the role it acts with.
    pub username: String,
    pub role: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Enabled channels (`telegram`, `matrix`).
    pub channels: Vec<String>,
    /// The worker's stderr tail, oldest first.
    pub worker_stderr: Vec<String>,
    pub tools: usize,
}

/// `status_view`: the operator report plus the cards' extras. The `status`
/// operation's own reply stays the report alone.
pub fn status_view(ctx: &OpCtx) -> Result<StatusView, String> {
    let report = ctx
        .runtime
        .status_report_for(&ctx.actor)
        .map_err(|e| e.to_string())?;
    let cfg = ctx.runtime.config();
    let mut channels = Vec::new();
    if cfg.telegram.enabled {
        channels.push("telegram".to_string());
    }
    if cfg.matrix.enabled {
        channels.push("matrix".to_string());
    }
    if cfg.whatsapp.enabled {
        channels.push("whatsapp".to_string());
    }
    Ok(StatusView {
        report,
        username: ctx.actor.username.clone(),
        role: ctx.actor.role.clone(),
        model: cfg.model.clone(),
        effort: ctx.runtime.effort(&ctx.actor),
        channels,
        worker_stderr: ctx.runtime.worker_stderr_tail(),
        tools: ctx.runtime.tools(&ctx.actor).len(),
    })
}

/// Where the current model's key stands.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelKeyView {
    Present,
    Missing {
        env: String,
    },
    Keyless,
    /// No model configured.
    None,
    Error {
        message: String,
    },
}

/// One `/mode` choice.
#[derive(Debug, Clone, Serialize)]
pub struct ModeOption {
    pub name: String,
    pub description: String,
}

/// One provider of the catalog, folded open when it holds the current model.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderView {
    pub name: String,
    pub note: String,
    pub models: Vec<String>,
    pub current: bool,
}

/// One group's model policy, as the models page lists it.
#[derive(Debug, Clone, Serialize)]
pub struct GroupPolicyView {
    pub name: String,
    pub models_allow: Vec<String>,
    pub models_default: Option<String>,
}

/// The models page's data: the session's model, mode and effort, the persona,
/// the catalog and the groups' policies.
#[derive(Debug, Clone, Serialize)]
pub struct ModelView {
    pub model: Option<String>,
    pub key: ModelKeyView,
    pub mode: String,
    pub modes: Vec<ModeOption>,
    pub effort: Option<String>,
    pub efforts: Vec<String>,
    pub persona: String,
    /// The catalog's current selector, when it knows one.
    pub current: Option<String>,
    pub providers: Vec<ProviderView>,
    pub groups: Vec<GroupPolicyView>,
}

/// `model`: everything `/models` renders.
pub fn model(ctx: &OpCtx) -> ModelView {
    let cfg = ctx.runtime.config();
    let key = match ctx.runtime.model_key_state() {
        Ok(Some((_, ka_agent_runtime::ModelKeyState::Present))) => ModelKeyView::Present,
        Ok(Some((_, ka_agent_runtime::ModelKeyState::Missing(env)))) => {
            ModelKeyView::Missing { env }
        }
        Ok(Some((_, ka_agent_runtime::ModelKeyState::Keyless))) => ModelKeyView::Keyless,
        Ok(None) => ModelKeyView::None,
        Err(e) => ModelKeyView::Error {
            message: e.to_string(),
        },
    };
    let mode = ctx.runtime.effective_mode_for(&ctx.actor.username);
    let listing = ctx.runtime.models_listing();
    let current = listing.current.clone();
    let providers = listing
        .providers
        .iter()
        .map(|p| ProviderView {
            name: p.name.clone(),
            note: p.note.clone(),
            models: p.models.clone(),
            current: current
                .as_deref()
                .is_some_and(|c| c.starts_with(&format!("{}/", p.name))),
        })
        .collect();
    ModelView {
        model: cfg.model.clone(),
        key,
        mode,
        modes: commands::MODES
            .iter()
            .map(|(name, description)| ModeOption {
                name: name.to_string(),
                description: description.to_string(),
            })
            .collect(),
        effort: ctx.runtime.effort(&ctx.actor),
        efforts: commands::EFFORTS.iter().map(|l| l.to_string()).collect(),
        persona: ctx.runtime.persona_text(),
        current,
        providers,
        groups: ctx
            .store
            .list_groups()
            .unwrap_or_default()
            .iter()
            .map(|g| GroupPolicyView {
                name: g.name.clone(),
                models_allow: g.models_allow.clone(),
                models_default: g.models_default.clone(),
            })
            .collect(),
    }
}

/// `model_set`: switch the session's model (the operator's choice persists
/// to the config; a subject's is clamped to their groups' allowlist).
pub async fn model_set(ctx: &OpCtx, selector: &str) -> Result<String, String> {
    ctx.runtime
        .set_model(selector.trim(), &ctx.actor)
        .await
        .map_err(|e| e.to_string())
}

/// `model_mode`: switch the permission mode; `ctx.source` decides whether a
/// phone channel may loosen it.
pub async fn model_mode(ctx: &OpCtx, mode: &str) -> Result<String, String> {
    ctx.runtime
        .set_mode(mode.trim(), &ctx.source, &ctx.actor)
        .await
        .map_err(|e| e.to_string())
}

/// `model_effort`: the session's reasoning effort ("" resets it to the
/// model's default).
pub async fn model_effort(ctx: &OpCtx, level: &str) -> Result<String, String> {
    ctx.runtime
        .set_effort(level.trim(), &ctx.actor)
        .await
        .map_err(|e| e.to_string())
}

/// `persona_set`: write the persona and recompile IDENTITY.md for every
/// role's engine home.
pub fn persona_set(ctx: &OpCtx, text: &str) -> Result<(), String> {
    ctx.runtime.set_persona(text).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Queue, tasks and approvals: the pages the operator works from live.
// ---------------------------------------------------------------------------

/// One message waiting for the next turn.
#[derive(Debug, Clone, Serialize)]
pub struct QueueItemView {
    pub id: String,
    pub source: String,
    pub text: String,
}

/// `queue`: the messages waiting for the next turn.
pub fn queue(ctx: &OpCtx) -> Result<Vec<QueueItemView>, String> {
    let items = ctx.runtime.queued(&ctx.actor).map_err(|e| e.to_string())?;
    Ok(items
        .into_iter()
        .map(|(id, source, text)| QueueItemView { id, source, text })
        .collect())
}

/// `queue_remove`: drop one queued message by id prefix.
pub fn queue_remove(ctx: &OpCtx, id: &str) -> Result<bool, String> {
    ctx.runtime
        .remove_queued(id, &ctx.actor)
        .map_err(|e| e.to_string())
}

/// `queue_clear`: drop every queued message; returns how many.
pub fn queue_clear(ctx: &OpCtx) -> Result<usize, String> {
    ctx.runtime
        .clear_queue(&ctx.actor)
        .map_err(|e| e.to_string())
}

/// One scheduled row of `/tasks`.
#[derive(Debug, Clone, Serialize)]
pub struct TaskRowView {
    pub id: String,
    /// The stored kind (`reminder`, `cron`, …).
    pub kind: String,
    /// The kind as the table says it (`cron · watcher`, …).
    pub label: String,
    pub role: String,
    pub tools: Vec<String>,
    pub next: String,
    pub title: String,
    pub status: String,
    pub paused: bool,
    /// What the task's turns may do, in one line (`allow src/** · confirm
    /// bash`), when it has a contract.
    pub contract: Option<String>,
}

/// One trigger row of `/tasks`.
#[derive(Debug, Clone, Serialize)]
pub struct TriggerView {
    pub id: String,
    /// `webhook`, `schedule` or `trigger`.
    pub kind: String,
    pub title: String,
    pub status: String,
    pub paused: bool,
    pub next: String,
    /// The lane's full address, for a webhook.
    pub hook_url: Option<String>,
    pub secret: Option<String>,
    pub secret_set: bool,
    /// The cadence, for a schedule.
    pub cadence: Option<String>,
    /// The contract's clauses in one line, when the trigger has one
    /// (same shape as a task row's).
    pub contract: Option<String>,
}

/// `tasks`: scheduled prompts, reminders, watchers and triggers.
#[derive(Debug, Clone, Serialize)]
pub struct TasksView {
    pub tasks: Vec<TaskRowView>,
    pub triggers: Vec<TriggerView>,
}

/// A paused row reads as paused, not by its store status.
pub fn task_status_label(status: ka_agent_core::TaskStatus) -> String {
    match status {
        ka_agent_core::TaskStatus::Interrupted => "Interrupted (paused)".to_string(),
        other => format!("{other:?}"),
    }
}

/// `tasks`: the `/tasks` page's data, `now` resolved once.
pub fn tasks(ctx: &OpCtx) -> Result<TasksView, String> {
    let now = ctx.runtime.now_zoned();
    let rows = ctx.runtime.scheduled_tasks().map_err(|e| e.to_string())?;
    let triggers = ctx.runtime.list_triggers().map_err(|e| e.to_string())?;
    let tasks = rows
        .into_iter()
        .map(|t| {
            let spec = t
                .payload
                .as_deref()
                .and_then(ka_agent_core::CronSpec::from_payload);
            let label = match spec.as_ref() {
                Some(s) if t.kind == "cron" && s.mode.is_shell_watch() => {
                    "cron · watcher".to_string()
                }
                Some(s) if t.kind == "cron" && s.gate_must_print => "cron · wake-watch".to_string(),
                _ => t.kind.clone(),
            };
            TaskRowView {
                id: t.id.to_string(),
                kind: t.kind.clone(),
                label,
                role: spec
                    .as_ref()
                    .and_then(|s| s.role.clone())
                    .unwrap_or_else(|| ka_agent_core::ADMIN_ROLE.to_string()),
                tools: spec.as_ref().map(|s| s.tools.clone()).unwrap_or_default(),
                next: t
                    .scheduled_at_ms
                    .map(|at| ka_agent_core::when::describe(at, &now))
                    .unwrap_or_else(|| "-".into()),
                title: t.title.clone(),
                status: task_status_label(t.status),
                paused: matches!(t.status, ka_agent_core::TaskStatus::Interrupted),
                contract: spec
                    .as_ref()
                    .and_then(|s| s.contract.as_ref())
                    .map(ka_agent_core::TaskContract::summary),
            }
        })
        .collect();
    let base = ka_agent_runtime::trigger_ops::hook_base(&ctx.store);
    let triggers = triggers
        .into_iter()
        .map(|t| {
            let spec = t
                .payload
                .as_deref()
                .and_then(ka_agent_core::TriggerSpec::from_payload);
            let mut view = TriggerView {
                id: t.id.to_string(),
                kind: "trigger".to_string(),
                title: t.title.clone(),
                status: task_status_label(t.status),
                paused: matches!(t.status, ka_agent_core::TaskStatus::Interrupted),
                next: "-".to_string(),
                hook_url: None,
                secret: None,
                secret_set: false,
                cadence: None,
                contract: spec
                    .as_ref()
                    .and_then(|s| s.contract.as_ref())
                    .map(ka_agent_core::TaskContract::summary),
            };
            match spec.as_ref() {
                Some(s) if s.kind == ka_agent_core::TriggerKind::Webhook => {
                    let path = s.hook_path.as_deref().unwrap_or("?");
                    let secret = ka_agent_runtime::trigger_ops::secret_name(s);
                    view.kind = "webhook".into();
                    view.next = "on delivery".into();
                    view.hook_url =
                        Some(format!("{}/api/hook/{path}", base.as_deref().unwrap_or("")));
                    view.secret_set = ka_agent_runtime::trigger_ops::secret_is_set(&secret);
                    view.secret = Some(secret);
                }
                Some(s) => {
                    view.kind = "schedule".into();
                    view.next = t
                        .scheduled_at_ms
                        .map(|at| ka_agent_core::when::describe(at, &now))
                        .unwrap_or_else(|| "-".into());
                    view.cadence = Some(ka_agent_runtime::trigger_ops::cadence(s));
                }
                None => {}
            }
            view
        })
        .collect();
    Ok(TasksView { tasks, triggers })
}

/// A router reply is a refusal when it opens with `!` or a usage line.
fn reply_ok(reply: &str) -> bool {
    !reply.starts_with('!') && !reply.starts_with("usage:")
}

/// `task_add`: the router's own `/cron add`, `/remind`, `/watch` or
/// `/watch schedule`, so the web and the chat share one parser.
pub async fn task_add(
    ctx: &OpCtx,
    kind: &str,
    args: &str,
    contract: &str,
) -> Result<String, String> {
    let args = args.trim();
    if args.is_empty() {
        return Err("the schedule is empty".into());
    }
    // The contract is the same flags the chat command takes, on their own
    // line; refused here, by name, before the command is built.
    let contract = contract.trim();
    let bare = contract.is_empty();
    let command = match (kind, bare) {
        ("reminder", true) => format!("/remind {args}"),
        ("watcher", true) => format!("/watch {args}"),
        ("reminder" | "watcher", false) => {
            return Err(
                "a contract bounds a model's turn — a reminder or a shell watcher has none".into(),
            );
        }
        ("schedule", true) => format!("/watch schedule {args}"),
        ("schedule", false) => format!("/watch schedule {args} {contract}"),
        (_, true) => format!("/cron add {args}"),
        (_, false) => format!("/cron add {args} {contract}"),
    };
    match commands::route(&ctx.runtime, &ctx.source, &command).await {
        Outcome::Reply(reply) => {
            if reply_ok(&reply) {
                Ok(reply)
            } else {
                Err(reply)
            }
        }
        Outcome::Silent => Ok("scheduled".into()),
        Outcome::NotACommand => Err("not a schedule".into()),
    }
}

/// `task_webhook`: the webhook form's fields through the same creation
/// `/watch webhook` uses (so a prompt may carry anything).
pub fn task_webhook(
    ctx: &OpCtx,
    path: &str,
    prompt: &str,
    filter: &str,
    max_body: &str,
    contract: &str,
) -> Result<String, String> {
    use ka_agent_runtime::trigger_ops::WebhookArgs;
    if path.trim().is_empty() || prompt.trim().is_empty() {
        return Err("the webhook needs a path and a prompt".into());
    }
    let contract =
        ka_agent_core::contract_from_flags(contract).map_err(|e| format!("task contract: {e}"))?;
    let max_body_bytes = match max_body.trim() {
        "" => None,
        n => match n
            .parse::<u64>()
            .ok()
            .and_then(|kib| ka_agent_runtime::trigger_ops::body_cap_kib(Some(kib)).ok())
        {
            Some(cap) => cap,
            None => return Err("the size is a number of KiB (16 to 64)".into()),
        },
    };
    let reply = commands::add_webhook_trigger(
        &ctx.runtime,
        &ctx.source,
        &ctx.actor,
        &WebhookArgs {
            hook_path: path,
            prompt,
            secret: None,
            filter: Some(filter.trim()).filter(|f| !f.is_empty()),
            max_body_bytes,
            tools: Vec::new(),
            preflight: false,
            contract,
        },
    );
    if reply_ok(&reply) {
        Ok(reply)
    } else {
        Err(reply)
    }
}

/// `task_trigger`: pause/resume/trigger/remove one trigger.
pub fn task_trigger(ctx: &OpCtx, id: &str, action: &str) -> Result<String, String> {
    use ka_agent_runtime::trigger_ops;
    let task = trigger_ops::resolve_for(&ctx.store, id, &ctx.actor.username)?;
    let now = ctx.runtime.now_zoned();
    match action {
        "pause" => trigger_ops::pause(&ctx.store, &task).map(|()| "paused".to_string()),
        "resume" => trigger_ops::resume(&ctx.store, &task, &now).map(|(what, next)| match next {
            Some(ms) => format!(
                "resumed — {what} {}",
                ka_agent_core::when::describe(ms, &now)
            ),
            None => format!("resumed — {what}"),
        }),
        "trigger" => {
            trigger_ops::fire_now(&ctx.store, &task).map(|()| "armed for the next tick".to_string())
        }
        "remove" => trigger_ops::remove(&ctx.store, &task).map(|()| "removed".to_string()),
        other => Err(format!("unknown action {other:?}")),
    }
}

/// `task_cron`: pause/resume/trigger/remove one cron.
pub fn task_cron(ctx: &OpCtx, id: &str, action: &str) -> Result<String, String> {
    use ka_agent_runtime::cron_ops;
    let task = cron_ops::resolve(&ctx.store, id)?;
    let now = ctx.runtime.now_zoned();
    match action {
        "pause" => cron_ops::pause(&ctx.store, &task).map(|()| "paused".to_string()),
        "resume" => cron_ops::resume(&ctx.store, &task, &now)
            .map(|at| format!("resumed — next {}", ka_agent_core::when::describe(at, &now))),
        "trigger" => {
            cron_ops::trigger(&ctx.store, &task).map(|()| "armed for the next tick".to_string())
        }
        "remove" => cron_ops::remove(&ctx.store, &task).map(|()| "removed".to_string()),
        other => Err(format!("unknown action {other:?}")),
    }
}

/// `task_cancel`: cancel one reminder by id prefix.
pub fn task_cancel(ctx: &OpCtx, id: &str) -> Result<ka_agent_runtime::CancelOutcome, String> {
    ctx.runtime.cancel_scheduled(id).map_err(|e| e.to_string())
}

/// `task_snooze`: move one reminder's next fire (`when` in the `/remind`
/// grammar: `30m`, `18:30`, `tomorrow 9am`, …).
pub fn task_snooze(
    ctx: &OpCtx,
    id: &str,
    when: &str,
) -> Result<ka_agent_runtime::CancelOutcome, String> {
    let now = ctx.runtime.now_zoned();
    let tokens: Vec<&str> = when.split_whitespace().collect();
    let Some(at) = ka_agent_core::when::parse_when(&tokens, &now) else {
        return Err(format!(
            "could not read {when} as a time — try 30m, 18:30 or tomorrow 9am"
        ));
    };
    ctx.runtime
        .snooze_reminder(id, at.at_ms)
        .map_err(|e| e.to_string())
}

/// `task_calendar`: the router's `/calendar` (add/today).
pub async fn task_calendar(ctx: &OpCtx, args: &str) -> Result<String, String> {
    match commands::route(
        &ctx.runtime,
        &ctx.source,
        &format!("/calendar {}", args.trim()),
    )
    .await
    {
        Outcome::Reply(reply) => {
            if reply_ok(&reply) {
                Ok(reply)
            } else {
                Err(reply)
            }
        }
        _ => Err("not a calendar command".into()),
    }
}

/// One approval card the engine is blocked on.
#[derive(Debug, Clone, Serialize)]
pub struct ApprovalCardView {
    pub id: String,
    pub question: String,
    pub detail: Option<String>,
    /// Milliseconds until the ask expires.
    pub expires_in_ms: i64,
    /// Escalated to the admin (D9).
    pub escalated: bool,
}

fn card_view(card: &ka_agent_runtime::ApprovalCard, escalated: bool) -> ApprovalCardView {
    ApprovalCardView {
        id: card.approval_id.clone(),
        question: card.question.clone(),
        detail: card.detail.clone(),
        expires_in_ms: card.expires_at_ms - ka_agent_core::now_ms(),
        escalated,
    }
}

/// `approvals`: the cards the engine is blocked on — the viewer's, the
/// escalated ones and (for an admin) their own accounts'.
pub fn approvals(ctx: &OpCtx) -> Vec<ApprovalCardView> {
    let mut cards: Vec<ApprovalCardView> = ctx
        .runtime
        .pending_approval_cards(&ctx.actor)
        .unwrap_or_default()
        .iter()
        .map(|c| card_view(c, false))
        .collect();
    if ctx.actor.is_admin() {
        for card in ctx.runtime.escalated_cards(50).unwrap_or_default() {
            cards.push(card_view(&card, true));
        }
        for card in ctx
            .runtime
            .cards_for_user(&ctx.actor.username)
            .unwrap_or_default()
        {
            if !cards.iter().any(|c| c.id == card.approval_id) {
                cards.push(card_view(&card, false));
            }
        }
    }
    cards
}

/// `approval_decide`: allow or deny one ask; `session` allows it for the
/// rest of the source's session. Nothing falls back to a denial.
pub async fn approval_decide(ctx: &OpCtx, id: &str, decision: &str) -> Result<(), String> {
    let decision = match decision {
        "y" => ka_agent_core::ApprovalDecision::Allow,
        "n" => ka_agent_core::ApprovalDecision::Deny,
        "session" => {
            return ctx
                .runtime
                .decide_for_session(id, &ctx.source)
                .await
                .map_err(|e| e.to_string());
        }
        other => return Err(format!("unknown decision {other:?} — use y, n or session")),
    };
    ctx.runtime
        .decide(id, decision, &ctx.source)
        .await
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Memory: the /memory page, its editor and review inbox.
// ---------------------------------------------------------------------------

/// One memory file contributing to the compile.
#[derive(Debug, Clone, Serialize)]
pub struct MemoryFileView {
    pub name: String,
    pub bytes: usize,
}

/// One accepted entry.
#[derive(Debug, Clone, Serialize)]
pub struct MemoryEntryView {
    pub id: String,
    pub file: String,
    pub text: String,
    pub source: String,
}

/// One pending proposal.
#[derive(Debug, Clone, Serialize)]
pub struct MemoryCandidateView {
    pub id: String,
    pub source: String,
    pub role: String,
    pub text: String,
}

/// One memory commit.
#[derive(Debug, Clone, Serialize)]
pub struct MemoryCommitView {
    pub hash: String,
    pub subject: String,
    pub at: String,
}

/// `memory`: what `/memory` renders — the compile report, the accepted
/// entries, the compiled text, the review inbox and the commit log.
#[derive(Debug, Clone, Serialize)]
pub struct MemoryView {
    pub total_bytes: usize,
    pub budget_bytes: usize,
    pub truncated: bool,
    pub files: Vec<MemoryFileView>,
    pub entries: Vec<MemoryEntryView>,
    pub entries_error: Option<String>,
    pub compiled: Option<String>,
    pub compiled_error: Option<String>,
    /// The last lines of facts.md, raw: the candidate diff's context.
    pub facts_tail: String,
    pub candidates: Vec<MemoryCandidateView>,
    pub log: Vec<MemoryCommitView>,
    pub log_error: Option<String>,
}

/// `memory`: the `/memory` page's data.
pub fn memory(ctx: &OpCtx) -> Result<MemoryView, String> {
    let report = ctx
        .runtime
        .memory_report_for(&ctx.actor)
        .map_err(|e| e.to_string())?;
    let (entries, entries_error) = match ctx.runtime.memory_entries(&ctx.actor) {
        Ok(entries) => (
            entries
                .into_iter()
                .map(|e| MemoryEntryView {
                    id: e.id,
                    file: e.file,
                    text: e.text,
                    source: e.source,
                })
                .collect(),
            None,
        ),
        Err(e) => (Vec::new(), Some(e.to_string())),
    };
    let (compiled, compiled_error) = match ctx.runtime.memory_compiled_text(&ctx.actor) {
        Ok(text) => (Some(text), None),
        Err(e) => (None, Some(e.to_string())),
    };
    let facts_tail = ctx
        .runtime
        .memory_facts_text(&ctx.actor)
        .ok()
        .flatten()
        .unwrap_or_default()
        .lines()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|l| format!("  {l}\n"))
        .collect::<String>();
    let candidates = ctx
        .runtime
        .pending_candidates_for(&ctx.actor)
        .unwrap_or_default()
        .into_iter()
        .map(|c| MemoryCandidateView {
            id: c.id.as_str().to_string(),
            source: c.source,
            role: c.role,
            text: c.text,
        })
        .collect();
    let (log, log_error) = match ctx.runtime.memory_log(10, &ctx.actor) {
        Ok(rows) => (
            rows.into_iter()
                .map(|(hash, subject, at)| MemoryCommitView { hash, subject, at })
                .collect(),
            None,
        ),
        Err(e) => (Vec::new(), Some(e.to_string())),
    };
    Ok(MemoryView {
        total_bytes: report.total_bytes,
        budget_bytes: report.budget_bytes,
        truncated: report.truncated,
        files: report
            .files
            .into_iter()
            .map(|f| MemoryFileView {
                name: f.name,
                bytes: f.bytes,
            })
            .collect(),
        entries,
        entries_error,
        compiled,
        compiled_error,
        facts_tail,
        candidates,
        log,
        log_error,
    })
}

/// `memory_remember`: accept one fact now (facts.md + commit).
pub fn memory_remember(ctx: &OpCtx, text: &str) -> Result<String, String> {
    if text.trim().is_empty() {
        return Err("nothing to remember (empty text)".into());
    }
    ctx.runtime
        .remember(text, &ctx.source, &ctx.actor)
        .map(|id| format!("remembered {id}"))
        .map_err(|e| e.to_string())
}

/// `memory_undo`: revert the last memory commit.
pub fn memory_undo(ctx: &OpCtx) -> Result<String, String> {
    ctx.runtime
        .memory_undo(&ctx.actor)
        .map(|subject| format!("reverted: {subject}"))
        .map_err(|e| e.to_string())
}

/// `memory_propose`: queue one fact for review.
pub fn memory_propose(ctx: &OpCtx, text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("nothing to remember (empty text)".into());
    }
    ctx.runtime
        .propose_memory(&ctx.source, text, None, &ctx.actor)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// `memory_forget`: remove one accepted entry.
pub fn memory_forget(ctx: &OpCtx, id: &str) -> Result<bool, String> {
    ctx.runtime
        .forget(id, &ctx.actor)
        .map_err(|e| e.to_string())
}

/// `memory_candidate`: apply one review decision (`y` accepts, `n`
/// rejects); an unknown decision changes nothing.
pub fn memory_candidate(ctx: &OpCtx, id: &str, decision: &str) -> Result<bool, String> {
    match decision {
        "y" => ctx.runtime.accept_candidate(id, &ctx.actor),
        "n" => ctx.runtime.reject_candidate(id, &ctx.actor),
        other => {
            return Err(format!(
                "unknown decision {other}: nothing was changed — use accept or reject"
            ));
        }
    }
    .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Keys, extensions and skills: the credentials, the MCP surface, the log
// tail and the skill library.
// ---------------------------------------------------------------------------

/// `keys`: which provider keys and channel secrets exist — names only — and
/// where the current model's key stands.
#[derive(Debug, Clone, Serialize)]
pub struct KeysView {
    pub providers: Vec<String>,
    pub secrets: Vec<String>,
    pub model: Option<String>,
    pub model_key: ModelKeyView,
}

/// `keys`: the `/keys` page's data.
pub fn keys(ctx: &OpCtx) -> KeysView {
    let env_path = ka_agent_port::catalog::engine_env_path(&ctx.runtime.engine_home());
    let env = ka_agent_port::catalog::read_env_file(&env_path);
    let mut providers: Vec<String> = env.keys().cloned().collect();
    providers.sort();
    let mut secrets: Vec<String> = std::fs::read_dir(ctx.runtime.data_root().join("secrets"))
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    secrets.sort();
    let (model, model_key) = match ctx.runtime.model_key_state() {
        Ok(Some((id, ka_agent_runtime::ModelKeyState::Present))) => {
            (Some(id), ModelKeyView::Present)
        }
        Ok(Some((id, ka_agent_runtime::ModelKeyState::Missing(env)))) => {
            (Some(id), ModelKeyView::Missing { env })
        }
        Ok(Some((id, ka_agent_runtime::ModelKeyState::Keyless))) => {
            (Some(id), ModelKeyView::Keyless)
        }
        Ok(None) => (None, ModelKeyView::None),
        Err(e) => (
            None,
            ModelKeyView::Error {
                message: e.to_string(),
            },
        ),
    };
    KeysView {
        providers,
        secrets,
        model,
        model_key,
    }
}

/// `keys_provider`: write one provider key into the engine `.env` (0600).
/// The value is never rendered or audited.
pub fn keys_provider(ctx: &OpCtx, name: &str, value: &str) -> Result<String, String> {
    let name = name.trim();
    let valid = (2..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if !valid {
        return Err("bad key name (A-Z, 0-9, _)".into());
    }
    if value.is_empty() {
        return Err("empty value".into());
    }
    let path = ka_agent_port::catalog::engine_env_path(&ctx.runtime.engine_home());
    ka_agent_port::catalog::upsert_env_file(&path, name, value).map_err(|e| e.to_string())?;
    let mut rec = ka_agent_core::AuditRecord::new("operator", "key.set", name, None)
        .with_role(ka_agent_core::ADMIN_ROLE);
    let _ = ctx.store.append_audit(&mut rec);
    Ok(format!(
        "{name} set (0600) — applies the next time a worker starts"
    ))
}

/// `keys_secret`: write one secret file (0600). Same "never echo" rule as
/// the CLI.
pub fn keys_secret(ctx: &OpCtx, name: &str, value: &str) -> Result<String, String> {
    let name = name.trim();
    let valid = (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !valid || name == "." || name == ".." {
        return Err("bad secret name".into());
    }
    if value.is_empty() {
        return Err("empty value".into());
    }
    let dir = ctx.runtime.data_root().join("secrets");
    ka_agent_core::secret::store(name, value, &dir).map_err(|e| e.to_string())?;
    let mut rec = ka_agent_core::AuditRecord::new("operator", "secret.set", name, None)
        .with_role(ka_agent_core::ADMIN_ROLE);
    let _ = ctx.store.append_audit(&mut rec);
    Ok(format!("secret {name} set (0600)"))
}

/// `keys_secret_rm`: delete one secret file (the CLI's `secret rm`).
pub fn keys_secret_rm(ctx: &OpCtx, name: &str) -> Result<String, String> {
    let name = name.trim();
    let valid = (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !valid || name == "." || name == ".." {
        return Err("bad secret name".into());
    }
    std::fs::remove_file(ctx.runtime.data_root().join("secrets").join(name))
        .map_err(|e| e.to_string())?;
    let mut rec = ka_agent_core::AuditRecord::new("operator", "secret.rm", name, None)
        .with_role(ka_agent_core::ADMIN_ROLE);
    let _ = ctx.store.append_audit(&mut rec);
    Ok(format!("secret {name} removed"))
}

/// `mcp_add`: append one MCP server to `[[mcp]]` and hot-reload.
pub async fn mcp_add(
    ctx: &OpCtx,
    name: &str,
    kind: &str,
    command: &str,
    url: &str,
    env_lines: &str,
) -> Result<String, String> {
    let name = name.trim();
    if !ka_agent_core::config::McpServer::valid_name(name) {
        return Err("MCP name: [a-z0-9_-], up to 32, not kagent".into());
    }
    let command = command.trim();
    let url = url.trim();
    let (command, url) = match kind {
        "http" if !url.is_empty() => (None, Some(url.to_string())),
        "stdio" if !command.is_empty() => {
            let mut words = command.split_whitespace();
            let bin = words.next().unwrap_or_default().to_string();
            (
                Some((bin, words.map(str::to_string).collect::<Vec<_>>())),
                None,
            )
        }
        _ => return Err("give exactly one of a stdio command or an http url".into()),
    };
    let mut server = ka_agent_core::config::McpServer {
        name: name.to_string(),
        url,
        ..Default::default()
    };
    if let Some((bin, args)) = command {
        server.command = Some(bin);
        server.args = args;
    }
    for line in env_lines.lines() {
        if let Some((k, v)) = line.split_once('=') {
            let (k, v) = (k.trim(), v.trim());
            if k.is_empty() {
                continue;
            }
            if kind == "http" {
                server.headers.insert(k.to_string(), v.to_string());
            } else {
                server.env.insert(k.to_string(), v.to_string());
            }
        }
    }
    let Some(path) = ctx.runtime.config_path() else {
        return Err("no config file to edit".into());
    };
    let cfg = ctx.runtime.config();
    let mut servers = cfg.mcp.clone();
    if servers.iter().any(|m| m.name == name) {
        return Err("an MCP server with that name exists".into());
    }
    servers.push(server);
    let new_cfg =
        ka_agent_core::config_file::set_mcp(&path, &servers).map_err(|e| e.to_string())?;
    ctx.runtime.reload_config(new_cfg, false).await;
    Ok(format!(
        "MCP server {name} added — the next worker starts it"
    ))
}

/// `mcp_rm`: remove one MCP server by name.
pub async fn mcp_rm(ctx: &OpCtx, name: &str) -> Result<String, String> {
    let Some(path) = ctx.runtime.config_path() else {
        return Err("no config file to edit".into());
    };
    let cfg = ctx.runtime.config();
    let servers: Vec<_> = cfg.mcp.iter().filter(|m| m.name != name).cloned().collect();
    if servers.len() == cfg.mcp.len() {
        return Err("no such MCP server".into());
    }
    let new_cfg =
        ka_agent_core::config_file::set_mcp(&path, &servers).map_err(|e| e.to_string())?;
    ctx.runtime.reload_config(new_cfg, false).await;
    Ok(format!("MCP server {name} removed"))
}

/// One MCP server of `/extensions`.
#[derive(Debug, Clone, Serialize)]
pub struct McpServerView {
    pub name: String,
    /// `stdio` or `http`.
    pub transport: Option<String>,
    /// The binary or the URL.
    pub target: Option<String>,
    pub args: String,
}

/// One installed plugin.
#[derive(Debug, Clone, Serialize)]
pub struct PluginView {
    pub id: String,
    pub version: String,
    pub enabled: bool,
}

/// One hook.
#[derive(Debug, Clone, Serialize)]
pub struct HookView {
    pub on: String,
    pub tool: Option<String>,
    pub command: String,
}

/// `extensions`: what the engine can reach beyond its tools.
#[derive(Debug, Clone, Serialize)]
pub struct ExtensionsView {
    pub mcp: Vec<McpServerView>,
    pub plugins: Vec<PluginView>,
    /// False when there is no readable plugin lockfile.
    pub plugins_loaded: bool,
    pub hooks: Vec<HookView>,
    pub tools: Vec<String>,
}

/// `extensions`: the `/extensions` page's data.
pub fn extensions(ctx: &OpCtx) -> ExtensionsView {
    let cfg = ctx.runtime.config();
    let mcp = cfg
        .mcp
        .iter()
        .map(|m| McpServerView {
            name: m.name.clone(),
            transport: if m.command.is_some() {
                Some("stdio".into())
            } else if m.url.is_some() {
                Some("http".into())
            } else {
                None
            },
            target: m.command.clone().or_else(|| m.url.clone()),
            args: m.args.join(" "),
        })
        .collect();
    let lock = ctx.runtime.data_root().join("plugins/installed.json");
    let (plugins, plugins_loaded) = match ka_agent_plugins::Lockfile::load(&lock) {
        Ok(l) => (
            l.plugins
                .iter()
                .map(|p| PluginView {
                    id: p.id.clone(),
                    version: p.version.clone(),
                    enabled: p.enabled,
                })
                .collect(),
            true,
        ),
        Err(_) => (Vec::new(), false),
    };
    let hooks = cfg
        .hooks
        .iter()
        .map(|h| HookView {
            on: h.on.clone(),
            tool: h.tool.clone(),
            command: h.command.clone(),
        })
        .collect();
    ExtensionsView {
        mcp,
        plugins,
        plugins_loaded,
        hooks,
        tools: ctx.runtime.tools(&ctx.actor),
    }
}

/// `logs`: the daemon log's tail.
#[derive(Debug, Clone, Serialize)]
pub struct LogView {
    pub path: String,
    pub total_lines: usize,
    pub shown_lines: usize,
    pub tail: String,
}

/// `logs`: the last 300 lines of the daemon log (at most 256 KiB read).
pub fn logs(ctx: &OpCtx) -> LogView {
    use std::io::{Read, Seek, SeekFrom};
    let path = ctx.runtime.data_root().join("logs/daemon.log");
    // Read only the last 256 KiB: a rotated log can be large, and the page
    // only shows the tail.
    let mut text = String::new();
    if let Ok(mut f) = std::fs::File::open(&path) {
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let start = len.saturating_sub(256 * 1024);
        if f.seek(SeekFrom::Start(start)).is_ok() {
            let mut buf = Vec::new();
            let _ = f.read_to_end(&mut buf);
            text = String::from_utf8_lossy(&buf).into_owned();
            if start > 0 {
                // Drop the partial first line of a mid-line seek.
                if let Some(nl) = text.find('\n') {
                    text = text[nl + 1..].to_string();
                }
            }
        }
    }
    let lines: Vec<&str> = text.lines().collect();
    let tail: String = lines
        .iter()
        .skip(lines.len().saturating_sub(300))
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    LogView {
        path: path.display().to_string(),
        total_lines: lines.len(),
        shown_lines: lines.len().min(300),
        tail,
    }
}

/// One skill of the library, with its provisioning per engine home.
#[derive(Debug, Clone, Serialize)]
pub struct SkillRowView {
    pub name: String,
    pub description: String,
    /// One entry per home of `SkillsView::roles`, in the same order.
    pub enabled: Vec<bool>,
}

/// One proposed skill awaiting review.
#[derive(Debug, Clone, Serialize)]
pub struct SkillProposalView {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// `skills`: the library and which engine home has each skill.
#[derive(Debug, Clone, Serialize)]
pub struct SkillsView {
    /// The admin first, then every configured role.
    pub roles: Vec<String>,
    pub rows: Vec<SkillRowView>,
    pub proposals: Vec<SkillProposalView>,
}

/// `skills`: the `/skills` page's data.
pub fn skills(ctx: &OpCtx) -> SkillsView {
    let cfg = ctx.runtime.config();
    let admin_home = ctx.runtime.engine_home();
    let library = ka_agent_runtime::skills::Skills::new(&admin_home).available();
    // One engine home per role (admin first).
    let mut homes: Vec<(String, std::path::PathBuf)> =
        vec![(ka_agent_core::ADMIN_ROLE.to_string(), admin_home.clone())];
    for role in &cfg.roles {
        homes.push((role.name.clone(), ctx.runtime.role_engine_home(&role.name)));
    }
    let enabled: Vec<std::collections::HashSet<String>> = homes
        .iter()
        .map(|(_, home)| {
            ka_agent_runtime::skills::Skills::new(home)
                .enabled()
                .into_iter()
                .map(|s| s.name)
                .collect()
        })
        .collect();
    let mut names: Vec<String> = library.iter().map(|s| s.name.clone()).collect();
    for set in &enabled {
        for n in set {
            if !names.contains(n) {
                names.push(n.clone());
            }
        }
    }
    names.sort();
    let rows = names
        .iter()
        .map(|name| SkillRowView {
            name: name.clone(),
            description: library
                .iter()
                .find(|s| &s.name == name)
                .map(|s| s.description.clone())
                .unwrap_or_default(),
            enabled: enabled.iter().map(|set| set.contains(name)).collect(),
        })
        .collect();
    let proposals = ctx
        .store
        .pending_skill_candidates()
        .unwrap_or_default()
        .into_iter()
        .map(|p| SkillProposalView {
            id: p.id,
            name: p.name,
            description: p.description,
        })
        .collect();
    SkillsView {
        roles: homes.into_iter().map(|(role, _)| role).collect(),
        rows,
        proposals,
    }
}

/// `skill_toggle`: provision or unprovision one skill in one role's engine
/// home.
pub fn skill_toggle(ctx: &OpCtx, name: &str, role: &str, enable: bool) -> Result<String, String> {
    let role = if role.is_empty() {
        ka_agent_core::ADMIN_ROLE.to_string()
    } else {
        role.to_string()
    };
    let cfg = ctx.runtime.config();
    if role != ka_agent_core::ADMIN_ROLE && !cfg.roles.iter().any(|r| r.name == role) {
        return Err("unknown role".into());
    }
    let home = if role == ka_agent_core::ADMIN_ROLE {
        ctx.runtime.engine_home()
    } else {
        ctx.runtime.role_engine_home(&role)
    };
    let skills = ka_agent_runtime::skills::Skills::new(&home);
    let result = if enable {
        skills.enable(name)
    } else {
        skills.disable(name)
    };
    match result {
        Ok(true) => Ok(format!(
            "{} {name} for role {role}",
            if enable { "enabled" } else { "disabled" }
        )),
        Ok(false) => Err(format!("no skill {name:?} in the library")),
        Err(e) => Err(e.to_string()),
    }
}

/// `tools_disable`: the profile-wide engine baseline (also the admin's).
pub async fn tools_disable(ctx: &OpCtx, specs: &str) -> Result<String, String> {
    let specs: Vec<String> = specs
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let Some(path) = ctx.runtime.config_path() else {
        return Err("no config file to edit".into());
    };
    let new_cfg =
        ka_agent_core::config_file::set_tools_disable(&path, &specs).map_err(|e| e.to_string())?;
    ctx.runtime.reload_config(new_cfg, false).await;
    Ok(format!("tools.disable has {} spec(s)", specs.len()))
}

// ---------------------------------------------------------------------------
// Grants, profiles, roles and identities: the authority and who-is-who of
// the panel.
// ---------------------------------------------------------------------------

/// `grants`: the scoped tool grants.
pub fn grants(ctx: &OpCtx) -> Vec<String> {
    crate::grants::Grants::load(&ctx.store)
        .unwrap_or_default()
        .scopes
}

/// `grant_add`: add one scope grant.
pub fn grant_add(ctx: &OpCtx, scope: &str) -> Result<(), String> {
    let mut grants = crate::grants::Grants::load(&ctx.store).map_err(|e| e.to_string())?;
    grants.add(scope);
    grants.save(&ctx.store).map_err(|e| e.to_string())
}

/// `grant_rm`: drop one scope grant.
pub fn grant_rm(ctx: &OpCtx, scope: &str) -> Result<(), String> {
    let mut grants = crate::grants::Grants::load(&ctx.store).map_err(|e| e.to_string())?;
    grants.remove(scope);
    grants.save(&ctx.store).map_err(|e| e.to_string())
}

/// One configured role, as the profiles page lists it.
#[derive(Debug, Clone, Serialize)]
pub struct RoleRowView {
    pub name: String,
    pub mode: String,
    pub allow: Vec<String>,
    pub budget_daily_usd: Option<f64>,
}

/// One linked identity.
#[derive(Debug, Clone, Serialize)]
pub struct IdentityRowView {
    pub channel: String,
    pub address: String,
    pub role: String,
    pub username: Option<String>,
}

/// `profiles`: the profiles on disk, the configured roles and the linked
/// identities.
#[derive(Debug, Clone, Serialize)]
pub struct ProfilesView {
    pub active: String,
    pub profiles: Vec<String>,
    pub roles: Vec<RoleRowView>,
    pub tools_disable: Vec<String>,
    pub identities: Vec<IdentityRowView>,
}

/// `profiles`: the `/profiles` page's data.
pub fn profiles(ctx: &OpCtx) -> ProfilesView {
    let cfg = ctx.runtime.config();
    ProfilesView {
        active: ka_agent_core::layout::profile_name(),
        profiles: ka_agent_core::layout::list_profiles(),
        roles: cfg
            .roles
            .iter()
            .map(|r| RoleRowView {
                name: r.name.clone(),
                mode: r.mode.clone(),
                allow: r.allow.clone(),
                budget_daily_usd: r.budget_daily_usd,
            })
            .collect(),
        tools_disable: cfg.tools.disable.clone(),
        identities: ctx
            .store
            .list_identities()
            .unwrap_or_default()
            .into_iter()
            .map(|i| IdentityRowView {
                channel: i.channel,
                address: i.address,
                role: i.role,
                username: i.username,
            })
            .collect(),
    }
}

/// The role editor's data.
#[derive(Debug, Clone, Serialize)]
pub struct RoleEditView {
    pub editing: bool,
    pub name: String,
    pub mode: String,
    pub modes: Vec<ModeOption>,
    pub allow: Vec<String>,
    pub disable: Vec<String>,
    pub workspace: Option<String>,
    pub budget_daily_usd: Option<f64>,
    pub commands: Vec<String>,
}

/// `role_edit`: one role's definition, or a blank draft for a new role.
pub fn role_edit(ctx: &OpCtx, name: Option<&str>) -> Result<RoleEditView, String> {
    let cfg = ctx.runtime.config();
    let existing = name.and_then(|n| cfg.roles.iter().find(|r| r.name == n).cloned());
    if name.is_some() && existing.is_none() {
        return Err("no such role in the config".into());
    }
    let editing = existing.is_some();
    let role = existing.unwrap_or_else(|| ka_agent_core::config::RoleSpec {
        name: String::new(),
        mode: "ask".into(),
        ..Default::default()
    });
    Ok(RoleEditView {
        editing,
        name: role.name.clone(),
        mode: role.mode.clone(),
        modes: commands::MODES
            .iter()
            .map(|(name, description)| ModeOption {
                name: name.to_string(),
                description: description.to_string(),
            })
            .collect(),
        allow: role.allow.clone(),
        disable: role.disable.clone(),
        workspace: role.workspace.as_ref().map(|p| p.display().to_string()),
        budget_daily_usd: role.budget_daily_usd,
        commands: role.commands.clone(),
    })
}

/// A role form's fields, already split and parsed by the caller.
#[derive(Debug, Clone, Default)]
pub struct RoleDraft {
    pub original: String,
    pub name: String,
    pub mode: String,
    pub allow: Vec<String>,
    pub disable: Vec<String>,
    pub workspace: Option<String>,
    pub budget_daily_usd: Option<f64>,
    pub commands: Vec<String>,
}

/// `role_save`: validate and write `[[role]]` through the core config
/// editor (the whole file is re-validated before it is written).
pub async fn role_save(ctx: &OpCtx, draft: RoleDraft) -> Result<String, String> {
    let name = draft.name.trim().to_string();
    if !ka_agent_core::valid_role_name(&name) {
        return Err("role name must be [a-z0-9-], 1..=32".into());
    }
    if !draft.original.is_empty() && draft.original != name {
        return Err("renaming a role is not supported (identities and crons reference it)".into());
    }
    let Some(path) = ctx.runtime.config_path() else {
        return Err("no config file to edit".into());
    };
    let cfg = ctx.runtime.config();
    let mut roles = cfg.roles.clone();
    let mut role = if draft.original.is_empty() {
        ka_agent_core::config::RoleSpec {
            name: name.clone(),
            grants: Default::default(),
            ..Default::default()
        }
    } else {
        match roles.iter().find(|r| r.name == draft.original) {
            Some(r) => r.clone(),
            None => return Err("no such role any more".into()),
        }
    };
    role.mode = if draft.mode.is_empty() {
        "ask".into()
    } else {
        draft.mode
    };
    role.allow = draft.allow;
    role.disable = draft.disable;
    role.workspace = draft
        .workspace
        .filter(|w| !w.trim().is_empty())
        .map(std::path::PathBuf::from);
    role.budget_daily_usd = draft.budget_daily_usd;
    role.commands = draft.commands;
    if draft.original.is_empty() {
        roles.push(role);
    } else if let Some(slot) = roles.iter_mut().find(|r| r.name == draft.original) {
        *slot = role;
    }
    let new_cfg =
        ka_agent_core::config_file::set_roles(&path, &roles).map_err(|e| e.to_string())?;
    ctx.runtime.reload_config(new_cfg, false).await;
    Ok(format!(
        "role {name} saved — workers pick it up with the next message"
    ))
}

/// `role_delete`: refuse while identities or crons still reference the role
/// unless `force`.
pub async fn role_delete(ctx: &OpCtx, name: &str, force: bool) -> Result<String, String> {
    let Some(path) = ctx.runtime.config_path() else {
        return Err("no config file to edit".into());
    };
    let cfg = ctx.runtime.config();
    let mut roles = cfg.roles.clone();
    let Some(index) = roles.iter().position(|r| r.name == name) else {
        return Err("no such role".into());
    };
    let identities = ctx
        .store
        .list_identities()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| i.role == name)
        .count();
    let crons = ctx
        .runtime
        .list_crons()
        .unwrap_or_default()
        .into_iter()
        .filter(|t| {
            t.payload
                .as_deref()
                .and_then(ka_agent_core::CronSpec::from_payload)
                .and_then(|s| s.role)
                .as_deref()
                == Some(name)
        })
        .count();
    if (identities > 0 || crons > 0) && !force {
        return Err(format!(
            "role {name} is still bound to {identities} identity(ies) and {crons} cron(s) — reassign/remove them or submit force=1"
        ));
    }
    roles.remove(index);
    let new_cfg =
        ka_agent_core::config_file::set_roles(&path, &roles).map_err(|e| e.to_string())?;
    ctx.runtime.reload_config(new_cfg, false).await;
    Ok(format!("role {name} deleted"))
}

/// `identity_link`: bind a channel identity to a role.
pub fn identity_link(
    ctx: &OpCtx,
    channel: &str,
    address: &str,
    role: &str,
) -> Result<String, String> {
    let channel = channel.trim();
    let address = address.trim();
    let role = role.trim();
    let channel_ok = !channel.is_empty()
        && channel
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !channel_ok || address.is_empty() || address.chars().any(char::is_control) {
        return Err("channel/address are not valid".into());
    }
    let cfg = ctx.runtime.config();
    if role != ka_agent_core::ADMIN_ROLE && !cfg.roles.iter().any(|r| r.name == role) {
        return Err("role is not defined in the config".into());
    }
    match ctx
        .store
        .link_identity_as(channel, address, &ctx.source, role)
        .map_err(|e| e.to_string())?
    {
        true => {
            let mut rec = ka_agent_core::AuditRecord::new(
                "operator",
                ka_agent_core::audit::actions::IDENTITY_LINK,
                &format!("{channel}:{address}"),
                Some(format!("role {role}")),
            )
            .with_role(ka_agent_core::ADMIN_ROLE);
            let _ = ctx.store.append_audit(&mut rec);
            Ok(format!("linked {channel}:{address} as role {role}"))
        }
        false => Err(format!(
            "{channel}:{address} was already linked (use set role to change it)"
        )),
    }
}

/// `identity_unlink`: remove one binding (audited).
pub fn identity_unlink(ctx: &OpCtx, channel: &str, address: &str) -> Result<String, String> {
    if channel == "web" {
        return Err(format!(
            "a web identity ({channel}:{address}) is an account's panel login — unlinking it \
             here would cut that account off; disable the account on the Users page instead"
        ));
    }
    match ctx
        .store
        .unlink_identity(channel, address)
        .map_err(|e| e.to_string())?
    {
        true => {
            let mut rec = ka_agent_core::AuditRecord::new(
                "operator",
                ka_agent_core::audit::actions::IDENTITY_UNLINK,
                &format!("{channel}:{address}"),
                None,
            )
            .with_role(ka_agent_core::ADMIN_ROLE);
            let _ = ctx.store.append_audit(&mut rec);
            Ok(format!("unlinked {channel}:{address}"))
        }
        false => Err("no such identity".into()),
    }
}

/// `identity_role`: reassign one identity's role (audited with the admin
/// role, like the CLI).
pub fn identity_role(ctx: &OpCtx, channel: &str, address: &str, role: &str) -> Result<(), String> {
    let role = role.trim();
    if channel.is_empty() || address.is_empty() || role.is_empty() {
        return Err("channel, address and role are all needed".into());
    }
    if channel == "web" {
        return Err(
            "a web identity is an account's panel login — it follows the account's role; set \
             that on the Users page instead"
                .into(),
        );
    }
    // The same rule as `ka-agent identity role`: the role exists or nothing moves.
    if role != ka_agent_core::ADMIN_ROLE
        && !ctx.runtime.config().roles.iter().any(|r| r.name == role)
    {
        return Err(format!(
            "role {role:?} is not defined — add it to the config first"
        ));
    }
    ctx.store
        .set_identity_role(channel, address, role)
        .map_err(|e| format!("the role was not changed: {e}"))?;
    let mut rec = ka_agent_core::AuditRecord::new(
        "operator",
        ka_agent_core::audit::actions::IDENTITY_ROLE,
        &format!("{channel}:{address}"),
        Some(format!("role → {role}")),
    )
    .with_role(ka_agent_core::ADMIN_ROLE);
    let _ = ctx.store.append_audit(&mut rec);
    Ok(())
}

// ---------------------------------------------------------------------------
// Chrome and the last read surfaces: doctor, backup, history, audit,
// intents, usage, contacts and attachments. These are operator-only views
// (like `doctor`), so they take the runtime rather than an `OpCtx`.
// ---------------------------------------------------------------------------

/// The sidebar chrome: the persona name and the live badge counts.
#[derive(Debug, Clone, Serialize)]
pub struct Chrome {
    pub persona: String,
    pub approvals: usize,
    pub review: usize,
    pub queued: usize,
}

/// `chrome`: the operator's persona name and badge counts.
pub fn chrome(runtime: &Runtime) -> Chrome {
    let operator = ka_agent_core::Principal::operator();
    Chrome {
        persona: runtime.persona_name(),
        approvals: runtime
            .pending_approval_cards(&operator)
            .map(|c| c.len())
            .unwrap_or(0),
        review: runtime
            .pending_candidates_for(&operator)
            .map(|c| c.len())
            .unwrap_or(0),
        queued: runtime.queued(&operator).map(|q| q.len()).unwrap_or(0),
    }
}

/// A millisecond timestamp in the operator's zone (`YYYY-MM-DD HH:MM`).
pub fn local_timestamp(runtime: &Runtime, at_ms: i64) -> String {
    jiff::Timestamp::from_millisecond(at_ms)
        .map(|t| t.to_zoned(runtime.now_zoned().time_zone().clone()))
        .map(|t| t.strftime("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// One in-process doctor check.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheckView {
    pub ok: bool,
    pub check: String,
    pub detail: String,
}

/// One row of the full `ka-agent doctor --json`.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorFullCheckView {
    pub level: String,
    pub text: String,
}

/// `doctor`: the in-process checks plus the full JSON run, when it ran.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorView {
    pub checks: Vec<DoctorCheckView>,
    pub full: Option<Vec<DoctorFullCheckView>>,
}

/// The output of a child command the panel runs.
#[derive(Debug, Clone, Serialize)]
pub struct CommandOutput {
    pub ok: bool,
    pub text: String,
}

/// `doctor`: the health checks (config, model key, store, data-root
/// permissions, web publication, channel tokens) and the full child run.
pub async fn doctor(runtime: &Runtime) -> DoctorView {
    let mut checks: Vec<DoctorCheckView> = Vec::new();
    let cfg = runtime.config();
    checks.push(DoctorCheckView {
        ok: true,
        check: "config".into(),
        detail: format!(
            "loaded from {}",
            runtime
                .config_path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(no file)".into())
        ),
    });
    match runtime.model_key_state() {
        Ok(Some((id, ka_agent_runtime::ModelKeyState::Present))) => checks.push(DoctorCheckView {
            ok: true,
            check: "model".into(),
            detail: format!("{id} · key present"),
        }),
        Ok(Some((id, ka_agent_runtime::ModelKeyState::Keyless))) => checks.push(DoctorCheckView {
            ok: true,
            check: "model".into(),
            detail: format!("{id} · no key needed"),
        }),
        Ok(Some((id, ka_agent_runtime::ModelKeyState::Missing(env)))) => {
            checks.push(DoctorCheckView {
                ok: false,
                check: "model".into(),
                detail: format!("{id} needs {env} — `ka-agent key set {env}`"),
            })
        }
        Ok(None) => checks.push(DoctorCheckView {
            ok: false,
            check: "model".into(),
            detail: "no model — `ka-agent setup`".into(),
        }),
        Err(e) => checks.push(DoctorCheckView {
            ok: false,
            check: "model".into(),
            detail: e.to_string(),
        }),
    }
    let version = runtime.store().user_version().unwrap_or(0);
    checks.push(DoctorCheckView {
        ok: version > 0,
        check: "store".into(),
        detail: format!("state.db schema v{version}, {} sessions", {
            runtime
                .store()
                .list_recent_sessions(1000, false)
                .map(|s| s.len())
                .unwrap_or(0)
        }),
    });
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let root = runtime.data_root();
        let mode = std::fs::metadata(&root)
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(0);
        let ok = mode & 0o077 == 0;
        checks.push(DoctorCheckView {
            ok,
            check: "data root".into(),
            detail: format!(
                "{} · {:03o}{}",
                root.display(),
                mode,
                if ok {
                    ""
                } else {
                    " — others can enter; `ka-agent doctor --fix` tightens it"
                }
            ),
        });
    }
    let web_url = runtime
        .store()
        .meta_get("web.url")
        .ok()
        .flatten()
        .filter(|u| !u.is_empty());
    checks.push(DoctorCheckView {
        ok: web_url.is_some() || !cfg.web.enabled,
        check: "web".into(),
        detail: web_url.unwrap_or_else(|| "not published (disabled or failed to bind)".into()),
    });
    let secrets = runtime.data_root().join("secrets");
    let token_state = |enabled: bool, name: Option<&str>| -> (bool, String) {
        if !enabled {
            return (true, "off".into());
        }
        match name {
            Some(n) if secrets.join(n).is_file() => (true, format!("secret {n} present")),
            Some(n) => (
                false,
                format!("secret {n} missing — `ka-agent secret set {n}`"),
            ),
            None => (false, "enabled without token_secret".into()),
        }
    };
    let (t_ok, t_text) = token_state(cfg.telegram.enabled, cfg.telegram.token_secret.as_deref());
    checks.push(DoctorCheckView {
        ok: t_ok,
        check: "telegram".into(),
        detail: t_text,
    });
    let (m_ok, m_text) = token_state(cfg.matrix.enabled, cfg.matrix.token_secret.as_deref());
    checks.push(DoctorCheckView {
        ok: m_ok,
        check: "matrix".into(),
        detail: m_text,
    });
    DoctorView {
        checks,
        full: full_doctor(runtime).await,
    }
}

/// The full `ka-agent doctor --json` rows (fixed args: the page supplies no
/// input).
async fn full_doctor(runtime: &Runtime) -> Option<Vec<DoctorFullCheckView>> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("doctor").arg("--json");
    if let Some(cfg) = runtime.config_path() {
        cmd.arg("--config").arg(cfg);
    }
    cmd.env("KA_AGENT_DATA_DIR", runtime.data_root());
    let out = cmd.output().await.ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
    let checks = v["checks"].as_array()?;
    Some(
        checks
            .iter()
            .map(|c| DoctorFullCheckView {
                level: c["level"].as_str().unwrap_or("info").to_string(),
                text: c["text"].as_str().unwrap_or("").to_string(),
            })
            .collect(),
    )
}

/// Run one of the binary's own fixed-argument commands and capture its
/// output.
async fn run_self(runtime: &Runtime, args: &[&str]) -> Result<CommandOutput, String> {
    let exe = std::env::current_exe().map_err(|_| "cannot locate the binary".to_string())?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(args);
    if let Some(cfg) = runtime.config_path() {
        cmd.arg("--config").arg(cfg);
    }
    cmd.env("KA_AGENT_DATA_DIR", runtime.data_root());
    // Awaited, not blocked on: a child that runs for seconds must not
    // stall the event loop every other page and stream shares.
    match cmd.output().await {
        Ok(o) => {
            let mut text = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !o.status.success() {
                let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                text = if err.is_empty() {
                    text
                } else {
                    format!("{text}\n{err}")
                };
            }
            Ok(CommandOutput {
                ok: o.status.success(),
                text,
            })
        }
        Err(e) => Ok(CommandOutput {
            ok: false,
            text: format!("{} did not start: {e}", args[0]),
        }),
    }
}

/// `doctor_fix`: the binary's safe repairs (0700 roots, 0600 secrets).
pub async fn doctor_fix(runtime: &Runtime) -> Result<CommandOutput, String> {
    run_self(runtime, &["doctor", "--fix"]).await
}

/// `backup`: the binary's own snapshot (no user path input); audited on
/// success.
pub async fn backup(runtime: &Runtime) -> Result<CommandOutput, String> {
    if runtime.config_path().is_none() {
        return Err("no config file — nothing to back up".into());
    }
    let out = run_self(runtime, &["backup"]).await?;
    if out.ok {
        let mut rec = ka_agent_core::AuditRecord::new("operator", "backup.create", "backups", None)
            .with_role(ka_agent_core::ADMIN_ROLE);
        let _ = runtime.store().append_audit(&mut rec);
    }
    Ok(out)
}

/// One recent turn of `/history`.
#[derive(Debug, Clone, Serialize)]
pub struct HistoryTurnView {
    pub id: String,
    pub at: String,
    pub question: String,
    pub answer: String,
}

/// One search hit of `/history`.
#[derive(Debug, Clone, Serialize)]
pub struct HistoryHitView {
    pub turn: String,
    pub role: String,
    pub snippet: String,
}

/// `history`: the recent turns or the search hits.
#[derive(Debug, Clone, Serialize)]
pub struct HistoryView {
    pub query: Option<String>,
    pub recent: Vec<HistoryTurnView>,
    pub hits: Vec<HistoryHitView>,
    pub error: Option<String>,
}

/// `history`: `/history`'s data — recent turns without a query, hits with
/// one.
pub fn history_view(runtime: &Runtime, who: &Principal, query: Option<&str>) -> HistoryView {
    let Some(q) = query.filter(|q| !q.is_empty()) else {
        let now = runtime.now_zoned();
        let recent = runtime
            .recent_turns(10, 0, who)
            .unwrap_or_default()
            .into_iter()
            .rev()
            .map(|(t, answer)| HistoryTurnView {
                id: t.id.to_string(),
                at: jiff::Timestamp::from_millisecond(t.created_ms)
                    .map(|ts| ts.to_zoned(now.time_zone().clone()))
                    .map(|ts| {
                        format!(
                            "{:02}-{:02} {:02}:{:02}",
                            ts.month() as u8,
                            ts.day(),
                            ts.hour(),
                            ts.minute()
                        )
                    })
                    .unwrap_or_default(),
                question: t.inbound_text.clone(),
                answer,
            })
            .collect();
        return HistoryView {
            query: None,
            recent,
            hits: Vec::new(),
            error: None,
        };
    };
    match runtime.history_search(q, 20, who) {
        Ok(hits) => HistoryView {
            query: Some(q.to_string()),
            recent: Vec::new(),
            hits: hits
                .into_iter()
                .map(|h| HistoryHitView {
                    turn: h.turn,
                    role: h.role,
                    snippet: h.snippet,
                })
                .collect(),
            error: None,
        },
        Err(e) => HistoryView {
            query: Some(q.to_string()),
            recent: Vec::new(),
            hits: Vec::new(),
            error: Some(e.to_string()),
        },
    }
}

/// One stored turn, question and answer.
#[derive(Debug, Clone, Serialize)]
pub struct TurnView {
    pub inbound: String,
    pub answer: String,
}

/// `history_show`: one stored turn by id.
pub fn history_show(store: &Store, turn_id: &str) -> Option<TurnView> {
    let turn = store
        .get_turn(&ka_agent_core::TurnId(turn_id.into()))
        .ok()
        .flatten()?;
    let chunks = store.chunks_for_turn(&turn.id).ok().unwrap_or_default();
    Some(TurnView {
        inbound: turn.inbound_text.clone(),
        answer: chunks.iter().map(|c| c.text.as_str()).collect(),
    })
}

/// One audit record.
#[derive(Debug, Clone, Serialize)]
pub struct AuditRowView {
    pub seq: String,
    pub at: String,
    pub actor: String,
    pub username: String,
    pub role: String,
    pub action: String,
    pub subject: String,
}

/// `audit`: the most recent audit records, newest first.
pub fn audit(runtime: &Runtime, store: &Store) -> Vec<AuditRowView> {
    let now = runtime.now_zoned();
    store
        .recent_audit(50)
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            let at = jiff::Timestamp::from_millisecond(r.at_ms)
                .map(|t| t.to_zoned(now.time_zone().clone()))
                .unwrap_or_else(|_| now.clone());
            AuditRowView {
                seq: r.seq.to_string(),
                at: format!(
                    "{:04}-{:02}-{:02} {:02}:{:02}",
                    at.year(),
                    at.month() as u8,
                    at.day(),
                    at.hour(),
                    at.minute()
                ),
                actor: r.actor,
                username: r.username,
                role: r.role,
                action: r.action,
                subject: r.subject,
            }
        })
        .collect()
}

/// One external-write intent.
#[derive(Debug, Clone, Serialize)]
pub struct IntentRowView {
    pub id: String,
    pub tool: String,
    pub status: String,
    pub summary: String,
}

/// `intents`: the most recent external-write intents.
pub fn intents(store: &Store) -> Vec<IntentRowView> {
    store
        .recent_intents(20)
        .unwrap_or_default()
        .into_iter()
        .map(|i| IntentRowView {
            id: i.id,
            tool: i.tool,
            status: format!("{:?}", i.status),
            summary: i.summary.unwrap_or_default(),
        })
        .collect()
}

/// One day · user · model bucket of `/usage`.
#[derive(Debug, Clone, Serialize)]
pub struct UsageRowView {
    pub day: String,
    pub user: String,
    pub model: String,
    pub turns: u64,
    pub tokens: u64,
    pub cost: f64,
}

/// One user's total of `/usage`.
#[derive(Debug, Clone, Serialize)]
pub struct UsageUserView {
    pub user: String,
    pub tokens: u64,
    pub cost: f64,
    pub quota_daily_usd: Option<f64>,
}

/// `usage`: the last 30 days, bucketed by local day, user and model.
#[derive(Debug, Clone, Serialize)]
pub struct UsageView {
    pub rows: Vec<UsageRowView>,
    pub users: Vec<UsageUserView>,
    pub cap_daily_usd: Option<f64>,
    /// Today's local date and spend, for the page's one-line budget note.
    pub today: String,
    pub today_cost: f64,
}

/// `usage`: the `/usage` page's data (and the CSV download's source).
pub fn usage(runtime: &Runtime, store: &Store) -> UsageView {
    let cfg = runtime.config();
    let since = jiff::Timestamp::now()
        .checked_sub(jiff::Span::new().days(30))
        .map(|t| t.as_millisecond())
        .unwrap_or(0);
    let rows = store.usage_rows_with_user(since).unwrap_or_default();
    // Bucket by local day, user and model (a turn lands on the day it
    // started).
    let tz = runtime.now_zoned().time_zone().clone();
    let mut buckets: Vec<UsageRowView> = Vec::new();
    for (at_ms, cost, tokens, model, user) in rows {
        let day = jiff::Timestamp::from_millisecond(at_ms)
            .map(|t| t.to_zoned(tz.clone()).strftime("%Y-%m-%d").to_string())
            .unwrap_or_default();
        let model = model.unwrap_or_else(|| "(not recorded)".into());
        match buckets
            .iter_mut()
            .find(|b| b.day == day && b.user == user && b.model == model)
        {
            Some(b) => {
                b.turns += 1;
                b.tokens += tokens;
                b.cost += cost;
            }
            None => buckets.push(UsageRowView {
                day,
                user,
                model,
                turns: 1,
                tokens,
                cost,
            }),
        }
    }
    buckets.sort_by(|a, b| (&a.day, &a.user, &a.model).cmp(&(&b.day, &b.user, &b.model)));
    let mut users: Vec<UsageUserView> = Vec::new();
    for b in &buckets {
        match users.iter_mut().find(|u| u.user == b.user) {
            Some(u) => {
                u.cost += b.cost;
                u.tokens += b.tokens;
            }
            None => users.push(UsageUserView {
                user: b.user.clone(),
                tokens: b.tokens,
                cost: b.cost,
                quota_daily_usd: store
                    .get_user(&b.user)
                    .ok()
                    .flatten()
                    .and_then(|u| u.quota_daily_usd),
            }),
        }
    }
    users.sort_by(|a, b| b.cost.total_cmp(&a.cost));
    let today = runtime.now_zoned().strftime("%Y-%m-%d").to_string();
    let today_cost = buckets
        .iter()
        .filter(|b| b.day == today)
        .map(|b| b.cost)
        .sum::<f64>();
    UsageView {
        rows: buckets,
        users,
        cap_daily_usd: cfg.budgets.daily_usd,
        today,
        today_cost,
    }
}

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// `usage_csv`: the same buckets as the CSV download.
pub fn usage_csv(view: &UsageView) -> String {
    let mut out = String::from("day,user,model,turns,tokens,cost_usd\n");
    for r in &view.rows {
        out.push_str(&format!(
            "{},{},\"{}\",{},{},{:.6}\n",
            r.day,
            csv_field(&r.user),
            r.model.replace('"', "\"\""),
            r.turns,
            r.tokens,
            r.cost
        ));
    }
    out
}

/// One linked identity.
#[derive(Debug, Clone, Serialize)]
pub struct ContactRowView {
    pub channel: String,
    pub address: String,
    pub role: String,
    pub via: String,
}

/// One stranger who tried.
#[derive(Debug, Clone, Serialize)]
pub struct StrangerView {
    pub channel: String,
    pub address: String,
    pub last: String,
    pub count: i64,
}

/// `contacts`: the linked identities and the recent strangers.
#[derive(Debug, Clone, Serialize)]
pub struct ContactsView {
    pub linked: Vec<ContactRowView>,
    pub strangers: Vec<StrangerView>,
}

/// `contacts`: the `/contacts` page's data.
pub fn contacts(runtime: &Runtime, store: &Store) -> ContactsView {
    let now = runtime.now_zoned();
    ContactsView {
        linked: store
            .list_identities()
            .unwrap_or_default()
            .into_iter()
            .map(|r| ContactRowView {
                channel: r.channel,
                address: r.address,
                role: r.role,
                via: r.via,
            })
            .collect(),
        strangers: crate::pairing::unauthorized_contacts(store, 20)
            .into_iter()
            .map(|c| StrangerView {
                channel: c.channel,
                address: c.address,
                last: ka_agent_core::when::describe(c.last_ms, &now),
                count: c.count,
            })
            .collect(),
    }
}

/// The largest upload accepted from the web chat.
pub const UPLOAD_MAX: usize = 8 * 1024 * 1024;

/// Hex digits from the OS random source (attachment names).
fn random_hex(bytes: usize) -> String {
    use rand_core::RngCore;
    let mut buf = vec![0u8; bytes];
    rand_core::OsRng.fill_bytes(&mut buf);
    let mut out = String::with_capacity(bytes * 2);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// A stored web attachment.
#[derive(Debug, Clone, Serialize)]
pub struct StoredAttachment {
    pub name: String,
    pub size: usize,
}

/// Why an upload was refused.
#[derive(Debug, Clone)]
pub enum AttachmentError {
    Empty,
    TooLarge,
    BadName,
    Io(String),
}

/// A safe file base name: no separators, `[A-Za-z0-9._-]`, 1..=80 chars,
/// not a dot-only name.
pub fn attachment_name(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let mut out = String::new();
    for c in base.chars() {
        out.push(
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            },
        );
    }
    let out = out.trim_matches('.').to_string();
    if out.is_empty() {
        return None;
    }
    Some(out.chars().take(80).collect())
}

/// `web_upload`: store one attachment under the caller's workspace.
pub fn store_attachment(
    runtime: &Runtime,
    who: &Principal,
    raw_name: &str,
    bytes: &[u8],
) -> Result<StoredAttachment, AttachmentError> {
    if bytes.is_empty() {
        return Err(AttachmentError::Empty);
    }
    if bytes.len() > UPLOAD_MAX {
        return Err(AttachmentError::TooLarge);
    }
    let Some(name) = attachment_name(raw_name) else {
        return Err(AttachmentError::BadName);
    };
    let dir = runtime.workspace_for(who).join("attachments");
    std::fs::create_dir_all(&dir).map_err(|e| AttachmentError::Io(format!("attachments: {e}")))?;
    let stored = format!("web-{}-{name}", &random_hex(4)[..8]);
    std::fs::write(dir.join(&stored), bytes)
        .map_err(|e| AttachmentError::Io(format!("write: {e}")))?;
    Ok(StoredAttachment {
        name: stored,
        size: bytes.len(),
    })
}

/// `serve_file`: one attachment of the caller's role, a direct child of its
/// `attachments/` or workspace (canonical checks).
pub fn attachment_path(
    runtime: &Runtime,
    who: &Principal,
    name: &str,
) -> Option<std::path::PathBuf> {
    let ws = runtime.workspace_for(who);
    for dir in [ws.join("attachments"), ws] {
        let Ok(canon_dir) = std::fs::canonicalize(&dir) else {
            continue;
        };
        let Ok(path) = std::fs::canonicalize(canon_dir.join(name)) else {
            continue;
        };
        if path.starts_with(&canon_dir) && path.is_file() {
            return Some(path);
        }
    }
    None
}

/// `notify`: a notice on every surface, no model turn.
pub fn notify(ctx: &OpCtx, text: &str) -> Value {
    if text.trim().is_empty() {
        json!({"error": "notify needs a text"})
    } else {
        ctx.runtime.emit(AgentEvent::Notice {
            text: text.to_string(),
        });
        json!({"ok": true})
    }
}

/// `ask`: a message through the normal ingest path, from the context's
/// source (`cli`, `api`, …) or its `-bg` twin.
pub async fn ask(ctx: &OpCtx, text: &str, background: bool, wait: bool) -> Value {
    if text.trim().is_empty() {
        return json!({"error": "ask needs a text"});
    }
    let source = if background {
        format!("{}-bg", ctx.source)
    } else {
        ctx.source.clone()
    };
    ka_agent_runtime::ask::ask(&ctx.runtime, &ctx.bus, text, &source, wait).await
}

/// `tool_list`: every tool the named user's engine may see.
pub async fn tool_list(ctx: &OpCtx, user: &str) -> Value {
    json!({"ok": true, "tools": tools::list(&tool_ctx_for(ctx, user)).await})
}

/// `tool_call`: run one tool as the named user, under that user's role and
/// grants.
pub async fn tool_call(ctx: &OpCtx, name: &str, args: Value, user: &str) -> Value {
    let (text, is_error) = tools::call(&tool_ctx_for(ctx, user), name, args).await;
    json!({"ok": true, "text": text, "is_error": is_error})
}

/// The tool context for one relayed call: the host's own runtime, store and
/// data root (no second store reader, no env-based data root). The relay
/// pins the acting user (`KA_AGENT_TOOLCTX` env of the worker that spawned
/// it), and the role is re-derived from the user row per call.
fn tool_ctx_for(ctx: &OpCtx, user: &str) -> ToolCtx {
    let mut tool_ctx = ToolCtx {
        runtime: ctx.runtime.clone(),
        store: Arc::clone(&ctx.store),
        paths: Paths::new(ctx.runtime.paths().root().to_path_buf()),
        actor: Principal::operator(),
    };
    if !user.is_empty()
        && let Ok(Some(row)) = ctx.store.get_user(user)
    {
        tool_ctx.actor = Principal::new(&row.username, &row.role);
    }
    tool_ctx
}

/// An operation this transport does not serve, because it lacks what the
/// operation needs: a transport that must not stop its host has no shutdown
/// signal to hand out.
fn not_served(op: &str) -> Value {
    json!({"error": format!("{op} is not served on this transport")})
}

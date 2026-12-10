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
use serde_json::{Value, json};

use crate::commands::{self, Outcome};
use crate::refs;
use crate::tools::{self, ToolCtx};

/// The seq of an envelope meant for one client alone (a router reply, a
/// status answer): it is no bus envelope, so it takes no sequence number.
const CLIENT_SEQ: u64 = 0;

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
    match req.get("op").and_then(|o| o.as_str()).unwrap_or_default() {
        "status" => status(ctx),
        "shutdown" => shutdown(ctx),
        "reload" => reload(ctx, flag("restart_worker")).await,
        "command" => command(ctx, text("text")).await,
        "notify" => notify(ctx, text("text")),
        "ask" => ask(ctx, text("text"), flag("background"), flag("wait")).await,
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

/// A line said on a stream: a router command answers this client, anything
/// else goes to the model as a console message. The envelope for this client
/// alone, when it has one.
pub async fn say(ctx: &OpCtx, text: &str) -> Option<Envelope> {
    match commands::route(&ctx.runtime, CONSOLE, text).await {
        Outcome::Reply(text) => Some(Envelope::new(CLIENT_SEQ, AgentEvent::Reply { text })),
        Outcome::Silent => None,
        Outcome::NotACommand => {
            let expanded = refs::expand_operator(
                &ctx.store,
                &ctx.runtime.workspace_for(&Principal::operator()),
                text,
            )
            .await;
            ctx.runtime
                .handle_message(&expanded, CONSOLE)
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
                })
        }
    }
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

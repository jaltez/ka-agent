//! The admin protocol over the IPC stream: one-shot JSON requests
//! (`status`, `shutdown`, `reload`, `command`) and the long-lived
//! `attach` stream used by `ka-agent chat`.

use std::path::PathBuf;
use std::sync::Arc;

use ka_agent_core::DaemonConfig;
use ka_agent_runtime::event::AgentEvent;
use ka_agent_runtime::{Envelope, EventBus, Runtime};

use super::{IpcRead, IpcStream, IpcWrite};

/// Everything an admin connection needs.
#[derive(Clone)]
pub(crate) struct AdminCtx {
    pub(crate) runtime: Runtime,
    pub(crate) store: Arc<ka_agent_store::Store>,
    pub(crate) bus: Arc<EventBus>,
    pub(crate) shutdown: tokio::sync::watch::Sender<bool>,
    /// The config file the host loaded (re-read by `reload`).
    pub(crate) config: PathBuf,
    /// The instance data root (tool calls build their Paths from it).
    pub(crate) paths_root: PathBuf,
}

/// `ask --wait` (F1): submit, then hold the reply until this request's
/// own turn settles. The bus is subscribed before the submit so no event
/// of the turn is missed; the turn is identified by comparing the stored
/// inbound text (the runtime writes the turn row before it runs). The
/// turn's `TurnFinished` is the next one after its `TurnStarted` (the
/// single-writer rule makes turns strictly sequential).
async fn ask_and_wait(ctx: &AdminCtx, text: &str, source: &str) -> serde_json::Value {
    let queued = ctx
        .runtime
        .status_report_for(&ka_agent_core::Principal::operator())
        .map(|r| r.queue > 0 || r.status != "Idle")
        .unwrap_or(false);
    let mut rx = ctx.bus.subscribe();
    if let Err(e) = ctx.runtime.handle_message(text, source).await {
        return serde_json::json!({"error": e.to_string()});
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(300);
    let mut ours = false;
    let mut submitted = false;
    let mut last_notice: Option<String> = None;
    loop {
        let env = match tokio::time::timeout_at(deadline, rx.recv()).await {
            Err(_) => {
                return serde_json::json!({
                    "error": "timed out after 300s waiting for the turn"
                });
            }
            Ok(Err(_)) => return serde_json::json!({"error": "the event bus closed"}),
            Ok(Ok(env)) => env,
        };
        match &env.ev {
            AgentEvent::Inbound { text: t, .. } if t == text => submitted = true,
            AgentEvent::TurnStarted { turn, .. } if !ours => {
                ours = ctx
                    .store
                    .get_turn(&ka_agent_core::TurnId(turn.clone()))
                    .ok()
                    .flatten()
                    .is_some_and(|t| t.inbound_text == text);
            }
            AgentEvent::TurnFinished {
                stop, text: answer, ..
            } if ours => {
                let failed = stop == "error";
                let mut out = serde_json::json!({
                    "ok": !failed,
                    "queued": queued,
                    "stop": stop,
                    "reply": answer,
                });
                if failed {
                    // The admin client treats any `error` key as a failure:
                    // only include it when the turn actually failed.
                    out["error"] = serde_json::json!("the turn ended in error");
                }
                return out;
            }
            AgentEvent::Error { class, message, .. } if ours => {
                return serde_json::json!({
                    "ok": false,
                    "queued": queued,
                    "error": format!("[{class}] {message}"),
                });
            }
            AgentEvent::Session { status } if ours && status == "Degraded" => {
                return serde_json::json!({
                    "ok": false,
                    "queued": queued,
                    "error": "the worker keeps crashing — /new starts a fresh session",
                });
            }
            // The submit was accepted but refused before any turn started
            // (preflight: no model, missing key): the session goes back to
            // Idle with a Notice that carries the reason. A queued submit
            // never looks like this — the queue keeps the session Running.
            AgentEvent::Notice { text } if submitted && !ours => {
                last_notice = Some(text.clone());
            }
            AgentEvent::Session { status } if submitted && !ours && status == "Idle" => {
                return serde_json::json!({
                    "ok": false,
                    "queued": queued,
                    "error": last_notice.clone().unwrap_or_else(|| {
                        "the turn did not start (the daemon refused the message)".to_string()
                    }),
                });
            }
            _ => {}
        }
    }
}

/// The tool context for one relayed call: the daemon's own runtime, store
/// and paths (no second store reader, no env-based data root).
fn tool_ctx(ctx: &AdminCtx) -> ka_agent_channels::tools::ToolCtx {
    ka_agent_channels::tools::ToolCtx {
        runtime: ctx.runtime.clone(),
        store: Arc::clone(&ctx.store),
        paths: ka_agent_runtime::paths::Paths::new(ctx.paths_root.clone()),
        actor: ka_agent_core::Principal::operator(),
    }
}

/// The tool context for a relayed call: the bridge pins the acting user
/// (`KA_AGENT_TOOLCTX` env of the worker that spawned it), and the role is
/// re-derived from the user row per call.
fn tool_ctx_for(ctx: &AdminCtx, user: &str) -> ka_agent_channels::tools::ToolCtx {
    let mut tool_ctx = tool_ctx(ctx);
    if !user.is_empty()
        && let Ok(Some(row)) = ctx.store.get_user(user)
    {
        tool_ctx.actor = ka_agent_core::Principal::new(&row.username, &row.role);
    }
    tool_ctx
}

/// First request line ceiling: anything bigger is not one of ours, and an
/// unbounded read hands any local peer an unbounded buffer.
const MAX_REQUEST: u64 = 8 * 1024;
/// Per-line ceiling on an attach stream (a pasted message fits).
const MAX_ATTACH_LINE: u64 = 64 * 1024;

/// Lines one attach client may have waiting for it. A client that stops
/// reading fills this, then its forwarder waits instead of queueing, and the
/// bus reports the overflow as `(missed N events)` once the client reads
/// again. Nothing grows in the daemon while a client is silent.
const MAX_ATTACH_QUEUE: usize = 256;

/// Read one `\n`-terminated line of at most `max` bytes. `Ok(None)` on EOF
/// or an over-long line (the caller closes the connection).
async fn read_bounded_line<R>(r: &mut R, max: u64) -> std::io::Result<Option<String>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let mut buf = Vec::new();
    let n = (&mut *r).take(max + 1).read_until(b'\n', &mut buf).await?;
    if n == 0 || (buf.len() as u64) > max || !buf.ends_with(b"\n") {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&buf).trim().to_string()))
}

pub(crate) async fn serve_admin(stream: IpcStream, ctx: AdminCtx) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let peer_ok = stream.peer_ok();
    let (r, mut w) = stream.split();
    let mut reader = tokio::io::BufReader::new(r);
    let Some(line) = read_bounded_line(&mut reader, MAX_REQUEST).await? else {
        return Ok(());
    };
    if line.is_empty() {
        return Ok(());
    }
    let reply: serde_json::Value = if !peer_ok {
        serde_json::json!({"error": "forbidden"})
    } else {
        let req = serde_json::from_str::<serde_json::Value>(&line).ok();
        let op = req
            .as_ref()
            .and_then(|r| r.get("op"))
            .and_then(|o| o.as_str())
            .map(str::to_string);
        match (req, op.as_deref()) {
            (Some(_), Some("status")) => match ctx
                .runtime
                .status_report_for(&ka_agent_core::Principal::operator())
            {
                Ok(report) => serde_json::json!({"ok": true, "report": report}),
                Err(e) => serde_json::json!({"error": e.to_string()}),
            },
            // Graceful stop (CLI-only policy, §5): the process exits 0 and
            // the service manager brings it back — this is what
            // `ka-agent restart` drives.
            (Some(_), Some("shutdown")) => {
                let _ = ctx.shutdown.send(true);
                serde_json::json!({"ok": true, "shutting_down": true})
            }
            (Some(req), Some("reload")) => {
                let restart_worker = req
                    .get("restart_worker")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                match DaemonConfig::load(&ctx.config) {
                    Ok(cfg) => {
                        let report = ctx.runtime.reload_config(cfg, restart_worker).await;
                        serde_json::json!({"ok": true, "report": report})
                    }
                    Err(e) => serde_json::json!({"error": e.to_string()}),
                }
            }
            // One router command (`ka-agent approvals` and friends): the
            // same handling as typing it in the chat, reply returned.
            (Some(req), Some("command")) => {
                let text = req.get("text").and_then(|t| t.as_str()).unwrap_or("");
                match ka_agent_channels::commands::route(&ctx.runtime, "cli", text).await {
                    ka_agent_channels::commands::Outcome::Reply(reply) => {
                        serde_json::json!({"ok": true, "reply": reply})
                    }
                    ka_agent_channels::commands::Outcome::Silent => {
                        serde_json::json!({"ok": true, "reply": ""})
                    }
                    ka_agent_channels::commands::Outcome::NotACommand => {
                        serde_json::json!({"error": "not a command"})
                    }
                }
            }
            // Local triggers (plan 2.7): a notice without a model, or a
            // message through the normal ingest path.
            (Some(req), Some("notify")) => {
                let text = req.get("text").and_then(|t| t.as_str()).unwrap_or("");
                if text.trim().is_empty() {
                    serde_json::json!({"error": "notify needs a text"})
                } else {
                    ctx.runtime.emit(ka_agent_runtime::AgentEvent::Notice {
                        text: text.to_string(),
                    });
                    serde_json::json!({"ok": true})
                }
            }
            (Some(req), Some("ask")) => {
                let text = req.get("text").and_then(|t| t.as_str()).unwrap_or("");
                let background = req
                    .get("background")
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false);
                let wait = req.get("wait").and_then(|w| w.as_bool()).unwrap_or(false);
                if text.trim().is_empty() {
                    serde_json::json!({"error": "ask needs a text"})
                } else {
                    let source = if background { "cli-bg" } else { "cli" };
                    if wait {
                        ask_and_wait(&ctx, text, source).await
                    } else {
                        match ctx.runtime.handle_message(text, source).await {
                            Ok(()) => {
                                let queued = ctx
                                    .runtime
                                    .status_report_for(&ka_agent_core::Principal::operator())
                                    .map(|r| r.queue > 0)
                                    .unwrap_or(false);
                                serde_json::json!({"ok": true, "queued": queued})
                            }
                            Err(e) => serde_json::json!({"error": e.to_string()}),
                        }
                    }
                }
            }
            // The `__mcp` relay: list the daemon's tools, or run one.
            (Some(req), Some("tool_list")) => {
                let user = req.get("user").and_then(|v| v.as_str()).unwrap_or("");
                let tool_ctx = tool_ctx_for(&ctx, user);
                let tools = ka_agent_channels::tools::list(&tool_ctx).await;
                serde_json::json!({"ok": true, "tools": tools})
            }
            (Some(req), Some("tool_call")) => {
                let name = req.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = req.get("args").cloned().unwrap_or(serde_json::Value::Null);
                let user = req.get("user").and_then(|v| v.as_str()).unwrap_or("");
                let tool_ctx = tool_ctx_for(&ctx, user);
                let (text, is_error) = ka_agent_channels::tools::call(&tool_ctx, name, args).await;
                serde_json::json!({"ok": true, "text": text, "is_error": is_error})
            }
            (Some(req), Some("attach")) => {
                let since = req.get("since").and_then(|v| v.as_u64()).unwrap_or(0);
                return serve_attach(reader, w, ctx, since).await;
            }
            (Some(_), _) => serde_json::json!({"error": "unknown op"}),
            (None, _) => serde_json::json!({"error": "bad json"}),
        }
    };
    w.write_all(format!("{reply}\n").as_bytes()).await?;
    w.flush().await
}

/// `{"op":"attach","since":N}`: a live terminal on the host's session. The
/// server sends `hello`, then (when `since` names the last seq the client
/// saw) the replayed gap, then every live envelope — one JSON line each,
/// `seq` included. The client sends `say` lines that go through the shared
/// command router exactly like a channel message. A client that stops
/// reading is lagged, not buffered: it gets `(missed N events)` when it
/// reads again (`MAX_ATTACH_QUEUE`).
async fn serve_attach(
    mut reader: tokio::io::BufReader<IpcRead>,
    mut w: IpcWrite,
    ctx: AdminCtx,
    since: u64,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    use tokio::sync::broadcast::error::RecvError;
    // Subscribe (plus the replay snapshot) before the hello so nothing
    // between the two is lost; `since` 0 is live only.
    let (mut sub, replay) = if since > 0 {
        ctx.bus.subscribe_since(since)
    } else {
        (ctx.bus.subscribe(), Vec::new())
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(MAX_ATTACH_QUEUE);
    let writer = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            if w.write_all(line.as_bytes()).await.is_err() || w.flush().await.is_err() {
                break;
            }
        }
    });
    /// Queue one envelope for the writer; `false` once the writer is gone.
    async fn send(tx: &tokio::sync::mpsc::Sender<String>, ev: &Envelope) -> bool {
        match serde_json::to_string(ev) {
            Ok(json) => tx.send(format!("{json}\n")).await.is_ok(),
            Err(_) => true,
        }
    }
    match ctx
        .runtime
        .status_report_for(&ka_agent_core::Principal::operator())
    {
        Ok(report) => {
            send(
                &tx,
                &Envelope::new(
                    0,
                    AgentEvent::Hello {
                        report: Box::new(report),
                    },
                ),
            )
            .await;
        }
        Err(e) => {
            send(
                &tx,
                &Envelope::new(
                    0,
                    AgentEvent::Error {
                        class: "internal".into(),
                        message: format!("status: {e}"),
                        retryable: false,
                    },
                ),
            )
            .await;
        }
    }
    // Events that raced the snapshot ride both the replay and the live
    // stream; remember the last replayed seq and skip it live.
    let mut last_sent = replay.last().map_or(0, |env| env.seq);
    for env in replay {
        if !send(&tx, &env).await {
            break;
        }
    }
    let fwd_tx = tx.clone();
    let forwarder = tokio::spawn(async move {
        loop {
            let ev = match sub.recv().await {
                Ok(ev) if ev.seq > last_sent => {
                    last_sent = ev.seq;
                    ev
                }
                Ok(_) => continue,
                Err(RecvError::Lagged(n)) => std::sync::Arc::new(Envelope::new(
                    0,
                    AgentEvent::Notice {
                        text: format!("(missed {n} events)"),
                    },
                )),
                Err(RecvError::Closed) => break,
            };
            if !send(&fwd_tx, &ev).await {
                break;
            }
        }
    });
    loop {
        let line = match read_bounded_line(&mut reader, MAX_ATTACH_LINE).await {
            Ok(Some(l)) => l,
            Ok(None) | Err(_) => break,
        };
        let Ok(req) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        // `status` answers this client with a fresh `hello`, ordered after
        // everything it said before (a piped chat waits for idle with it).
        if req.get("op").and_then(|o| o.as_str()) == Some("status") {
            if let Ok(report) = ctx
                .runtime
                .status_report_for(&ka_agent_core::Principal::operator())
            {
                send(
                    &tx,
                    &Envelope::new(
                        0,
                        AgentEvent::Hello {
                            report: Box::new(report),
                        },
                    ),
                )
                .await;
            }
            continue;
        }
        let Some(text) = Some(req)
            .filter(|v| v.get("op").and_then(|o| o.as_str()) == Some("say"))
            .and_then(|v| v.get("text").and_then(|t| t.as_str()).map(str::to_string))
        else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        match ka_agent_channels::commands::route(&ctx.runtime, "console", text).await {
            ka_agent_channels::commands::Outcome::Reply(r) => {
                send(&tx, &Envelope::new(0, AgentEvent::Reply { text: r })).await;
            }
            ka_agent_channels::commands::Outcome::Silent => {}
            ka_agent_channels::commands::Outcome::NotACommand => {
                let expanded = ka_agent_channels::refs::expand_operator(
                    &ctx.store,
                    &ctx.runtime
                        .workspace_for(&ka_agent_core::Principal::operator()),
                    text,
                )
                .await;
                if let Err(e) = ctx.runtime.handle_message(&expanded, "console").await {
                    send(
                        &tx,
                        &Envelope::new(
                            0,
                            AgentEvent::Error {
                                class: "internal".into(),
                                message: e.to_string(),
                                retryable: false,
                            },
                        ),
                    )
                    .await;
                }
            }
        }
    }
    forwarder.abort();
    drop(tx);
    let _ = writer.await;
    Ok(())
}

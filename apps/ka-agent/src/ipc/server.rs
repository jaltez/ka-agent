//! The admin protocol over the IPC stream: one-shot JSON requests, run by
//! `ka_agent_channels::ops`, and the long-lived `attach` stream used by
//! `ka-agent chat`.

use ka_agent_channels::ops::{self, OpCtx};
use ka_agent_runtime::Envelope;
use ka_agent_runtime::event::AgentEvent;

use super::{IpcRead, IpcStream, IpcWrite};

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

pub(crate) async fn serve_admin(stream: IpcStream, ctx: OpCtx) -> std::io::Result<()> {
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
    let req = serde_json::from_str::<serde_json::Value>(&line).ok();
    // `attach` is the one request that stays open: a stream, not a reply.
    let attach_since = req
        .as_ref()
        .filter(|req| req["op"] == "attach")
        .map(|req| req.get("since").and_then(|v| v.as_u64()).unwrap_or(0));
    let reply = if !peer_ok {
        serde_json::json!({"error": "forbidden"})
    } else if let Some(since) = attach_since {
        return serve_attach(reader, w, ctx, since).await;
    } else {
        match &req {
            Some(req) => ops::run(&ctx, req).await,
            None => serde_json::json!({"error": "bad json"}),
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
    ctx: OpCtx,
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

    /// Greet this client: the status report as `hello`, or the reason it
    /// could not be had.
    async fn greet(tx: &tokio::sync::mpsc::Sender<String>, ctx: &OpCtx) {
        let env = ops::hello(ctx).unwrap_or_else(|message| {
            Envelope::new(
                0,
                AgentEvent::Error {
                    class: "internal".into(),
                    message,
                    retryable: false,
                },
            )
        });
        send(tx, &env).await;
    }
    greet(&tx, &ctx).await;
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
            greet(&tx, &ctx).await;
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
        if let Some(reply) = ops::say(&ctx, text).await {
            send(&tx, &reply).await;
        }
    }
    forwarder.abort();
    drop(tx);
    let _ = writer.await;
    Ok(())
}

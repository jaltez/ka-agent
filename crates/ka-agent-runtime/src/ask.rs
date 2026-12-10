//! `ask` — one message handed to the operator's live session by a script
//! (`ka-agent ask`, `POST /api/ask`), with or without waiting for its
//! reply. The admin socket and the web API both answer from here, so the
//! same turn yields the same report everywhere.

use std::time::Duration;

use ka_agent_core::{Principal, TurnId, TurnStatus};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::TryRecvError;

use crate::Runtime;
use crate::bus::EventBus;
use crate::event::{AgentEvent, Envelope};

/// How long a waiting ask holds its reply before reporting the turn as
/// still running. The turn itself is never cancelled.
pub const WAIT_CAP_SECS: u64 = 300;

/// The operator's session after an ask. `Ok(queued)` while it still holds
/// the message — a turn is live, or the queue has it (`queued` says which)
/// — `Err(())` once nothing of it is left there: refused before any turn
/// (no model, a missing key, a paused or degraded session), or its turn
/// ended without the event being seen (a worker crash). The event bus is
/// shared by every user, so another user's events say nothing about this
/// message; only the operator's own session state does.
fn held_by_session(runtime: &Runtime) -> Result<bool, ()> {
    let Ok(report) = runtime.status_report_for(&Principal::operator()) else {
        return Ok(false);
    };
    let live = matches!(
        report.status.as_str(),
        "Running" | "AwaitingApproval" | "Stopping"
    );
    if live || report.queue > 0 {
        Ok(report.queue > 0)
    } else {
        Err(())
    }
}

/// Whether a bus envelope was posted to this caller: unstamped, or stamped
/// with its own source. Another user's notices are not its business.
fn posted_to(env: &Envelope, source: &str) -> bool {
    env.source.as_deref().is_none_or(|s| s == source)
}

/// A failed or refused ask's report. `error` always names what happened:
/// the reason the runtime posted, else what the state itself says.
fn not_ok(ahead: bool, stop: Option<&str>, error: String) -> Value {
    match stop {
        Some(stop) => json!({ "ok": false, "queued": ahead, "stop": stop, "error": error }),
        None => json!({ "ok": false, "queued": ahead, "error": error }),
    }
}

/// The turn's own verdict, read from the store once it is over — for a
/// turn whose finish the caller did not see on the bus (a crash closes the
/// worker before any `turn_finished`; a lagging stream skips events).
/// `None` while the turn is still open.
fn turn_verdict(runtime: &Runtime, turn: &TurnId, ahead: bool) -> Option<Value> {
    let t = runtime.turn_row(turn)?;
    if !t.status.is_terminal() {
        return None;
    }
    let reply = runtime.full_turn_text(turn).unwrap_or_default();
    let mut out = match t.status {
        TurnStatus::Done => json!({
            "ok": true,
            "queued": ahead,
            "stop": t.stop.clone().unwrap_or_else(|| "done".to_string()),
            "reply": reply,
        }),
        TurnStatus::Aborted => not_ok(
            ahead,
            Some("aborted"),
            "the turn was stopped before it finished".into(),
        ),
        TurnStatus::Error => not_ok(
            ahead,
            Some("error"),
            "the turn ended in error — /retry re-sends it".into(),
        ),
        _ => not_ok(
            ahead,
            Some("interrupted"),
            "the worker closed before the turn finished — /retry re-sends it".into(),
        ),
    };
    if reply.is_empty()
        && let Some(object) = out.as_object_mut()
    {
        object.remove("reply");
    }
    Some(out)
}

/// The session no longer holds the message. A turn that had started
/// reports its own outcome; one that never started was refused, and the
/// runtime's latest notice says why.
fn left_the_session(
    runtime: &Runtime,
    turn: Option<&TurnId>,
    ahead: bool,
    last_notice: Option<String>,
) -> Value {
    if let Some(turn) = turn {
        if let Some(verdict) = turn_verdict(runtime, turn, ahead) {
            return verdict;
        }
        return not_ok(
            ahead,
            Some("interrupted"),
            "the worker closed before the turn finished — /retry re-sends it".into(),
        );
    }
    not_ok(
        ahead,
        None,
        last_notice.unwrap_or_else(|| "the daemon refused the message".to_string()),
    )
}

/// Submit `text` to the operator's session as `source` (`cli`, `api`, or
/// a `-bg` variant) and report what became of it.
///
/// Without `wait`: `{"ok": true, "queued"}` once the session took it (a
/// turn is live, or the queue holds it), or `ok: false` with the reason it
/// was refused.
///
/// With `wait`: held until the turn settles. `reply` is its whole answer
/// (not the 4 KiB an event carries); `stop` is `done`, `length`, `error`,
/// `aborted` or `interrupted`, and `timeout` when the turn is still
/// running at [`WAIT_CAP_SECS`] — it keeps running either way. Anything
/// but a settled answer is `ok: false` with an `error` naming what
/// happened; the caller prints that.
pub async fn ask(runtime: &Runtime, bus: &EventBus, text: &str, source: &str, wait: bool) -> Value {
    let ahead = runtime
        .status_report_for(&Principal::operator())
        .is_ok_and(|r| r.queue > 0 || r.status != "Idle");
    // Subscribed before the submit: no event of the turn is missed.
    let mut rx = bus.subscribe();
    if let Err(e) = runtime.handle_message(text, source).await {
        return json!({ "error": e.to_string() });
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(WAIT_CAP_SECS);
    // The turn answering this message, once it started.
    let mut turn: Option<TurnId> = None;
    let mut last_notice: Option<String> = None;
    // Everything the submit already put on the bus is read before the
    // session's state is judged: a fast turn may be over by now.
    let mut buffered_only = true;
    loop {
        let env = if buffered_only {
            match rx.try_recv() {
                Ok(env) => Some(env),
                Err(TryRecvError::Empty | TryRecvError::Lagged(_)) => None,
                Err(TryRecvError::Closed) => {
                    return json!({ "error": "the event bus closed" });
                }
            }
        } else {
            None
        };
        let env = match env {
            Some(env) => env,
            None => {
                buffered_only = false;
                match held_by_session(runtime) {
                    // Live with nothing queued: the message was submitted
                    // at once, or steered into the reply that was already
                    // running — either way this turn answers it.
                    Ok(false) if turn.is_none() => {
                        turn = runtime.live_turn_for(&Principal::operator());
                    }
                    Ok(_) => {}
                    Err(()) => return left_the_session(runtime, turn.as_ref(), ahead, last_notice),
                }
                if !wait {
                    return json!({ "ok": true, "queued": ahead });
                }
                match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Err(_) => {
                        return not_ok(
                            ahead,
                            Some("timeout"),
                            format!(
                                "still running after {} min — the turn keeps running in the \
                                 daemon; its reply lands in your chat and in /history",
                                WAIT_CAP_SECS / 60
                            ),
                        );
                    }
                    // Events skipped: the turn's own record decides.
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                        buffered_only = true;
                        continue;
                    }
                    Ok(Err(_)) => {
                        return left_the_session(runtime, turn.as_ref(), ahead, last_notice);
                    }
                    Ok(Ok(env)) => env,
                }
            }
        };
        match &env.ev {
            AgentEvent::TurnStarted {
                turn: started,
                source: by,
                ..
            } if turn.is_none() && by == source => {
                // A queued message names its turn by its stored text (a
                // private conversation stores none: there the source and
                // the single writer are the whole identification).
                let id = TurnId(started.clone());
                let mine = runtime.session_private_for(&Principal::operator())
                    || runtime
                        .turn_row(&id)
                        .is_some_and(|t| t.inbound_text == text);
                if mine {
                    turn = Some(id);
                }
            }
            AgentEvent::TurnFinished {
                stop, text: answer, ..
            } if turn.is_some() => {
                // The whole answer: the finish wrote every chunk to the
                // outbox before posting this event. A private conversation
                // keeps none, so the event's own text stands.
                let reply = turn
                    .as_ref()
                    .and_then(|id| runtime.full_turn_text(id))
                    .or_else(|| (!answer.trim().is_empty()).then(|| answer.clone()));
                let settled = matches!(stop.as_str(), "done" | "length");
                let mut out = json!({
                    "ok": settled,
                    "queued": ahead,
                    "stop": stop,
                });
                if let Some(reply) = reply {
                    out["reply"] = json!(reply);
                }
                if !settled {
                    out["error"] = json!(if stop == "aborted" {
                        "the turn was stopped before it finished".to_string()
                    } else {
                        format!("the turn ended early ({stop}) — /retry re-sends it")
                    });
                }
                return out;
            }
            AgentEvent::Error { class, message, .. } if turn.is_some() => {
                // The admin client treats any `error` key as a failure:
                // this one is the engine's own report on our turn.
                return json!({
                    "ok": false,
                    "queued": ahead,
                    "error": format!("[{class}] {message}"),
                });
            }
            AgentEvent::Session { .. } => {
                // A session moved — this one's or another user's. Only
                // the operator's own state decides whether this message is
                // still waiting; otherwise it was refused, or its turn is
                // over.
                if held_by_session(runtime).is_err() {
                    return left_the_session(runtime, turn.as_ref(), ahead, last_notice);
                }
            }
            AgentEvent::Notice { text } if posted_to(&env, source) => {
                last_notice = Some(text.clone());
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn a_failed_report_names_the_stop_when_there_is_one() {
        let refused = not_ok(false, None, "no model configured".into());
        assert_eq!(refused["ok"], serde_json::Value::Bool(false));
        assert_eq!(refused["error"], "no model configured");
        assert!(refused.get("stop").is_none());
        let stopped = not_ok(true, Some("aborted"), "the turn was stopped".into());
        assert_eq!(stopped["stop"], "aborted");
        assert_eq!(stopped["queued"], serde_json::Value::Bool(true));
    }

    #[test]
    fn another_callers_notice_is_not_this_ones() {
        let env = |source: Option<&str>| {
            Envelope::from(0, AgentEvent::Notice { text: "x".into() }, source)
        };
        assert!(posted_to(&env(None), "cli"));
        assert!(posted_to(&env(Some("cli")), "cli"));
        assert!(!posted_to(&env(Some("telegram:42")), "cli"));
    }
}

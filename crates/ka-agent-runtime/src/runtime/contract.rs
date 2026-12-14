//! Task contracts on the live worker. A cron fires into its user's own
//! session, on the worker that also serves the conversation, so its
//! contract cannot be bound at open the way a trigger fire's is
//! (`[spec] contract`, on a worker of its own). Instead every turn start
//! reconciles the engine's contract with the turn's own: the one the turn
//! needs is loaded, anything else lifted.
//!
//! The engine answers a contract command with a note and an `idle`, and
//! the event pump hands that note to whoever is waiting for it
//! ([`settle`]). The prompt goes out only once the answer came back: a
//! contracted turn never runs on a contract that failed, and no turn runs
//! on the one an earlier turn left behind. Both halves of that rest on
//! how ka treats a command it does not expect: it drops one that lands
//! while a turn is still running — so a contract command waits for the
//! engine's own `idle` — and a submit waits for the answer instead of
//! trusting the order of two commands. The queue drain runs on the event
//! pump, which cannot wait for an event it has yet to deliver: it parks,
//! and the answer resumes it.

use std::sync::Arc;
use std::time::Duration;

use ka_agent_core::{Principal, QueueId, TaskContract};

use super::*;

/// How long the engine has to take a contract command and answer it.
const ACK_TIMEOUT: Duration = Duration::from_secs(30);

/// The engine's two answers to `contract off`.
const OFF: [&str; 2] = ["contract · off", "contract · already off"];

/// The engine's answer to a contract command, read off its note.
enum Answer {
    Loaded,
    Cleared,
    Failed(String),
}

fn answer_of(note: &str) -> Option<Answer> {
    let note = note.trim();
    if note.starts_with("contract error") {
        Some(Answer::Failed(note.to_string()))
    } else if OFF.contains(&note) {
        Some(Answer::Cleared)
    } else if note.starts_with("contract · ") {
        Some(Answer::Loaded)
    } else {
        None
    }
}

/// Who a contract command's answer goes back to.
pub(super) enum Waiter {
    /// A submit outside the event pump, waiting before it sends its
    /// prompt.
    Turn(tokio::sync::oneshot::Sender<Result<(), String>>),
    /// The queue drain on the event pump: its queued message is `item`.
    Drain { item: QueueId },
}

/// What a contract answer means for the event pump.
pub(super) enum Outcome {
    /// A submit outside the pump was waiting: it has its answer.
    Answered,
    /// The queue drain was parked on this command: it goes on now.
    Resumed,
    /// The engine refused: the queued message `item` must not run.
    Refused { item: QueueId, why: String },
}

/// Hand a contract command's answer to whoever is waiting for it. `None`
/// when the note was not such an answer: those reach the surface — the
/// runtime announces a contract itself, in its own words ([`announce`]).
pub(super) fn settle(st: &UserHandle, note: &str) -> Option<Outcome> {
    let answer = answer_of(note)?;
    let mut g = st.lock();
    let live = g.live.as_mut()?;
    let (wanted, waiter) = live.contract_load.take()?;
    let confirmed = match answer {
        Answer::Failed(why) => Err(why),
        Answer::Loaded if wanted.is_some() => {
            live.contract = wanted;
            Ok(())
        }
        Answer::Cleared if wanted.is_none() => {
            live.contract = None;
            Ok(())
        }
        Answer::Loaded | Answer::Cleared => {
            Err("the engine's answer did not match the command".into())
        }
    };
    Some(match (waiter, confirmed) {
        (Waiter::Turn(waiter), confirmed) => {
            let _ = waiter.send(confirmed);
            Outcome::Answered
        }
        (Waiter::Drain { .. }, Ok(())) => Outcome::Resumed,
        (Waiter::Drain { item }, Err(why)) => Outcome::Refused { item, why },
    })
}

/// Write `contract` where the engine reads it and return its path: one
/// file per distinct contract, replaced atomically, under the data root —
/// never in the workspace, where the contracted turn's own tools could
/// edit it.
pub(super) fn write(paths: &Paths, contract: &TaskContract) -> Result<std::path::PathBuf, String> {
    use sha2::{Digest, Sha256};

    let text = ka_agent_port::engine_layer::contract_toml(contract)?;
    let digest = Sha256::digest(text.as_bytes());
    let name = format!(
        "{:016x}.toml",
        u64::from_be_bytes(digest[..8].try_into().unwrap_or([0; 8]))
    );
    let dir = paths.contracts();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(&name);
    let staging = dir.join(format!("{name}.{}.tmp", std::process::id()));
    std::fs::write(&staging, &text).map_err(|e| format!("{}: {e}", staging.display()))?;
    if let Err(e) = std::fs::rename(&staging, &path) {
        let _ = std::fs::remove_file(&staging);
        return Err(format!("{}: {e}", path.display()));
    }
    Ok(path)
}

/// What [`begin`] did about the engine's contract.
pub(super) enum Step {
    /// The engine already runs under `want` (or under none, for `None`).
    Ready,
    /// A command went out; the engine's answer goes to the waiter.
    Sent,
    /// Another contract command is already waiting for the engine's
    /// answer: nothing was sent. That answer's settling looks at the
    /// queue again ([`resume`]).
    Parked,
}

/// Bring the engine's contract to `want`, as far as one command goes.
/// What can fail without the engine fails here first. An error means the
/// turn must not be submitted.
pub(super) async fn begin(
    sh: &Shared,
    st: &UserHandle,
    port: &Arc<PortSession>,
    want: Option<&TaskContract>,
    waiter: Waiter,
) -> Result<Step, Error> {
    {
        let g = st.lock();
        let Some(state) = g.live.as_ref() else {
            return Err(Error::Refused("no live worker".into()));
        };
        if state.contract.as_ref() == want {
            return Ok(Step::Ready);
        }
        if state.contract_load.is_some() {
            return Ok(Step::Parked);
        }
    }
    let file = match want {
        Some(contract) => {
            contract
                .validate()
                .map_err(|e| Error::Refused(format!("invalid: {e}")))?;
            Some(write(&sh.paths, contract).map_err(Error::Refused)?)
        }
        None => None,
    };
    if let Waiter::Turn(_) = waiter {
        // The engine's own word that it is idle: it drops a command that
        // lands while a turn is still finishing, and the previous turn's
        // `idle` can be a moment behind its `turn_finished`.
        let deadline = tokio::time::Instant::now() + ACK_TIMEOUT;
        while !st.lock().live.as_ref().is_some_and(|l| l.engine_idle) {
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::Refused("the engine is still busy".into()));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    st.lock()
        .live
        .as_mut()
        .ok_or_else(|| Error::Refused("no live worker".into()))?
        .contract_load = Some((want.cloned(), waiter));
    let sent = match &file {
        Some(path) => port.load_contract(path.clone()).await,
        None => port.clear_contract().await,
    };
    if let Err(e) = sent {
        if let Some(live) = st.lock().live.as_mut() {
            live.contract_load = None;
        }
        return Err(e.into());
    }
    Ok(Step::Sent)
}

/// Bring the engine's contract to `want` before a turn runs under it, and
/// return once the engine confirmed it. `Ok(true)` = a contract was
/// loaded now; `Ok(false)` = it was already the active one, or `want` was
/// `None` and none was.
pub(super) async fn align(
    sh: &Shared,
    st: &UserHandle,
    port: &Arc<PortSession>,
    want: Option<&TaskContract>,
) -> Result<bool, Error> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    match begin(sh, st, port, want, Waiter::Turn(tx)).await? {
        Step::Ready => Ok(false),
        Step::Parked => Err(Error::Refused(
            "another contract command is still waiting for the engine".into(),
        )),
        Step::Sent => match tokio::time::timeout(ACK_TIMEOUT, rx).await {
            Ok(Ok(Ok(()))) => Ok(want.is_some()),
            Ok(Ok(Err(why))) => Err(Error::Refused(format!("the engine refused it: {why}"))),
            // The worker died while the command was out: its state went with it.
            Ok(Err(_)) => Err(Error::Refused(
                "the worker closed before confirming it".into(),
            )),
            Err(_) => Err(Error::Refused("the engine did not confirm it".into())),
        },
    }
}

/// Say, where the turn answers, what it runs under — one line, so a
/// `CONTRACT — …` card that follows has its context.
pub(super) fn announce(sh: &Arc<Shared>, stamp: Option<&str>, contract: &TaskContract) {
    sh.emit_from(
        AgentEvent::Notice {
            text: format!("contract · {}", contract.summary()),
        },
        stamp,
    );
}

/// A turn that must not be submitted because its contract could not be
/// set: recorded as interrupted and reported where it would have
/// answered. Returns the error to fail the submit with.
pub(super) async fn refused(
    sh: &Arc<Shared>,
    who: &Principal,
    stamp: Option<&str>,
    turn: &mut Turn,
    scheduled: bool,
    why: Error,
) -> Error {
    sh.emit_from(
        AgentEvent::Error {
            class: "contract".into(),
            retryable: false,
            message: format!("the turn did not run — its task contract: {why}"),
        },
        stamp,
    );
    turn.transition(TurnStatus::Interrupted)
        .map_err(|t| illegal_turn(turn.status, t))
        .ok();
    sh.store.update_turn(turn).ok();
    if scheduled
        && let Err(e) = (Runtime { sh: Arc::clone(sh) }).refresh_compiled_memory_for(&who.username)
    {
        sh.emit(AgentEvent::Error {
            class: "internal".into(),
            retryable: retryable_class("internal"),
            message: format!("memory restore: {e}"),
        });
    }
    why
}

/// A queued message the engine would not take under its contract: it
/// leaves the queue, so nothing behind it waits on it, and the reason is
/// said where its answer would have gone.
pub(super) fn dropped(sh: &Arc<Shared>, item: &QueueId, why: &str) {
    sh.emit(AgentEvent::Error {
        class: "contract".into(),
        retryable: false,
        message: format!("a queued message was dropped — its task contract: {why}"),
    });
    if let Err(e) = sh.store.queue_remove(item) {
        sh.emit(AgentEvent::Error {
            class: "internal".into(),
            retryable: retryable_class("internal"),
            message: format!("queue remove {}: {e}", item.as_str()),
        });
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn the_engine_s_answers_are_told_apart() {
        assert!(matches!(
            answer_of("contract · changelog only (/d/c.toml)\n  allowed_paths: a"),
            Some(Answer::Loaded)
        ));
        assert!(matches!(answer_of("contract · off"), Some(Answer::Cleared)));
        assert!(matches!(
            answer_of(" contract · already off "),
            Some(Answer::Cleared)
        ));
        assert!(matches!(
            answer_of("contract error (/d/c.toml): /d/c.toml: unknown field `verify`"),
            Some(Answer::Failed(_))
        ));
        // Every other engine note is somebody's to read.
        assert!(answer_of("[verify] `true` passed").is_none());
        assert!(answer_of("contractor · not a contract note").is_none());
    }

    #[test]
    fn a_contract_is_one_file_per_distinct_contract() {
        let root = std::env::temp_dir().join(format!("ka-contract-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let paths = Paths::new(root.clone());
        let a = TaskContract::new("a", &["a.rs".to_string()], &[], &[]).unwrap();
        let b = TaskContract::new("b", &["b.rs".to_string()], &[], &[]).unwrap();
        let pa = write(&paths, &a).unwrap();
        let again = write(&paths, &a).unwrap();
        let pb = write(&paths, &b).unwrap();
        assert_eq!(pa, again, "the same contract keeps its file");
        assert_ne!(pa, pb);
        assert_eq!(pa.parent(), Some(root.join("contracts").as_path()));
        let text = std::fs::read_to_string(&pa).unwrap();
        let back = ka_agent_port::engine_layer::contract_toml(&a).unwrap();
        assert_eq!(text, back);
        let _ = std::fs::remove_dir_all(&root);
    }
}

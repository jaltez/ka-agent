//! Automatic dream passes (`[memory.dream] auto`): what the maintenance
//! tick does with the `/memory dream` rule when nobody runs the command.
//!
//! One tick reads every user with conversational state, least recently
//! active first, and gives the first whose newest session is dream-eligible
//! ([`super::dream::dream_skip`]) one spawned pass — the command's own
//! pass, kept behind the B15c gates because nobody asked for it. At most
//! one runs per daemon at a time; the others wait for a later tick.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use ka_agent_core::audit::actions as audit_actions;
use ka_agent_core::{AuditRecord, BudgetVerdict, DaemonConfig, Principal, Session, now_ms};

use super::dream::{DreamTrigger, dream_config_off};
use super::*;

/// A `rate_limit` turn this recent keeps the extraction slot closed — the
/// `memory_propose` cooldown (B15c).
const RATE_LIMIT_COOLDOWN_MS: i64 = 30 * 60 * 1000;

/// When this daemon's automatic pass started (ms); 0 = none running. One
/// per process: a tick never starts a second pass while one runs, so a
/// session is never dreamed twice at once.
static AUTO_DREAM_STARTED_MS: AtomicI64 = AtomicI64::new(0);

/// Longer than any pass can take: its child is killed at `timeout_secs`
/// (at most 600 s) and staging is store I/O. A claim older than this
/// belongs to a task that never finished (the runtime is aborted on
/// shutdown and a drop never runs) and is free again.
const AUTO_DREAM_STALE_MS: i64 = 15 * 60 * 1000;

/// How long a session whose automatic pass failed waits for another one.
/// Without it a failure that repeats (a missing provider key, a model
/// error) would write a failed run row and an audit row every tick.
const AUTO_DREAM_RETRY_MS: i64 = 30 * 60 * 1000;

/// The meta key holding when the last automatic pass on `session` failed
/// (ms since the epoch; absent or `0` = never).
fn failed_key(username: &str, session: &Session) -> String {
    format!("memory.dream.failed.{username}.{}", session.id.as_str())
}

/// The daemon's one automatic-pass slot, released on drop.
struct AutoDreamClaim(i64);

impl AutoDreamClaim {
    /// Take the slot for a pass starting at `now_ms`, or `None` while one
    /// runs. The claim remembers its own start, so it releases only itself.
    fn claim(now_ms: i64) -> Option<Self> {
        let started = now_ms.max(1);
        let running = AUTO_DREAM_STARTED_MS.load(Ordering::Relaxed);
        if running != 0 && now_ms.saturating_sub(running) >= AUTO_DREAM_STALE_MS {
            // A stale claim is freed first; a claim that wins this exchange
            // meanwhile is respected (the failure falls through to `None`).
            let _ = AUTO_DREAM_STARTED_MS.compare_exchange(
                running,
                0,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
        }
        AUTO_DREAM_STARTED_MS
            .compare_exchange(0, started, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
            .then_some(Self(started))
    }
}

impl Drop for AutoDreamClaim {
    fn drop(&mut self) {
        // Its own claim only: one a later tick took over after it went
        // stale stays theirs.
        let _ =
            AUTO_DREAM_STARTED_MS.compare_exchange(self.0, 0, Ordering::AcqRel, Ordering::Relaxed);
    }
}

/// The `memory_propose` gates (B15c), which a pass nobody asked for keeps:
/// do not spend the extraction slot while the budget window is nearly
/// spent, a rate limit is cooling down or the session is still warming up
/// (`extraction_min_turns` recorded turns; `0` turns the gate off).
fn dream_gates_open(
    verdict: BudgetVerdict,
    rate_limited_at: Option<i64>,
    recorded_turns: i64,
    extraction_min_turns: u32,
    now_ms: i64,
) -> bool {
    if matches!(
        verdict,
        BudgetVerdict::Warn { .. } | BudgetVerdict::Exceeded
    ) {
        return false;
    }
    if rate_limited_at.is_some_and(|at| now_ms.saturating_sub(at) < RATE_LIMIT_COOLDOWN_MS) {
        return false;
    }
    extraction_min_turns == 0 || recorded_turns >= i64::from(extraction_min_turns)
}

impl Runtime {
    /// One maintenance tick's automatic dream check. With `[memory.dream]
    /// enabled` and `auto` on, every user with conversational state is read
    /// through the `/memory dream` eligibility; the first eligible session
    /// that also passes the B15c gates gets one spawned pass — never without
    /// a free pool slot. At most one automatic pass runs per daemon at a
    /// time — a second eligible user waits for a later tick — and a failed
    /// pass writes no marker: it stamps the session, and the tick leaves
    /// that session alone for [`AUTO_DREAM_RETRY_MS`].
    pub fn dream_auto_tick(&self) {
        let cfg = self.cfg();
        if dream_config_off(&cfg.memory.dream, DreamTrigger::Tick).is_some() {
            return;
        }
        // The pass needs a pool slot. A full one would only record a failed
        // pass (and another one next tick), so the session waits for a tick
        // with room; the pass re-checks the cap under the spawn lock.
        if self.live_worker_count() >= self.max_workers() {
            return;
        }
        let now = now_ms();
        let Some(claim) = AutoDreamClaim::claim(now) else {
            return;
        };
        for (username, st) in self.users_by_activity() {
            let who = Principal::new(&username, &st.lock().role);
            let Some((session, excerpt)) = self.dream_auto_target(&who, &cfg, now) else {
                continue;
            };
            let runner = Self {
                sh: Arc::clone(&self.sh),
            };
            tokio::spawn(async move {
                runner
                    .dream_auto_pass(who, session, excerpt, cfg, claim)
                    .await;
            });
            return;
        }
    }

    /// The session a tick may dream for `who`, with its excerpt: `None`
    /// when no session is eligible or a B15c gate holds. A store read that
    /// fails is reported and fails closed — no pass starts on a guess.
    fn dream_auto_target(
        &self,
        who: &Principal,
        cfg: &DaemonConfig,
        now: i64,
    ) -> Option<(Session, String)> {
        let (session, excerpt) =
            match self.dream_excerpt_for(&who.username, cfg, DreamTrigger::Tick, now) {
                Ok(Some(found)) => found,
                Ok(None) => return None,
                Err(e) => return self.dream_auto_refused(who, &e),
            };
        if self.dream_recently_failed(who, &session, now) {
            return None;
        }
        let gates = self.dream_auto_gates(
            &who.username,
            &session,
            cfg.memory.extraction_min_turns,
            now,
        );
        match gates {
            Ok(true) => Some((session, excerpt)),
            Ok(false) => None,
            Err(e) => self.dream_auto_refused(who, &e),
        }
    }

    /// The B15c gates for one user's session: the budget verdict, the
    /// newest `rate_limit` turn and the session's recorded turns.
    fn dream_auto_gates(
        &self,
        username: &str,
        session: &Session,
        extraction_min_turns: u32,
        now: i64,
    ) -> Result<bool, Error> {
        let verdict = self.budget_verdict_for(username);
        let rate_limited_at = self.sh.store.last_rate_limit_at(username)?;
        let recorded = self.sh.store.count_turns_for_session(&session.id)?;
        Ok(dream_gates_open(
            verdict,
            rate_limited_at,
            recorded,
            extraction_min_turns,
            now,
        ))
    }

    /// Whether an automatic pass on `session` failed inside the retry
    /// window. A store read that fails is reported and fails closed — no
    /// pass starts on a guess.
    fn dream_recently_failed(&self, who: &Principal, session: &Session, now: i64) -> bool {
        match self.sh.store.meta_get(&failed_key(&who.username, session)) {
            Ok(Some(at)) => at
                .parse::<i64>()
                .is_ok_and(|at| now.saturating_sub(at) < AUTO_DREAM_RETRY_MS),
            Ok(None) => false,
            Err(e) => {
                self.dream_auto_refused(who, &Error::from(e));
                true
            }
        }
    }

    /// A store read of the automatic check failed: said on the surface,
    /// and nothing starts.
    fn dream_auto_refused(&self, who: &Principal, e: &Error) -> Option<(Session, String)> {
        self.sh.emit(AgentEvent::Error {
            class: "internal".into(),
            retryable: retryable_class("internal"),
            message: format!("dream auto check for {}: {e}", who.username),
        });
        None
    }

    /// The spawned automatic pass: the command's pass, then one audit row
    /// naming the user, the session and how it ended. The daemon's slot is
    /// held exactly as long as the pass runs, so the row lands once the
    /// next tick may start another.
    async fn dream_auto_pass(
        &self,
        who: Principal,
        session: Session,
        excerpt: String,
        cfg: Arc<DaemonConfig>,
        claim: AutoDreamClaim,
    ) {
        let result = {
            let _claim = claim;
            self.dream_run(&who, &session, &excerpt, &cfg).await
        };
        let outcome = match &result {
            Ok(report) => format!(
                "succeeded: {} candidate(s), {} duplicate(s), {} refused",
                report.candidates, report.duplicates, report.refused
            ),
            Err(e) => format!("failed: {e}"),
        };
        // The retry stamp: a failure holds the session back for the retry
        // window, a success clears the stamp of an earlier failure.
        let stamp = if result.is_ok() {
            "0".to_string()
        } else {
            now_ms().to_string()
        };
        if let Err(e) = self
            .sh
            .store
            .meta_set(&failed_key(&who.username, &session), &stamp)
        {
            eprintln!("runtime: dream.auto retry stamp: {e}");
        }
        let mut rec = AuditRecord::new(
            "runtime",
            audit_actions::MEMORY_DREAM_AUTO,
            session.id.as_str(),
            Some(outcome),
        )
        .with_user(&who.username)
        .with_role(&who.role);
        if let Err(e) = self.sh.store.append_audit(&mut rec) {
            eprintln!("runtime: dream.auto audit row: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::atomic::Ordering;

    use ka_agent_core::BudgetVerdict;

    use super::{
        AUTO_DREAM_STALE_MS, AUTO_DREAM_STARTED_MS, AutoDreamClaim, RATE_LIMIT_COOLDOWN_MS,
        dream_gates_open,
    };

    const NOW: i64 = 1_800_000_000_000;

    #[test]
    fn a_nearly_spent_budget_window_closes_the_gates() {
        for verdict in [BudgetVerdict::Warn { pct: 80 }, BudgetVerdict::Exceeded] {
            assert!(!dream_gates_open(verdict, None, 50, 5, NOW));
        }
        assert!(dream_gates_open(BudgetVerdict::Ok, None, 50, 5, NOW));
    }

    #[test]
    fn a_rate_limit_cools_down_for_thirty_minutes() {
        let cooling = Some(NOW - RATE_LIMIT_COOLDOWN_MS + 1);
        assert!(!dream_gates_open(BudgetVerdict::Ok, cooling, 50, 5, NOW));
        let cooled = Some(NOW - RATE_LIMIT_COOLDOWN_MS);
        assert!(dream_gates_open(BudgetVerdict::Ok, cooled, 50, 5, NOW));
        assert!(dream_gates_open(BudgetVerdict::Ok, None, 50, 5, NOW));
    }

    #[test]
    fn the_warm_up_gate_counts_recorded_turns_and_zero_turns_it_off() {
        assert!(!dream_gates_open(BudgetVerdict::Ok, None, 4, 5, NOW));
        assert!(dream_gates_open(BudgetVerdict::Ok, None, 5, 5, NOW));
        assert!(dream_gates_open(BudgetVerdict::Ok, None, 0, 0, NOW));
    }

    /// The slot is process-wide, so every case runs in one test.
    #[test]
    fn one_claim_per_daemon_until_it_is_dropped_or_goes_stale() {
        let held = AutoDreamClaim::claim(NOW).unwrap();
        assert!(
            AutoDreamClaim::claim(NOW + 1).is_none(),
            "a second pass started while one runs"
        );
        drop(held);
        let stale = AutoDreamClaim::claim(NOW + 1);
        assert!(stale.is_some(), "a finished pass did not free the slot");

        // Its task never dropped it and the clock moved past any pass: the
        // slot is free again ...
        let taken = AutoDreamClaim::claim(NOW + 1 + AUTO_DREAM_STALE_MS);
        assert!(taken.is_some(), "a stale claim blocked the slot forever");
        // ... and the lost task finishing late must not free the new one.
        drop(stale);
        assert_ne!(
            AUTO_DREAM_STARTED_MS.load(Ordering::Relaxed),
            0,
            "the lost task freed the claim that replaced it"
        );
        drop(taken);
        assert_eq!(AUTO_DREAM_STARTED_MS.load(Ordering::Relaxed), 0);
    }
}

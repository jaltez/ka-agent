//! Cron job operations straight on the store — shared by the MCP bridge
//! (`cron_manage`) and `ka-agent cron`, which both run outside the daemon.
//! The daemon's scheduler picks every change up on its next tick.

use ka_agent_core::{CronSpec, Task};
use ka_agent_store::Store;

/// The one live cron whose id matches `query` (full id, prefix, or the
/// short tail surfaces show) among every job. See [`resolve_for`].
pub fn resolve(store: &Store, query: &str) -> Result<Task, String> {
    resolve_for(store, query, None)
}

/// [`resolve`] among every job (`username` `None`) or only `username`'s
/// own. A reminder a crash left mid-fire counts too: it sits `interrupted`
/// exactly like a paused cron, and `resume` re-rings it. Ambiguity is
/// refused, never guessed.
pub fn resolve_for(store: &Store, query: &str, username: Option<&str>) -> Result<Task, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("missing id".into());
    }
    let mut live = match username {
        Some(username) => store.cron_tasks_for_user(username),
        None => store.cron_tasks(),
    }
    .map_err(|e| format!("store: {e}"))?;
    live.extend(
        store
            .stalled_reminders_for(username)
            .map_err(|e| format!("store: {e}"))?,
    );
    let mut hits = live
        .into_iter()
        .filter(|t| ka_agent_core::ids::id_matches(t.id.as_str(), query));
    let task = hits.next().ok_or_else(|| {
        format!(
            "no live cron matches {query:?} — a job that finished, was missed or was removed \
             cannot be changed; `ka-agent cron list` shows the live ones"
        )
    })?;
    if hits.next().is_some() {
        return Err(format!(
            "{query:?} matches several crons — use more of the id (see the list)"
        ));
    }
    Ok(task)
}

/// Pause (kept, not fired until resumed).
pub fn pause(store: &Store, task: &Task) -> Result<(), String> {
    store
        .set_task_status(&task.id, "interrupted")
        .map_err(|e| format!("pause: {e}"))
}

/// Remove for good.
pub fn remove(store: &Store, task: &Task) -> Result<(), String> {
    store
        .set_task_status(&task.id, "cancelled")
        .map_err(|e| format!("remove: {e}"))
}

/// Fire on the next tick (then the job re-arms on its usual schedule). A
/// paused job refuses — a run would silently lift the pause, and
/// `resume` is the command for that — and a fire in flight is never
/// overwritten.
pub fn trigger(store: &Store, task: &Task) -> Result<(), String> {
    let short = ka_agent_core::ids::short_id(task.id.as_str());
    if task.status == ka_agent_core::TaskStatus::Interrupted {
        return Err(format!(
            "{short} is paused — `ka-agent cron resume {short}` re-arms it on its schedule"
        ));
    }
    store
        .requeue_task(&task.id, ka_agent_core::now_ms())
        .map_err(|e| format!("trigger: {e}"))?
        .then_some(())
        .ok_or_else(|| format!("{short} is firing right now — its next run is already set"))
}

/// Where a paused schedule resumes: its next occurrence strictly after
/// `now` (missed ones are skipped); one with no recurrence (a one-shot, a
/// parked webhook) goes on the next tick. Cron jobs and schedule triggers
/// carry the same schedule fields, so both resume through here.
pub fn next_resume(
    at_local: Option<&str>,
    recurrence_ms: Option<i64>,
    day_rule: Option<ka_agent_core::when::DayRule>,
    scheduled_at_ms: Option<i64>,
    now: &jiff::Zoned,
) -> Result<i64, String> {
    let now_ms = now.timestamp().as_millisecond();
    Ok(match (at_local, recurrence_ms) {
        (Some(_), _) => {
            let (hh, mm) = at_local
                .and_then(ka_agent_core::when::parse_hhmm)
                .ok_or("resume: bad stored time")?;
            ka_agent_core::when::next_local(
                hh,
                mm,
                &day_rule.unwrap_or(ka_agent_core::when::DayRule::Daily),
                now,
            )
        }
        (None, Some(rec)) if rec > 0 => {
            let mut n = scheduled_at_ms.unwrap_or(now_ms);
            if n <= now_ms {
                // Jump past every missed occurrence at once.
                let skip = ((now_ms - n) / rec + 1)
                    .checked_mul(rec)
                    .ok_or("resume: recurrence overflow")?;
                n = n.checked_add(skip).ok_or("resume: recurrence overflow")?;
            }
            n
        }
        _ => now_ms,
    })
}

/// Resume a paused job at its next occurrence strictly after `now`
/// (missed ones are skipped); a one-shot fires on the next tick. Returns
/// the new fire time.
pub fn resume(store: &Store, task: &Task, now: &jiff::Zoned) -> Result<i64, String> {
    let short = ka_agent_core::ids::short_id(task.id.as_str());
    let spec = task.payload.as_deref().and_then(CronSpec::from_payload);
    let next = next_resume(
        spec.as_ref().and_then(|s| s.at_local.as_deref()),
        spec.as_ref().and_then(|s| s.recurrence_ms),
        spec.as_ref().map(|s| s.day_rule()),
        task.scheduled_at_ms,
        now,
    )?;
    store
        .requeue_task(&task.id, next)
        .map_err(|e| format!("resume: {e}"))?
        .then_some(next)
        .ok_or_else(|| format!("{short} is firing right now — resume it once that run is over"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn resume_finds_the_next_valid_day_for_anchored_jobs() {
        let dir = std::env::temp_dir().join(format!(
            "ka-cron-ops-{}-{}",
            std::process::id(),
            ka_agent_core::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("state.db")).unwrap();
        // Thu 29 Oct, 10:00 Madrid; a weekday-only 09:00 job paused long ago.
        let now: jiff::Zoned = "2026-10-29T10:00:00+01:00[Europe/Madrid]".parse().unwrap();
        let (spec, _) =
            CronSpec::from_words(&["every", "mon,wed", "at", "9", "plan"], "operator", &now)
                .unwrap();
        let mut task = Task::new(spec.text.clone(), "cron", false);
        task.scheduled_at_ms = Some(1);
        task.payload = Some(spec.to_payload());
        store.insert_task(&task).unwrap();
        let t = resolve(&store, ka_agent_core::ids::short_id(task.id.as_str())).unwrap();
        pause(&store, &t).unwrap();
        let next = resume(&store, &t, &now).unwrap();
        let z = jiff::Timestamp::from_millisecond(next)
            .unwrap()
            .to_zoned(now.time_zone().clone());
        // Next Monday (2 Nov) 09:00 — not "a day later than the old slot".
        assert_eq!((z.month(), z.day(), z.hour()), (11, 2, 9));
        assert!(resolve(&store, "nope").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}

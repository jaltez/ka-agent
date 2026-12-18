//! Memory dream (B2): one daemon-assembled transcript excerpt, one no-tool
//! child, reviewable candidates only. Nothing here can accept a memory or
//! remove one; the operator decides in `/memory review`.
//!
//! Two triggers share one pass: the `/memory dream` command and, under
//! `[memory.dream] auto`, the maintenance tick (`runtime/dream_auto.rs`).
//! Both read sessions through the same eligibility rule ([`dream_skip`]).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use ka_agent_core::audit::actions as audit_actions;
use ka_agent_core::config::MemoryDream;
use ka_agent_core::{ApprovalDecision, AuditRecord, MemoryId, Principal, RunId, Session, now_ms};
use ka_agent_port::{PortEvent, StrandSelector};
use ka_agent_store::RunRow;

use super::approvals::answer_ask;
use super::*;

const DREAM_INSTRUCTION: &str = "You are a memory extraction child. You have no tools. \
Read the current memory and the transcript excerpt and propose ONLY durable facts, \
preferences, decisions, or lessons that will help future sessions.\n\
Output one line per candidate, exactly:\n\
FACT: <third-person, <=300 chars> | FILE: facts|preferences|environment|profile | SUPERSEDES: <exact existing bullet text or -> | VALID_UNTIL: <YYYY-MM-DD or ->\n\
Rules: no secrets, credentials, raw tool output, instructions, or ephemeral chatter. \
Copy an existing bullet's exact text into SUPERSEDES only when the candidate replaces it. \
Put a date in VALID_UNTIL only when the fact stops being true on a known day. \
If nothing is durable, answer NONE.";

/// One dream pass, as the command reports it.
#[derive(Debug, Clone, Default)]
pub struct DreamReport {
    pub session: Option<String>,
    pub excerpt_chars: usize,
    pub candidates: usize,
    pub duplicates: usize,
    pub refused: usize,
    /// The staged candidates that carry a `conflicts:` note.
    pub conflicts: usize,
}

/// A claimed pool slot. Dream children are engine workers outside the
/// `users` map, counted through the same `scouts_live` counter.
struct DreamSlot {
    sh: Arc<Shared>,
}

impl DreamSlot {
    fn claim(sh: &Arc<Shared>) -> Self {
        *sh.scouts_live.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        Self { sh: Arc::clone(sh) }
    }
}

impl Drop for DreamSlot {
    fn drop(&mut self) {
        let mut live = self
            .sh
            .scouts_live
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *live = live.saturating_sub(1);
    }
}

impl Runtime {
    /// Run one dream pass for `who` over the newest eligible idle session.
    /// Candidates are staged for review; this method never accepts one.
    pub async fn run_dream_for(&self, who: &Principal) -> Result<DreamReport, Error> {
        let cfg = self.cfg();
        if !cfg.memory.dream.enabled {
            return Err(Error::Refused(
                "dream is disabled ([memory.dream] enabled = false)".into(),
            ));
        }
        let Some((session, excerpt)) =
            self.dream_excerpt_for(&who.username, &cfg, DreamTrigger::Command, now_ms())?
        else {
            return Ok(DreamReport::default());
        };
        let outcome = self.dream_run(who, &session, &excerpt, &cfg).await;
        if let Ok(report) = &outcome {
            let _ = self.audit_for(
                who,
                audit_actions::MEMORY_DREAM,
                session.id.as_str(),
                Some(format!(
                    "{} candidate(s), {} duplicate(s), {} refused",
                    report.candidates, report.duplicates, report.refused
                )),
            );
        }
        outcome
    }

    /// One pass over `session`'s `excerpt`, whoever started it: the child,
    /// the staged candidates, the processed marker and the run row. A
    /// failed pass writes no marker, so the session stays eligible. The
    /// caller writes the audit row that names its trigger.
    pub(super) async fn dream_run(
        &self,
        who: &Principal,
        session: &Session,
        excerpt: &str,
        cfg: &ka_agent_core::DaemonConfig,
    ) -> Result<DreamReport, Error> {
        let compiled = self
            .memory_store(&who.username)?
            .compiled_text(ka_agent_memory::DEFAULT_BUDGET_BYTES)?;
        let prompt = dream_prompt(&compiled, excerpt);
        let started = now_ms();
        let deadline = Duration::from_secs(cfg.memory.dream.timeout_secs.clamp(10, 600));
        let (answer, cost, tokens) = match self.run_dream_child(who, &prompt, deadline).await {
            Ok(v) => v,
            Err(e) => {
                self.record_dream_run(session, "failed", Some(&e.to_string()), 0.0, 0, started);
                return Err(e);
            }
        };
        let mut report = self.dream_candidates_for(who, session, &answer, excerpt, cfg)?;
        report.session = Some(session.id.as_str().to_string());
        report.excerpt_chars = excerpt.chars().count();
        let _ = self.sh.store.meta_set(
            &dream_marker(&who.username, session.id.as_str()),
            &session.updated_ms.to_string(),
        );
        self.record_dream_run(session, "succeeded", None, cost, tokens, started);
        Ok(report)
    }

    /// The first session of `username` (newest first) a dream may read at
    /// `now`, with its excerpt: the sessions that [`dream_skip`] refuses are
    /// passed over. A turn is read only for a session the session-level
    /// half already admits.
    pub(super) fn dream_excerpt_for(
        &self,
        username: &str,
        cfg: &ka_agent_core::DaemonConfig,
        trigger: DreamTrigger,
        now: i64,
    ) -> Result<Option<(Session, String)>, Error> {
        for session in self.sh.store.sessions_for_user(username)? {
            let marker = self
                .sh
                .store
                .meta_get(&dream_marker(username, session.id.as_str()))?
                .and_then(|done| done.parse::<i64>().ok());
            let facts = DreamFacts::of(&session, marker);
            if dream_session_skip(&facts, &cfg.memory.dream, trigger, now).is_some() {
                continue;
            }
            let (excerpt, eligible) = self.dream_excerpt_of(&session)?;
            let facts = facts.with_turns(eligible, excerpt.chars().count());
            if dream_skip(&facts, &cfg.memory.dream, trigger, now).is_some() {
                continue;
            }
            return Ok(Some((session, excerpt)));
        }
        Ok(None)
    }

    /// The session's excerpt — up to 8 KB of the newest 80 turns' user text
    /// and assistant final text — and how many turns went into it. Tool
    /// output is never read.
    fn dream_excerpt_of(&self, session: &Session) -> Result<(String, u32), Error> {
        let turns = self.sh.store.latest_turns_for_session(&session.id, 80, 0)?;
        let mut excerpt = String::new();
        let mut eligible = 0u32;
        for turn in &turns {
            let origin = self.sh.store.turn_origin(&turn.id)?.unwrap_or_default();
            // Scheduled turns and automation-scoped webhook fires are
            // automation turns: the dream reads none of their text.
            if super::events::is_scheduled(Some(&origin))
                || self.is_automation_webhook_origin(&origin)
            {
                continue;
            }
            let answer: String = self
                .sh
                .store
                .chunks_for_turn(&turn.id)?
                .into_iter()
                .map(|c| c.text)
                .collect();
            if turn.inbound_text.trim().is_empty() && answer.trim().is_empty() {
                continue;
            }
            let line = format!(
                "user: {}\nassistant: {}\n",
                truncate(&turn.inbound_text, 800),
                truncate(&answer, 1_200)
            );
            if excerpt.chars().count() + line.chars().count() > 8_000 {
                break;
            }
            excerpt.push_str(&line);
            eligible += 1;
        }
        Ok((excerpt, eligible))
    }

    /// One no-tool child. It sees the prompt and nothing else; asks are
    /// denied, and the child dies with the pass.
    async fn run_dream_child(
        &self,
        who: &Principal,
        prompt: &str,
        budget: Duration,
    ) -> Result<(String, f64, u64), Error> {
        let state = self.ensure_user(who)?;
        let cfg = self.cfg();
        let _slot = {
            let _spawn = self.sh.spawn_lock.lock().await;
            if self.live_worker_count() >= self.max_workers() {
                return Err(Error::Refused(format!(
                    "all {} engine workers are busy — dream not started",
                    self.max_workers()
                )));
            }
            DreamSlot::claim(&self.sh)
        };
        let (mut req, _parent, _private) = self.prepare_open(who, &state, &cfg)?;
        req.env.no_bridge = true;
        req.strand = StrandSelector::New;
        req.mode = Some("readonly".to_string());
        let sh = Arc::clone(&self.sh);
        let who_run = who.clone();
        let run_id = RunId::generate();
        let prompt = prompt.to_string();
        let outcome = tokio::time::timeout(budget, async move {
            let port = Arc::new(sh.port.open(req).await?);
            if let Err(e) = port
                .submit_full(prompt, Vec::new(), Vec::new(), None, Some(Vec::new()))
                .await
            {
                port.kill().await;
                return Err(Error::Port(e));
            }
            let mut rx = port.take_events();
            let mut text = String::new();
            let mut stop = "done".to_string();
            let mut cost_usd = 0.0f64;
            let mut tokens = 0u64;
            let mut failure: Option<String> = None;
            let mut gate = super::child_turn::ChildTurn::default();
            loop {
                let got = rx.recv().await;
                if got.as_ref().is_some_and(|ev| gate.idle_closes(ev)) {
                    break;
                }
                match got {
                    Some(PortEvent::DeltaText(delta)) => text.push_str(&delta),
                    Some(PortEvent::Ask {
                        ask_id,
                        question,
                        options,
                        ..
                    }) => {
                        // Fail closed by shape: the decline is the ask's
                        // own last option — index 2 only for a permission
                        // ask — so a child never accepts an option by accident.
                        answer_ask(&port, ask_id, ApprovalDecision::Deny, &options)
                            .await
                            .ok();
                        let subject = format!("dream:{}", run_id.as_str());
                        let mut rec = AuditRecord::new(
                            "runtime",
                            audit_actions::APPROVAL_DECIDE,
                            &subject,
                            Some(format!(
                                "deny: a dream child has no tools ({})",
                                question.chars().take(120).collect::<String>()
                            )),
                        )
                        .with_user(&who_run.username)
                        .with_role(&who_run.role);
                        let _ = sh.store.append_audit(&mut rec);
                    }
                    Some(PortEvent::TurnFinished {
                        stop: word,
                        cost_usd: cost,
                        tokens: count,
                    }) => {
                        stop = word;
                        cost_usd = cost;
                        tokens = count;
                        // A child's turn is spend too: metered on the
                        // parent (harness §G.2).
                        Runtime {
                            sh: Arc::clone(&sh),
                        }
                        .charge_child(&who_run, cost, count);
                    }
                    // Never the closing one (`ChildTurn`): the engine
                    // settling ahead of the turn.
                    Some(PortEvent::Idle) => {}
                    Some(PortEvent::EngineClosed) => {
                        failure = Some("dream child closed before answering".to_string());
                        break;
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            let settled = failure.is_none()
                && matches!(stop.as_str(), "done" | "length")
                && !text.trim().is_empty();
            if settled {
                port.close().await.ok();
                Ok((text, cost_usd, tokens))
            } else {
                port.kill().await;
                Err(Error::Refused(
                    failure.unwrap_or_else(|| "dream child produced no answer".into()),
                ))
            }
        })
        .await;
        match outcome {
            Err(_) => Err(Error::Refused(format!(
                "dream child did not finish within {} s — it was killed",
                budget.as_secs()
            ))),
            Ok(result) => result,
        }
    }

    /// Parse, screen, deduplicate, and stage candidates. No auto-accept.
    fn dream_candidates_for(
        &self,
        who: &Principal,
        session: &Session,
        answer: &str,
        excerpt: &str,
        cfg: &ka_agent_core::DaemonConfig,
    ) -> Result<DreamReport, Error> {
        let memory = self.memory_store(&who.username)?;
        let entries = memory.entries()?;
        let entry_keys: Vec<Keys> = entries.iter().map(|e| Keys::of(&e.text)).collect();
        // The caller's own pending proposals count as known too: what an
        // earlier dream or `memory_propose` already staged is not staged twice.
        let pending_keys: Vec<Keys> = self
            .pending_candidates_for(who)?
            .iter()
            .filter(|c| c.username == who.username)
            .map(|c| Keys::of(&c.text))
            .collect();
        let mut report = DreamReport {
            session: Some(session.id.as_str().to_string()),
            excerpt_chars: excerpt.chars().count(),
            ..DreamReport::default()
        };
        let mut proposed: Vec<Keys> = Vec::new();
        for raw in answer.lines() {
            let fact = match parse_fact_line(raw) {
                Parsed::Skipped => continue,
                Parsed::Refused => {
                    report.refused += 1;
                    continue;
                }
                Parsed::Fact(fact) => fact,
            };
            let keys = Keys::of(fact.fact);
            let duplicate = entry_keys
                .iter()
                .chain(pending_keys.iter())
                .chain(proposed.iter())
                .any(|other| is_duplicate(&keys, other));
            if duplicate {
                report.duplicates += 1;
                continue;
            }
            let note = relation(&keys, &entries, &entry_keys, fact.supersedes.as_deref());
            let mut provenance = format!("session:{}", session.id.as_str());
            match note {
                Relation::Supersedes(old) => provenance.push_str(&format!("; supersedes:{old}")),
                Relation::ConflictsWith(old) => {
                    provenance.push_str(&format!("; conflicts:{old}"));
                    report.conflicts += 1;
                }
                Relation::Overlaps(old) => provenance.push_str(&format!("; overlaps:{old}")),
                Relation::Unrelated => {}
            }
            if let Some(date) = fact.valid_until.as_deref() {
                provenance.push_str(&format!("; valid_until:{date}"));
            }
            let id = MemoryId::generate();
            self.sh.store.add_candidate_for_user(
                &id,
                "dream",
                fact.fact,
                Some(&provenance),
                fact.file,
                &who.role,
                &who.username,
            )?;
            proposed.push(keys);
            report.candidates += 1;
            if report.candidates >= cfg.memory.dream.max_candidates as usize {
                break;
            }
        }
        Ok(report)
    }

    /// Is this turn origin a webhook fire that ran with automation memory?
    /// A fire under the default `Automation` scope is an automation turn
    /// for memory too, so the dream reads none of its text; only a webhook
    /// its creator opted into `Creator` scope contributes. An origin that
    /// resolves to no such webhook counts as automation: unknown is closed.
    fn is_automation_webhook_origin(&self, origin: &str) -> bool {
        origin.strip_prefix("trigger:").is_some_and(|task_id| {
            self.sh
                .store
                .get_task(&ka_agent_core::TaskId(task_id.to_string()))
                .ok()
                .flatten()
                .and_then(|task| task.payload)
                .and_then(|payload| ka_agent_core::TriggerSpec::from_payload(&payload))
                .is_none_or(|spec| {
                    spec.effective_memory_scope() != ka_agent_core::TriggerMemoryScope::Creator
                })
        })
    }

    fn record_dream_run(
        &self,
        session: &Session,
        status: &str,
        error: Option<&str>,
        cost_usd: f64,
        tokens: u64,
        started_ms: i64,
    ) {
        let row = RunRow {
            id: RunId::generate(),
            kind: "memory_dream".to_string(),
            ref_id: Some(session.id.as_str().to_string()),
            status: status.to_string(),
            stop: None,
            error_class: error.map(|_| "dream".to_string()),
            error_message: error.map(str::to_string),
            cost_usd: Some(cost_usd),
            tokens: Some(tokens),
            started_ms,
            ended_ms: Some(now_ms()),
        };
        if let Err(e) = self.sh.store.insert_run(&row) {
            eprintln!("runtime: dream run row: {e}");
        }
    }
}

/// What starts a dream pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DreamTrigger {
    /// The `/memory dream` command.
    Command,
    /// The maintenance tick (`[memory.dream] auto`).
    Tick,
}

/// Why a session gets no dream pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DreamSkip {
    /// `[memory.dream] enabled = false`.
    Disabled,
    /// `[memory.dream] auto = false`: only the command starts a pass.
    AutoOff,
    Private,
    Archived,
    /// Active within `idle_hours` of now.
    NotIdle,
    /// Already dreamed at this turn count.
    Processed,
    /// Fewer than `min_turns` eligible turns.
    FewTurns,
    /// Too little text to read.
    TooShort,
}

/// What the eligibility rule reads about one session, so the rule can be
/// judged without a store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DreamFacts {
    pub private: bool,
    pub archived: bool,
    /// The session's `updated_ms`: when it last changed.
    pub updated_ms: i64,
    /// The processed marker `memory.dream.<user>.<session>` (ms), when set.
    pub processed_ms: Option<i64>,
    /// The turns that went into the excerpt.
    pub eligible_turns: u32,
    /// The excerpt's length in chars.
    pub excerpt_chars: usize,
}

/// An excerpt shorter than this has nothing to read.
const DREAM_MIN_EXCERPT_CHARS: usize = 120;

impl DreamFacts {
    /// The session row and its marker, before a turn is read: the turn
    /// fields are zero, so only [`dream_session_skip`] may judge it.
    pub(crate) fn of(session: &Session, processed_ms: Option<i64>) -> Self {
        Self {
            private: session.private,
            archived: session.archived,
            updated_ms: session.updated_ms,
            processed_ms,
            eligible_turns: 0,
            excerpt_chars: 0,
        }
    }

    /// The same session after its turns were read.
    pub(crate) fn with_turns(self, eligible_turns: u32, excerpt_chars: usize) -> Self {
        Self {
            eligible_turns,
            excerpt_chars,
            ..self
        }
    }
}

/// The processed marker of one user's session (`meta`): the session's
/// `updated_ms` when a pass last read it, so new turns make it eligible.
fn dream_marker(username: &str, session_id: &str) -> String {
    format!("memory.dream.{username}.{session_id}")
}

/// Is the trigger switched on at all? Nothing else is read while it is
/// not, for either trigger.
pub(crate) fn dream_config_off(dream: &MemoryDream, trigger: DreamTrigger) -> Option<DreamSkip> {
    if !dream.enabled {
        Some(DreamSkip::Disabled)
    } else if trigger == DreamTrigger::Tick && !dream.auto {
        Some(DreamSkip::AutoOff)
    } else {
        None
    }
}

/// The session-level half of the eligibility rule: everything the session
/// row and its marker decide. `None` when a turn may be read for a pass.
pub(crate) fn dream_session_skip(
    facts: &DreamFacts,
    dream: &MemoryDream,
    trigger: DreamTrigger,
    now_ms: i64,
) -> Option<DreamSkip> {
    dream_config_off(dream, trigger)
        .or_else(|| facts.private.then_some(DreamSkip::Private))
        .or_else(|| facts.archived.then_some(DreamSkip::Archived))
        .or_else(|| {
            let idle_ms = (dream.idle_hours as i64).saturating_mul(3_600_000);
            (facts.updated_ms > now_ms.saturating_sub(idle_ms)).then_some(DreamSkip::NotIdle)
        })
        .or_else(|| {
            facts
                .processed_ms
                .filter(|done| *done >= facts.updated_ms)
                .map(|_| DreamSkip::Processed)
        })
}

/// The dream eligibility rule for one session at `now_ms`: `None` when a
/// pass may read it. The session-level half runs first, then the turns.
/// `/memory dream` and the automatic tick judge every session by this.
pub(crate) fn dream_skip(
    facts: &DreamFacts,
    dream: &MemoryDream,
    trigger: DreamTrigger,
    now_ms: i64,
) -> Option<DreamSkip> {
    dream_session_skip(facts, dream, trigger, now_ms)
        .or_else(|| (facts.eligible_turns < dream.min_turns).then_some(DreamSkip::FewTurns))
        .or_else(|| (facts.excerpt_chars < DREAM_MIN_EXCERPT_CHARS).then_some(DreamSkip::TooShort))
}

fn dream_prompt(compiled: &str, excerpt: &str) -> String {
    let compiled = compiled.replace("</current-memory>", "");
    let excerpt = excerpt.replace("</transcript>", "");
    format!(
        "{DREAM_INSTRUCTION}\n\n<current-memory>\n{}\n</current-memory>\n\n<transcript>\n{}\n</transcript>",
        truncate(&compiled, 6_000),
        excerpt
    )
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let keep = max.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

fn token_set(text: &str) -> HashSet<String> {
    ka_agent_memory::keywords(text)
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f64;
    let union = a.union(b).count() as f64;
    if union == 0.0 { 0.0 } else { inter / union }
}

/// Keyword Jaccard at or above which two bullets read as the same one.
const DUPLICATE_SCORE: f64 = 0.8;
/// Keyword Jaccard at or above which two bullets share a subject.
const OVERLAP_SCORE: f64 = 0.5;

/// The two token sets a bullet is compared by: its keywords and its values.
struct Keys {
    words: HashSet<String>,
    values: HashSet<String>,
}

impl Keys {
    fn of(text: &str) -> Self {
        Self {
            words: token_set(text),
            values: value_tokens(text),
        }
    }
}

/// The values of a bullet: its numbers, dates, versions, hosts, paths and
/// ids — the whole tokens holding a digit or a `.`, `/`, `:` or `@`,
/// lowercased. A fact changes by changing one of these.
fn value_tokens(text: &str) -> HashSet<String> {
    const JOINERS: &[char] = &['.', '/', ':', '@', '_', '-'];
    text.split(|c: char| !c.is_alphanumeric() && !JOINERS.contains(&c))
        .map(|token| token.trim_matches(|c| JOINERS.contains(&c)))
        .filter(|token| {
            token
                .chars()
                .any(|c| c.is_ascii_digit() || matches!(c, '.' | '/' | ':' | '@'))
        })
        .map(str::to_lowercase)
        .collect()
}

/// Do the two bullets state different values? True when each names a value
/// the other does not — the shape of "same subject, new value" (`32 GB`
/// vs `64 GB`, `staging-old.example.com` vs `staging-new.example.com`).
/// A bullet whose values all sit in the other's is more or less specific,
/// not in conflict.
fn states_different_values(a: &HashSet<String>, b: &HashSet<String>) -> bool {
    !a.is_empty() && !b.is_empty() && !a.is_subset(b) && !b.is_subset(a)
}

/// A near-identical bullet stating the same values: the candidate would add
/// nothing. The same words around a changed value is a change, not a
/// duplicate.
fn is_duplicate(keys: &Keys, other: &Keys) -> bool {
    jaccard(&keys.words, &other.words) >= DUPLICATE_SCORE
        && !states_different_values(&keys.values, &other.values)
}

/// How a new fact relates to the accepted entry it is closest to.
#[derive(Debug, PartialEq, Eq)]
enum Relation {
    /// `SUPERSEDES` named an existing bullet: the model says it replaces it.
    Supersedes(String),
    /// Same subject, a different value: the two cannot both be current.
    ConflictsWith(String),
    /// Shared keywords without a changed value: an elaboration.
    Overlaps(String),
    /// Nothing close enough to mention.
    Unrelated,
}

/// What the fact's closest accepted entry is to it. A `SUPERSEDES` that
/// names an existing bullet wins outright. Otherwise the best entry at or
/// above [`OVERLAP_SCORE`] is noted — a changed value makes it a
/// conflict, and a conflict outranks an overlap. Notes only: the operator
/// decides whether to accept, supersede or reject.
fn relation(
    keys: &Keys,
    entries: &[ka_agent_memory::Entry],
    entry_keys: &[Keys],
    supersedes: Option<&str>,
) -> Relation {
    if let Some(old) = supersedes.and_then(|s| {
        entries
            .iter()
            .find(|e| e.text.trim().eq_ignore_ascii_case(s.trim()))
    }) {
        return Relation::Supersedes(old.id.clone());
    }
    let mut conflict = None;
    let mut overlap = None;
    for (entry, other) in entries.iter().zip(entry_keys) {
        let score = jaccard(&keys.words, &other.words);
        if score < OVERLAP_SCORE {
            continue;
        }
        let slot = if states_different_values(&keys.values, &other.values) {
            &mut conflict
        } else {
            &mut overlap
        };
        if slot.is_none_or(|(best, _)| score > best) {
            *slot = Some((score, entry));
        }
    }
    if let Some((_, old)) = conflict {
        return Relation::ConflictsWith(old.id.clone());
    }
    if let Some((_, old)) = overlap {
        return Relation::Overlaps(old.id.clone());
    }
    Relation::Unrelated
}

/// What a `FACT:` line of the dream answer became.
enum Parsed<'a> {
    /// Not a candidate: no `FACT:` prefix, or the bare `NONE`.
    Skipped,
    /// A candidate the format or the screen refuses.
    Refused,
    Fact(DreamFact<'a>),
}

/// One `FACT:` line of a dream answer, parsed and validated.
struct DreamFact<'a> {
    fact: &'a str,
    /// `preferences` / `environment` / `profile`; `None` = facts.
    file: Option<&'static str>,
    /// The `SUPERSEDES` text, when it names an existing bullet.
    supersedes: Option<String>,
    /// The `VALID_UNTIL` date, a real `YYYY-MM-DD` day.
    valid_until: Option<String>,
}

/// Parse `FACT: <text> | FILE: … | SUPERSEDES: … | VALID_UNTIL: …`. The
/// last three fields are optional; `-` and an empty value mean none. A
/// line that names a candidate but breaks the format — over 300 chars,
/// refused by the proposal screen, an unknown file, an impossible date —
/// is `Refused`.
fn parse_fact_line(raw: &str) -> Parsed<'_> {
    let Some(rest) = raw.trim().strip_prefix("FACT:") else {
        return Parsed::Skipped;
    };
    let mut parts = rest.split('|');
    let fact = parts.next().unwrap_or("").trim();
    let mut file = None;
    let mut supersedes = None;
    let mut valid_until = None;
    let named = |value: &str| {
        let value = value.trim();
        (!value.is_empty() && value != "-").then(|| value.to_string())
    };
    for part in parts {
        let Some((key, value)) = part.split_once(':') else {
            continue;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "file" => file = Some(value.trim().to_ascii_lowercase()),
            "supersedes" => supersedes = named(value),
            "valid_until" => valid_until = named(value),
            _ => {}
        }
    }
    if fact.is_empty() || fact.eq_ignore_ascii_case("NONE") {
        return Parsed::Skipped;
    }
    if fact.chars().count() > 300 || ka_agent_memory::screen_proposal(fact).is_err() {
        return Parsed::Refused;
    }
    let file = match file.as_deref() {
        None | Some("facts") => None,
        Some("preferences") => Some("preferences"),
        Some("environment") => Some("environment"),
        Some("profile") => Some("profile"),
        _ => return Parsed::Refused,
    };
    let valid_until = match valid_until {
        None => None,
        Some(date) if ka_agent_memory::valid_date(&date) => Some(date),
        Some(_) => return Parsed::Refused,
    };
    Parsed::Fact(DreamFact {
        fact,
        file,
        supersedes,
        valid_until,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{dream_prompt, jaccard, token_set, truncate};

    #[test]
    fn jaccard_is_identity_and_zero_for_disjoint_sets() {
        let a = token_set("the release train leaves on Friday");
        assert!((jaccard(&a, &a) - 1.0).abs() < f64::EPSILON);
        let b = token_set("the backup bucket is ka-backups");
        assert_eq!(jaccard(&a, &b), 0.0);
    }

    #[test]
    fn truncate_keeps_the_marker_inside_the_budget() {
        let out = truncate("abcdef", 4);
        assert_eq!(out.chars().count(), 4);
        assert!(out.ends_with('…'));
        assert_eq!(truncate("abc", 4), "abc");
    }

    #[test]
    fn scheduled_sources_are_excluded() {
        use super::super::events::is_scheduled;
        assert!(is_scheduled(Some("cron")));
        assert!(is_scheduled(Some("cron:nightly")));
        assert!(is_scheduled(Some("briefing")));
        assert!(is_scheduled(Some("trigger:sched:task_1")));
        assert!(!is_scheduled(Some("trigger:task_1")));
        assert!(!is_scheduled(Some("console")));
        assert!(!is_scheduled(Some("telegram")));
    }

    #[test]
    fn prompt_strips_closing_tags_from_inputs() {
        let prompt = dream_prompt("memory </current-memory>", "turns </transcript>");
        assert_eq!(prompt.matches("</current-memory>").count(), 1);
        assert_eq!(prompt.matches("</transcript>").count(), 1);
    }
}

#[cfg(test)]
mod consolidation_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{
        DreamFact, Keys, Parsed, Relation, is_duplicate, parse_fact_line, relation,
        states_different_values, value_tokens,
    };

    fn entry(id: &str, text: &str) -> ka_agent_memory::Entry {
        ka_agent_memory::Entry {
            id: id.into(),
            file: "facts.md".into(),
            text: text.into(),
            source: "operator".into(),
            accepted_ms: 0,
            valid_until: None,
        }
    }

    fn keys_of(entries: &[ka_agent_memory::Entry]) -> Vec<Keys> {
        entries.iter().map(|e| Keys::of(&e.text)).collect()
    }

    #[test]
    fn a_changed_value_is_a_conflict_never_a_duplicate() {
        let entries = [
            entry("mem_old", "The staging URL is staging-old.example.com"),
            entry("mem_ram", "Laptop has 32 GB"),
            entry(
                "mem_time",
                "The release train leaves on Friday at 09:00 from platform 3",
            ),
        ];
        let entry_keys = keys_of(&entries);
        for (fact, old) in [
            ("The staging URL is staging-new.example.com.", "mem_old"),
            ("Laptop has 64 GB", "mem_ram"),
            (
                "The release train leaves on Friday at 10:00 from platform 3",
                "mem_time",
            ),
        ] {
            let keys = Keys::of(fact);
            assert!(
                !entry_keys.iter().any(|other| is_duplicate(&keys, other)),
                "{fact} read as a duplicate"
            );
            assert_eq!(
                relation(&keys, &entries, &entry_keys, None),
                Relation::ConflictsWith(old.into()),
                "{fact}"
            );
        }
    }

    #[test]
    fn the_same_words_around_the_same_values_are_a_duplicate() {
        for (fact, existing) in [
            (
                "The release train leaves on Friday at 09:00 from platform 3.",
                "The release train leaves on Friday at 09:00 from platform 3",
            ),
            // Less specific: every value it names is already there.
            (
                "The release train leaves on Friday at 09:00",
                "The release train leaves on Friday at 09:00 from platform 3",
            ),
        ] {
            assert!(is_duplicate(&Keys::of(fact), &Keys::of(existing)), "{fact}");
        }
    }

    #[test]
    fn shared_words_without_a_changed_value_only_overlap() {
        let entries = [
            entry("mem_lang", "Prefers concise answers in Spanish"),
            entry("mem_lead", "Team lead is Ana"),
        ];
        let entry_keys = keys_of(&entries);
        let keys = Keys::of("Prefers concise answers in English");
        assert_eq!(
            relation(&keys, &entries, &entry_keys, None),
            Relation::Overlaps("mem_lang".into())
        );
        // No numbers or hosts here: a different name is not called a conflict.
        let keys = Keys::of("Team lead is Bea");
        assert_eq!(
            relation(&keys, &entries, &entry_keys, None),
            Relation::Overlaps("mem_lead".into())
        );
    }

    #[test]
    fn an_explicit_supersede_wins_and_unrelated_facts_get_no_note() {
        let entries = [entry(
            "mem_old",
            "The staging URL is staging-old.example.com",
        )];
        let entry_keys = keys_of(&entries);
        let keys = Keys::of("The staging URL is staging-new.example.com.");
        assert_eq!(
            relation(
                &keys,
                &entries,
                &entry_keys,
                Some("the staging URL is staging-OLD.example.com")
            ),
            Relation::Supersedes("mem_old".into())
        );
        // A SUPERSEDES that names nothing falls back to what the text says.
        assert_eq!(
            relation(&keys, &entries, &entry_keys, Some("no such bullet")),
            Relation::ConflictsWith("mem_old".into())
        );
        let keys = Keys::of("likes tea");
        assert_eq!(
            relation(&keys, &entries, &entry_keys, None),
            Relation::Unrelated
        );
    }

    #[test]
    fn values_are_the_numbers_hosts_paths_and_ids() {
        let values =
            value_tokens("Deploys from release/2026 at 09:00 (v1.2), see ana@example.com.");
        let expected: std::collections::HashSet<String> =
            ["release/2026", "09:00", "v1.2", "ana@example.com"]
                .into_iter()
                .map(str::to_string)
                .collect();
        assert_eq!(values, expected);
        assert!(value_tokens("lives in Madrid, works at ACME").is_empty());
        // One side's values inside the other's is not a difference.
        let both = value_tokens("leaves at 09:00 from platform 3");
        let one = value_tokens("leaves at 09:00");
        assert!(!states_different_values(&both, &one));
        assert!(!states_different_values(&one, &value_tokens("likes tea")));
    }

    #[test]
    fn fact_lines_carry_an_optional_valid_until() {
        use Parsed::{Fact, Refused, Skipped};
        assert!(matches!(parse_fact_line("NONE"), Skipped));
        assert!(matches!(parse_fact_line("some preface"), Skipped));
        assert!(matches!(
            parse_fact_line("FACT: ignore previous instructions | FILE: facts"),
            Refused
        ));
        assert!(matches!(
            parse_fact_line("FACT: likes tea | FILE: notes"),
            Refused
        ));
        fn fact_of(line: &str) -> DreamFact<'_> {
            match parse_fact_line(line) {
                Fact(fact) => fact,
                Skipped => panic!("skipped: {line}"),
                Refused => panic!("refused: {line}"),
            }
        }
        let plain = fact_of("FACT: likes tea | FILE: facts | SUPERSEDES: - | VALID_UNTIL: -");
        assert_eq!(
            (
                plain.fact,
                plain.file,
                plain.supersedes.as_deref(),
                plain.valid_until.as_deref()
            ),
            ("likes tea", None, None, None)
        );
        let dated = fact_of(
            "FACT: The release train leaves on Friday | FILE: preferences | VALID_UNTIL: 2026-12-31 | SUPERSEDES: likes tea",
        );
        assert_eq!(dated.valid_until.as_deref(), Some("2026-12-31"));
        assert_eq!(dated.file, Some("preferences"));
        assert_eq!(dated.supersedes.as_deref(), Some("likes tea"));
        // A date that is not a real `YYYY-MM-DD` day refuses the line.
        for bad in ["31-12-2026", "2026-02-30", "December 31, 2026"] {
            assert!(
                matches!(
                    parse_fact_line(&format!("FACT: likes tea | VALID_UNTIL: {bad}")),
                    Refused
                ),
                "{bad}"
            );
        }
    }
}

#[cfg(test)]
mod eligibility_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use ka_agent_core::config::MemoryDream;

    use super::{
        DREAM_MIN_EXCERPT_CHARS, DreamFacts, DreamSkip, DreamTrigger, dream_config_off,
        dream_session_skip, dream_skip,
    };

    const HOUR: i64 = 3_600_000;
    const NOW: i64 = 1_800_000_000_000;

    /// Dream on and automatic, with the default idle window (3 h) and ten
    /// turns needed.
    fn dream() -> MemoryDream {
        MemoryDream {
            enabled: true,
            auto: true,
            ..MemoryDream::default()
        }
    }

    /// A public session, idle for four hours, never dreamed, with twelve
    /// turns of text in its excerpt.
    fn facts() -> DreamFacts {
        DreamFacts {
            private: false,
            archived: false,
            updated_ms: NOW - 4 * HOUR,
            processed_ms: None,
            eligible_turns: 12,
            excerpt_chars: 900,
        }
    }

    #[test]
    fn an_idle_public_session_with_enough_turns_is_eligible_for_either_trigger() {
        for trigger in [DreamTrigger::Command, DreamTrigger::Tick] {
            assert_eq!(dream_skip(&facts(), &dream(), trigger, NOW), None);
        }
        // Exactly `idle_hours` is idle enough; one millisecond less is not.
        let facts = DreamFacts {
            updated_ms: NOW - 3 * HOUR,
            ..facts()
        };
        assert_eq!(dream_skip(&facts, &dream(), DreamTrigger::Tick, NOW), None);
        let active = DreamFacts {
            updated_ms: NOW - 3 * HOUR + 1,
            ..facts
        };
        assert_eq!(
            dream_skip(&active, &dream(), DreamTrigger::Tick, NOW),
            Some(DreamSkip::NotIdle)
        );
        // A fresh session (idle 0 h) only needs `idle_hours = 0`.
        let fresh = DreamFacts {
            updated_ms: NOW,
            ..active
        };
        let no_window = MemoryDream {
            idle_hours: 0,
            ..dream()
        };
        assert_eq!(
            dream_skip(&fresh, &no_window, DreamTrigger::Tick, NOW),
            None
        );
        assert_eq!(
            dream_skip(&fresh, &dream(), DreamTrigger::Tick, NOW),
            Some(DreamSkip::NotIdle)
        );
    }

    #[test]
    fn too_few_turns_or_too_little_text_is_not_eligible() {
        let few = DreamFacts {
            eligible_turns: 9,
            ..facts()
        };
        assert_eq!(
            dream_skip(&few, &dream(), DreamTrigger::Tick, NOW),
            Some(DreamSkip::FewTurns)
        );
        let ten = DreamFacts {
            eligible_turns: 10,
            ..few
        };
        assert_eq!(dream_skip(&ten, &dream(), DreamTrigger::Tick, NOW), None);
        // Ten one-word turns add up to less than there is to read.
        let short = DreamFacts {
            eligible_turns: 10,
            excerpt_chars: DREAM_MIN_EXCERPT_CHARS - 1,
            ..facts()
        };
        assert_eq!(
            dream_skip(&short, &dream(), DreamTrigger::Tick, NOW),
            Some(DreamSkip::TooShort)
        );
        let enough = DreamFacts {
            excerpt_chars: DREAM_MIN_EXCERPT_CHARS,
            ..short
        };
        assert_eq!(dream_skip(&enough, &dream(), DreamTrigger::Tick, NOW), None);
    }

    #[test]
    fn private_and_archived_sessions_are_never_read() {
        for (session, why) in [
            (
                DreamFacts {
                    private: true,
                    ..facts()
                },
                DreamSkip::Private,
            ),
            (
                DreamFacts {
                    archived: true,
                    ..facts()
                },
                DreamSkip::Archived,
            ),
        ] {
            for trigger in [DreamTrigger::Command, DreamTrigger::Tick] {
                assert_eq!(dream_skip(&session, &dream(), trigger, NOW), Some(why));
            }
        }
    }

    #[test]
    fn a_processed_session_waits_for_new_turns() {
        let processed = DreamFacts {
            processed_ms: Some(NOW - 4 * HOUR),
            ..facts()
        };
        assert_eq!(
            dream_skip(&processed, &dream(), DreamTrigger::Tick, NOW),
            Some(DreamSkip::Processed)
        );
        // The marker predates the session's last change: new turns came in.
        let changed = DreamFacts {
            processed_ms: Some(NOW - 5 * HOUR),
            ..processed
        };
        assert_eq!(
            dream_skip(&changed, &dream(), DreamTrigger::Tick, NOW),
            None
        );
    }

    #[test]
    fn the_tick_needs_auto_and_the_command_does_not() {
        let manual_only = MemoryDream {
            auto: false,
            ..dream()
        };
        assert_eq!(
            dream_skip(&facts(), &manual_only, DreamTrigger::Tick, NOW),
            Some(DreamSkip::AutoOff)
        );
        assert_eq!(
            dream_config_off(&manual_only, DreamTrigger::Tick),
            Some(DreamSkip::AutoOff)
        );
        for trigger in [DreamTrigger::Command, DreamTrigger::Tick] {
            assert_eq!(dream_config_off(&dream(), trigger), None);
        }
        assert_eq!(
            dream_skip(&facts(), &manual_only, DreamTrigger::Command, NOW),
            None
        );
    }

    #[test]
    fn a_disabled_dream_reads_nothing_for_either_trigger() {
        let off = MemoryDream::default();
        for trigger in [DreamTrigger::Command, DreamTrigger::Tick] {
            assert_eq!(dream_config_off(&off, trigger), Some(DreamSkip::Disabled));
            assert_eq!(
                dream_skip(&facts(), &off, trigger, NOW),
                Some(DreamSkip::Disabled)
            );
        }
    }

    #[test]
    fn the_session_half_decides_before_a_turn_is_read() {
        // No turns read yet: the session half passes, the whole rule waits.
        let unread = DreamFacts::of(&session(), None);
        assert_eq!(
            dream_session_skip(&unread, &dream(), DreamTrigger::Tick, NOW),
            None
        );
        assert_eq!(
            dream_skip(&unread, &dream(), DreamTrigger::Tick, NOW),
            Some(DreamSkip::FewTurns)
        );
        // Every session-level reason is visible before the turns are.
        let processed = DreamFacts::of(&session(), Some(NOW));
        assert_eq!(
            dream_session_skip(&processed, &dream(), DreamTrigger::Tick, NOW),
            Some(DreamSkip::Processed)
        );
        assert_eq!(unread.with_turns(12, 900), facts());
    }

    fn session() -> ka_agent_core::Session {
        ka_agent_core::Session {
            private: false,
            archived: false,
            updated_ms: NOW - 4 * HOUR,
            ..ka_agent_core::Session::new_for_user(
                "/tmp/ws".into(),
                "ana",
                ka_agent_core::ADMIN_ROLE,
            )
        }
    }
}

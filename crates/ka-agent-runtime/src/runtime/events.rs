// Event pump, one per live worker: port events -> that user's state + store +
// surface, turn lifecycle, final-answer chunking. Split from runtime.rs
// (moves only).
use std::sync::atomic::AtomicUsize;

use ka_agent_core::RunId;

use super::approvals::{PendingAsk, answer_ask, ask_options, session_allow_key};
use super::contract::Outcome;
use super::intake::drain_queue;
use super::policy::{self, AskContext};
use super::scheduler::{GATE_TIMEOUT, ShellGate, run_shell_gate};
use super::worker::rt_on_engine_closed;
use super::*;
use crate::event::{PlanItem, turn_text};
use crate::surface::ApprovalCard;
use ka_agent_core::Principal;
use ka_agent_core::approval::is_permission_ask;
use ka_agent_store::{PlanRow, PlanStatus};

/// Final-answer chunk ceiling before splitting (Telegram 4096 minus margin;
/// SEED.md §5.4).
pub const FINAL_CHUNK_MAX: usize = 3800;

/// Is this turn one a schedule started (cron / briefing)?
pub(crate) fn is_scheduled(source: Option<&str>) -> bool {
    source.is_some_and(ka_agent_core::is_scheduled_source)
}

/// Split a final answer into channel chunks at paragraph boundaries,
/// hard-splitting pathological single paragraphs.
pub fn split_final_text(text: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    if text.chars().count() <= max {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    for para in text.split("\n\n") {
        // Paragraphs are never merged across a cap boundary.
        if !cur.is_empty() && cur.chars().count() + 2 + para.chars().count() > max {
            out.push(std::mem::take(&mut cur));
        }
        if para.chars().count() > max {
            // Pathological single paragraph: hard-split, keep the tail.
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            // One pass over the char boundaries instead of re-counting and
            // re-collecting the tail per chunk (O(n) vs O(n²) on a
            // megabyte paragraph).
            let bounds: Vec<usize> = para
                .char_indices()
                .map(|(i, _)| i)
                .chain(std::iter::once(para.len()))
                .collect();
            let n = bounds.len() - 1;
            let mut lo = 0;
            while lo + max < n {
                out.push(para[bounds[lo]..bounds[lo + max]].to_string());
                lo += max;
            }
            cur.push_str(&para[bounds[lo]..]);
        } else {
            if !cur.is_empty() {
                cur.push_str("\n\n");
            }
            cur.push_str(para);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Whether the channel behind a turn's source reports how its sends went:
/// it answers each `FinalChunk` by settling the chunk's outbox row itself
/// — `sent` once the API took the message, `failed` when it did not.
/// Telegram and WhatsApp do; Matrix, Slack and Discord and the local chat
/// surfaces (console, web, terminals) never touch the outbox.
pub(crate) fn channel_settles_outbox(source: Option<&str>) -> bool {
    source.is_some_and(|s| s.starts_with("telegram:") || s.starts_with("whatsapp:"))
}

/// Write one final chunk's outbox row at the `idle` handoff: the durable
/// copy the next start's drain delivers (SEED §3.7). `settled_by_channel`
/// is [`channel_settles_outbox`] for the turn's source: a channel that
/// reports its sends settles the row when the API answers, so the row
/// stays `queued` from here — a crash while the send is in flight finds
/// it undelivered and redelivers it. Where nothing reports, the handoff
/// is the row's last word: it is marked sent now, since a `queued` row
/// nobody settles would come back from every later start's drain.
fn handoff_chunk(sh: &Shared, turn: &TurnId, index: u32, text: &str, settled_by_channel: bool) {
    sh.store
        .push_chunk(&OutboxChunk::new(turn.clone(), index, text.to_string()))
        .ok();
    if !settled_by_channel {
        sh.store.mark_sent(turn, index, index as i64).ok();
    }
}

/// The engine's zero estimate suffix on an ask text — a model with no
/// price in the catalog: `est` is 0.000 and the text still carries the
/// estimate line.
const ZERO_COST_ESTIMATE: &str = " (rough est. ≈ $0.000 — pricing is per-Mtok catalog data)";

/// The ask text without the engine's zero estimate suffix: `$0.000` is
/// no estimate (a model without a price in the catalog), and the line
/// says no more than that.
fn without_zero_estimate(question: String) -> String {
    match question.strip_suffix(ZERO_COST_ESTIMATE) {
        Some(rest) => rest.to_string(),
        None => question,
    }
}

/// How the engine words its grant-only ask (the bash gate's `Gate::Allow`
/// arm): the permission gate already allowed the call; only the paths it
/// needs beyond the sandbox policy are left to decide.
const SANDBOX_GRANT_ASK: &str = "sandbox grant for `";

/// Why an ask is declined the moment it arrives instead of parking a card
/// until its TTL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstantDenial {
    /// A schedule started the turn (cron, briefing) and no task contract
    /// promised somebody would answer: nobody is there, so a card would
    /// only park the session for `approval_ttl_secs` and deny anyway.
    Unattended,
    /// `mode = "allow"` keeps the OS sandbox: the engine's grant-only ask
    /// is declined and the command runs confined, so nothing outside the
    /// workspace and its grants happens without a grant.
    SandboxLocked,
}

/// Which instant denial (if any) applies to an ask on `who`'s session.
fn instant_denial(
    sh: &Arc<Shared>,
    st: &UserHandle,
    who: &Principal,
    sandbox_grant: bool,
) -> Option<InstantDenial> {
    let unattended = {
        let g = st.lock();
        g.live
            .as_ref()
            .is_some_and(|l| is_scheduled(l.current_turn_source.as_deref()) && l.contract.is_none())
    };
    if unattended {
        return Some(InstantDenial::Unattended);
    }
    let mode = Runtime { sh: Arc::clone(sh) }.effective_mode_for(&who.username);
    if sandbox_grant && mode == "allow" {
        return Some(InstantDenial::SandboxLocked);
    }
    None
}

/// The engine phrases every gated call as "run `<command>`?"; tools without
/// a command (MCP servers, bridge tools) come out as "run ``?". Name the
/// call instead so the operator knows what they are allowing.
fn readable_question(question: &str, last_call: Option<&(String, String)>) -> String {
    match last_call {
        Some((tool, detail)) if question.contains("``") => {
            let detail = detail.trim();
            if detail.is_empty() {
                format!("use `{tool}`?")
            } else {
                format!("use `{tool}` ({detail})?")
            }
        }
        _ => question.to_string(),
    }
}

/// The question a card shows for an ask with its own options — anything
/// but the permission triple. Every renderer offers a fixed allow/deny
/// pair, so the options ride the question: which one allow picks, which
/// one deny answers (the decline, always last).
fn ask_with_options(question: &str, options: &[String]) -> String {
    match (options.first(), options.last()) {
        (Some(first), Some(last)) => format!(
            "{question}\noptions: {} — allow answers “{first}”, deny answers “{last}”",
            options.join(" · ")
        ),
        // Nothing to choose from: the bare question.
        _ => question.to_string(),
    }
}

/// The model's last notes for an empty-final give-up: the final
/// ~400 characters of the reasoning tail with whitespace collapsed to
/// single spaces (it rides inside one message, not as a wall of log
/// lines). Empty when the turn left no reasoning at all.
fn thought_excerpt(tail: &str) -> String {
    let collapsed: String = tail.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = collapsed.chars().collect();
    let start = chars.len().saturating_sub(400);
    chars[start..].iter().collect()
}

/// Return the user's session to `idle` once nothing is left in flight: the
/// turn's record is terminal (or no turn is recorded and no prompt is being
/// handed over), no ask is pending and the queue is empty. Called from both
/// the `turn_finished` and `idle` handlers.
pub(super) fn rt_maybe_idle(sh: &Arc<Shared>, st: &UserHandle) {
    let (sid, status, ask_pending, current) = {
        let g = st.lock();
        (
            g.session.id.clone(),
            g.session.status,
            g.live.as_ref().is_some_and(|l| !l.pending_asks.is_empty()),
            g.live.as_ref().and_then(|l| l.current_turn.clone()),
        )
    };
    if status == SessionStatus::Idle || ask_pending {
        return;
    }
    // A delegate child is the session's own work too: until it ends nothing
    // goes idle (`runtime/delegate.rs`) — but the row still mirrors the
    // memory status at the boundary, or the invariant reads a skew.
    if super::delegate::delegates_live(sh, &sid) {
        rt_persist_status(sh, st);
        return;
    }
    // No turn recorded, but an inbound message set the session `running`: its
    // prompt is still being handed over, so the engine's `idle` is not the
    // end of it.
    let turn_open = match current {
        Some(tid) => sh
            .store
            .get_turn(&tid)
            .ok()
            .flatten()
            .is_some_and(|t| !t.status.is_terminal()),
        None => status == SessionStatus::Running,
    };
    let queued = sh.store.queue_len(&sid).unwrap_or(0);
    if turn_open || queued > 0 {
        return;
    }
    let mut g = st.lock();
    let from = g.session.status;
    g.session
        .transition(SessionStatus::Idle)
        .map_err(|t| illegal_session(from, t))
        .ok();
    let status = g.session.status;
    drop(g);
    rt_persist_status(sh, st);
    sh.emit(AgentEvent::Session {
        status: format!("{status:?}"),
    });
}

pub(super) fn rt_persist_status(sh: &Arc<Shared>, st: &UserHandle) {
    let (sid, status) = {
        let g = st.lock();
        (g.session.id.clone(), g.session.status)
    };
    if let Err(e) = sh.store.update_session_status(&sid, status) {
        sh.emit(AgentEvent::Error {
            class: "internal".into(),
            retryable: retryable_class("internal"),
            message: format!("session status persist: {e}"),
        });
    }
}

/// Which runtime turn's start has already been announced.
///
/// One `submit → … → idle` cycle is one runtime turn, but the engine emits
/// `turn_started` for every engine turn inside it (auto-poke, verify, ka's
/// own queued input). Surfaces reset their per-turn stream on
/// [`AgentEvent::TurnStarted`], so only the first start of each runtime turn
/// may be announced.
#[derive(Default)]
struct TurnAnnouncements(Option<String>);

impl TurnAnnouncements {
    /// `true` when this port `turn_started` opens a runtime turn that has
    /// not been announced yet.
    fn admit(&mut self, turn: &str) -> bool {
        if self.0.as_deref() == Some(turn) {
            return false;
        }
        self.0 = Some(turn.to_string());
        true
    }
}

/// Where one worker's events go: the turn they belong to, the source of
/// that turn and the conversation's privacy — one stamping for every
/// event of a cycle, and for a delegate child's events with it.
#[derive(Clone)]
pub(super) struct Stamp {
    turn: Option<TurnId>,
    source: Option<String>,
    private: bool,
}

impl Stamp {
    /// The session's current turn: a delegate child's events are delivered
    /// as its parent's own.
    pub(super) fn of(st: &UserHandle) -> Self {
        let g = st.lock();
        let live = g.live.as_ref();
        Self {
            turn: live.and_then(|l| l.current_turn.clone()),
            source: live
                .and_then(|l| l.current_turn_delivery.clone())
                .or_else(|| live.and_then(|l| l.current_turn_source.clone())),
            private: g.session.private,
        }
    }

    pub(super) fn emit(&self, sh: &Shared, ev: AgentEvent) {
        sh.emit_tagged(
            ev,
            self.turn.as_ref().map(|t| t.as_str()),
            self.source.as_deref(),
            self.private,
        );
    }
}

/// An engine ask as it arrives, borrowed from the event.
pub(super) struct ArrivingAsk<'a> {
    pub ask_id: &'a str,
    pub question: &'a str,
    pub detail: Option<&'a str>,
    pub options: &'a [String],
}

/// A delegate child posing an ask (`runtime/delegate.rs`).
pub(super) struct DelegateRef {
    pub run: RunId,
    pub denied: Arc<AtomicUsize>,
}

/// The worker that posed an arriving ask.
pub(super) struct Asking<'a> {
    /// Its port: the session's own worker (`None` when none is live), or
    /// the delegate child's.
    pub port: Option<&'a Arc<PortSession>>,
    /// The call behind the ask (the engine's latest on that worker).
    pub last_call: Option<(String, String)>,
    /// The turn the ask belongs to: its approval row's, and its checkpoint
    /// row's when no card exists.
    pub turn: TurnId,
    /// `Some` when a delegate child posed it.
    pub delegate: Option<DelegateRef>,
}

/// The call behind an arriving ask. A question with no command of its own
/// (`run ``?`: an MCP or bridge tool) belongs to the newest call still
/// running that is not bash — the engine starts every call of one
/// response together and asks for the first of them after the last
/// started, so the latest call started is not always the asking one. Any
/// other question goes by the latest call, as before.
pub(super) fn call_behind(
    bare_question: &str,
    last_call: Option<(String, String)>,
    started: &HashMap<String, Instant>,
    calls: &HashMap<String, (String, String)>,
) -> Option<(String, String)> {
    if !bare_question.contains("``") {
        return last_call;
    }
    started
        .iter()
        .filter(|(id, _)| {
            calls
                .get(id.as_str())
                .is_some_and(|(tool, _)| tool != "bash")
        })
        .max_by_key(|(_, at)| *at)
        .and_then(|(id, _)| calls.get(id).cloned())
        .or(last_call)
}

/// Whether `st`'s session still has a cycle of its own in flight: its turn
/// record is not terminal — or none is recorded yet and a message set the
/// session `running`, its prompt still being handed over. A delegate
/// child's liveness is not a cycle of the session's own.
pub(super) fn turn_open(sh: &Shared, st: &UserHandle) -> bool {
    let g = st.lock();
    match g.live.as_ref().and_then(|l| l.current_turn.clone()) {
        Some(tid) => sh
            .store
            .get_turn(&tid)
            .ok()
            .flatten()
            .is_some_and(|t| !t.status.is_terminal()),
        None => g.session.status == SessionStatus::Running,
    }
}

/// The one ask path, for every card the session's operator decides — the
/// session's own worker raises it (`drive`) or a delegate child does
/// (`runtime/delegate.rs`): session-allow first, then D9 routing, the
/// durable rules, the instant denials, and otherwise a card that parks the
/// session until a decision or the TTL; an ask nobody can act on is denied
/// at once. The ask is armed where its worker's settle sites look and is
/// always answered through the port that posed it.
pub(super) async fn ask_arrival(
    sh: &Arc<Shared>,
    st: &UserHandle,
    who: &Principal,
    ask: ArrivingAsk<'_>,
    asking: Asking<'_>,
    stamp: &Stamp,
) {
    let Asking {
        port,
        last_call,
        turn,
        delegate,
    } = asking;
    let asking_port = port.cloned();
    let ask_id = ask.ask_id.to_string();
    let question = ask.question.to_string();
    let detail = ask.detail.map(str::to_string);
    let options = ask.options.to_vec();
    let (sid, ttl) = {
        let g = st.lock();
        (g.session.id.clone(), cfg_of(sh).approval_ttl_secs)
    };
    // Answered by shape (core `is_permission_ask`). Only the engine's
    // fixed allow/always/deny triple is a permission ask — the one kind
    // the session-allow set and the durable rules may pre-answer. Every
    // other ask on this event (the engine's continue/stop session guards,
    // a checkpoint confirmation, an MCP elicitation) is decided card by
    // card, on its own options: allow takes the first, deny answers the
    // decline (always the last).
    let permission = is_permission_ask(&options);
    // A contract ask (ka's `CONTRACT — …`) is decided by a person every
    // time: neither the session-allow set nor a rule answers it, which is
    // what a contract is for.
    let contract_ask = ka_agent_core::TaskContract::is_contract_ask(&question);
    // The engine's grant-only ask: the permission gate already allowed
    // this call; only its needs beyond the sandbox are left to decide.
    let sandbox_grant = question.starts_with(SANDBOX_GRANT_ASK);
    let question = if permission {
        readable_question(&question, last_call.as_ref())
    } else {
        question
    };
    // The engine appends a rough cost estimate to its ask text; `$0.000`
    // is no estimate (a model without a price in the catalog): the card,
    // the stored ask and every surface go without it (D3).
    let question = without_zero_estimate(question);
    // Allowed for this session already: answer at once, no card (still
    // audited).
    let ask_detail = detail.clone();
    let key = session_allow_key(&question, ask_detail.as_deref());
    let pre_allowed = !contract_ask && permission && st.lock().session_allow.contains(&key);
    if pre_allowed && let Some(port) = asking_port.as_ref() {
        // The one Allow settle site (B7): the session-allow set answers
        // before any card exists — `answer_allow` with no approval row.
        let rt = Runtime { sh: Arc::clone(sh) };
        if rt
            .answer_allow(
                st,
                who,
                None,
                PendingAsk {
                    id: &ask_id,
                    options: &options,
                    port,
                    turn: turn.clone(),
                },
                "Allow (session)",
                "operator",
            )
            .await
            .is_ok()
        {
            stamp.emit(
                sh,
                AgentEvent::Note {
                    text: format!("✓ allowed for this session: {question}"),
                },
            );
            return;
        }
    }
    // Card text: every renderer offers a fixed allow/deny pair, so an ask
    // with its own options carries them in its question — which one allow
    // picks, which one deny answers. A delegate's card names its child.
    let shown = if permission {
        question.clone()
    } else {
        ask_with_options(&question, &options)
    };
    let shown = match &delegate {
        Some(delegate) => format!(
            "{}{shown}",
            super::delegate::card_prefix(delegate.run.as_str())
        ),
        None => shown,
    };
    let kind = ApprovalKind::KaAsk {
        ask_id: ask_id.clone(),
        question: shown.clone(),
        detail: detail.clone(),
        options: options.clone(),
    };
    // D9: self-scope stays on the acting user's surface; anything shared,
    // over quota or listed in `escalate` goes to the admin queue with the
    // reason on the card.
    let spec = (who.role != ka_agent_core::ADMIN_ROLE)
        .then(|| Runtime { sh: Arc::clone(sh) }.effective_role(&who.role));
    let budget_exceeded = st.lock().budget.verdict() == BudgetVerdict::Exceeded;
    let user_root = sh.paths.user_root(&who.username);
    let ctx = AskContext {
        role: &who.role,
        spec: spec.as_ref(),
        user_root: &user_root,
        budget_exceeded,
        tool: last_call.as_ref().map(|(t, _)| t.as_str()),
        question: &question,
        detail: detail.as_deref(),
    };
    let routing = policy::route(&ctx);
    let escalate_reason = routing.err();
    let escalated = escalate_reason.is_some();
    let mut approval =
        Approval::new(sid, turn.clone(), kind, ttl as i64).routed_to(&who.username, escalated);
    if let Some(reason) = &escalate_reason {
        // The reason rides the card: the admin decides knowing why it did
        // not stay with the user.
        approval.kind = ApprovalKind::KaAsk {
            ask_id,
            question: format!("{shown}\n[escalated: {reason}]"),
            detail,
            options: options.clone(),
        };
    }
    let card = ApprovalCard::from_approval(&approval);
    if let Err(e) = sh.store.insert_approval(&approval) {
        stamp.emit(
            sh,
            AgentEvent::Error {
                class: "internal".into(),
                retryable: retryable_class("internal"),
                message: format!("approval persist: {e}"),
            },
        );
    }
    // Declined on arrival when nobody can or should wait for it — decided
    // before the card arms anything, applied after the session-allow set
    // and the rules had their say.
    let instant = instant_denial(sh, st, who, sandbox_grant);
    // An ask is only actionable while its session can hold a card.
    // A `/stop` that aborted the parent's turn does not reach a delegate's
    // card: with that turn over, the stop is over — the session runs again
    // for the child's sake. So is a park with no card left (an expiry
    // while a delegate holds the session): it would refuse the next card.
    let resumed = {
        let mut g = st.lock();
        if g.session.status == SessionStatus::AwaitingApproval
            && g.live
                .as_ref()
                .is_none_or(|live| live.pending_asks.is_empty())
        {
            g.session.transition(SessionStatus::Running).ok();
        }
        let stopped = delegate.is_some()
            && g.session.status == SessionStatus::Stopping
            && g.live
                .as_ref()
                .and_then(|l| l.current_turn.as_ref())
                .is_none_or(|tid| {
                    sh.store
                        .get_turn(tid)
                        .ok()
                        .flatten()
                        .is_some_and(|t| t.status.is_terminal())
                });
        if stopped {
            g.session.transition(SessionStatus::Idle).ok();
            g.session.transition(SessionStatus::Running).ok();
        }
        stopped
    };
    if resumed {
        rt_persist_status(sh, st);
    }
    let awaiting = {
        let mut g = st.lock();
        let from = g.session.status;
        g.session
            .transition(SessionStatus::AwaitingApproval)
            .map_err(|t| illegal_session(from, t))
            .is_ok()
    };
    // Armed where its worker's settle sites look.
    if awaiting {
        if let Some(delegate) = &delegate {
            // A delegate always brings its own port.
            if let Some(port) = asking_port.as_ref() {
                super::delegate::register_ask(
                    sh,
                    &approval.id,
                    super::delegate::DelegateAsk {
                        run: delegate.run.clone(),
                        ask_id: approval_ask_id(&approval),
                        port: Arc::clone(port),
                        last_call: last_call.clone(),
                        denied: Arc::clone(&delegate.denied),
                    },
                );
            }
        } else if let Some(live) = st.lock().live.as_mut() {
            live.pending_asks
                .insert(approval.id.clone(), approval_ask_id(&approval));
        }
    }
    if awaiting {
        // Durable rules (v4 B7): evaluated AFTER D9 routing and the
        // awaiting transition, and only on non-escalated permission asks —
        // a rule answers exactly the asks the acting user themselves
        // decide, never the admin queue's, and never an ask with its own
        // options.
        if !escalated
            && permission
            && !contract_ask
            && let Some(port) = asking_port.as_ref()
        {
            let rt = Runtime { sh: Arc::clone(sh) };
            let mode = rt.effective_mode_for(&who.username);
            let hit = sh
                .store
                .rules_for_subject(&who.username)
                .unwrap_or_default()
                .into_iter()
                .find(|r| {
                    ka_agent_core::config::mode_rank(&mode)
                        .zip(ka_agent_core::config::mode_rank(&r.mode))
                        .is_some_and(|(cur, born)| cur <= born)
                        && r.shape.matches(
                            &question,
                            ask_detail.as_deref(),
                            last_call.as_ref().map(|(t, d)| (t.as_str(), d.as_str())),
                        )
                });
            if let Some(rule) = hit {
                let label = format!("Allow (rule {})", rule.id);
                let note = format!("✓ rule {}: {question}", rule.shape.label());
                let ask = approval_ask_id(&approval);
                if rt
                    .answer_allow(
                        st,
                        who,
                        Some((&approval, ApprovalStatus::Approved)),
                        PendingAsk {
                            id: &ask,
                            options: &options,
                            port,
                            turn: turn.clone(),
                        },
                        &label,
                        "runtime",
                    )
                    .await
                    .is_ok()
                {
                    rt_persist_status(sh, st);
                    stamp.emit(sh, AgentEvent::Note { text: note });
                    return;
                }
            }
        }
        if instant.is_none() {
            rt_persist_status(sh, st);
            if let Some(card) = card {
                if escalated {
                    // The admin queue: no turn source, so every operator
                    // surface sees it.
                    sh.emit_tagged(
                        card.to_event(),
                        stamp.turn.as_ref().map(|t| t.as_str()),
                        None,
                        stamp.private,
                    );
                    stamp.emit(
                        sh,
                        AgentEvent::Notice {
                            text: format!(
                                "waiting for the operator to approve ({})",
                                escalate_reason.unwrap_or_default()
                            ),
                        },
                    );
                } else {
                    // The acting user's own card, on their surface.
                    sh.emit_tagged(
                        card.to_event(),
                        stamp.turn.as_ref().map(|t| t.as_str()),
                        stamp.source.as_deref(),
                        stamp.private,
                    );
                }
            }
            return;
        }
        // An instant denial: nothing waits. Lift what the arming armed —
        // no pending ask, the session never parked — and let the deny
        // path below answer the engine and settle the row.
        {
            let mut g = st.lock();
            if let Some(live) = g.live.as_mut() {
                live.pending_asks.remove(&approval.id);
            }
            if g.session.status == SessionStatus::AwaitingApproval {
                let from = g.session.status;
                g.session
                    .transition(SessionStatus::Running)
                    .map_err(|t| illegal_session(from, t))
                    .ok();
            }
        }
        super::delegate::forget_ask(sh, &approval.id, true);
    }
    if let Some(port) = asking_port.as_ref() {
        let _ = answer_ask(
            port,
            approval_ask_id(&approval),
            ApprovalDecision::Deny,
            ask_options(&approval),
        )
        .await;
    }
    if let Err(e) = sh.store.decide_approval(
        &approval.id,
        ApprovalStatus::Denied,
        ka_agent_core::now_ms(),
    ) {
        stamp.emit(
            sh,
            AgentEvent::Error {
                class: "internal".into(),
                retryable: retryable_class("internal"),
                message: format!("ask deny persist: {e}"),
            },
        );
    }
    let (deny_reason, notice) = match instant {
        None => (
            "deny: the turn this ask belongs to already finished".to_string(),
            "ask auto-denied: its turn already finished (nothing to approve)".to_string(),
        ),
        Some(InstantDenial::Unattended) => (
            "deny: a schedule started this turn and no task contract promised an answer — nobody can approve".to_string(),
            format!(
                "ask auto-denied: a scheduled turn has nobody to answer ({question}) — bind a contract (--allow/--confirm), grant the path, or ask for it in chat"
            ),
        ),
        Some(InstantDenial::SandboxLocked) => (
            "deny: allow mode keeps the sandbox — the grant-only ask was declined and the command runs confined".to_string(),
            format!(
                "sandbox kept in allow mode: {question} — add a [[grants.path]] entry to write there, or ask for it in ask mode"
            ),
        ),
    };
    let mut rec = AuditRecord::new(
        "runtime",
        audit_actions::APPROVAL_DECIDE,
        approval.id.as_str(),
        Some(deny_reason),
    )
    .with_user(&who.username)
    .with_role(&who.role);
    let _ = sh.store.append_audit(&mut rec);
    stamp.emit(sh, AgentEvent::Notice { text: notice });
    invariants::check_and_report(sh, st);
}

/// A delegate child ended while the pump had nothing to deliver
/// (`Live::boundary`): the cycle boundary is the pump's to close, like
/// every boundary. Nothing drains while a delegate is live — two engines
/// never work one workspace — so once the last one ended and the
/// session's own turn is over, the queued work (the child's report first)
/// drains here, or the session settles.
async fn delegate_boundary(sh: &Arc<Shared>, who: &Principal, st: &UserHandle) {
    let (sid, ask_pending, status) = {
        let g = st.lock();
        (
            g.session.id.clone(),
            g.live.as_ref().is_some_and(|l| !l.pending_asks.is_empty()),
            g.session.status,
        )
    };
    if ask_pending || turn_open(sh, st) || super::delegate::delegates_live(sh, &sid) {
        return;
    }
    match status {
        // Work queued behind an idle session is the fairness drain's.
        SessionStatus::Idle => Runtime { sh: Arc::clone(sh) }.spawn_drain(),
        // Nothing runs in these.
        SessionStatus::Paused | SessionStatus::Degraded => return,
        SessionStatus::Running => {}
        // A `/stop` that outlived its turn is over, and so is a card park
        // with no card left: the session runs again.
        SessionStatus::Stopping | SessionStatus::AwaitingApproval => {
            {
                let mut g = st.lock();
                if g.session.transition(SessionStatus::Idle).is_ok() {
                    g.session.transition(SessionStatus::Running).ok();
                }
            }
            rt_persist_status(sh, st);
            sh.emit(AgentEvent::Session {
                status: format!("{:?}", st.lock().session.status),
            });
        }
    }
    // The report leads the queue; nothing queued is a plain no-op.
    drain_queue(sh, who, st, true).await;
    rt_maybe_idle(sh, st);
}
/// The per-worker event loop: maps port events onto one user's state, store
/// and surface (SEED.md §3.7: only events after our own submission are live
/// output; the delivery boundary is `idle`).
pub(super) async fn drive(
    sh: Arc<Shared>,
    who: Principal,
    st: UserHandle,
    port: Arc<PortSession>,
    mut rx: mpsc::Receiver<PortEvent>,
) {
    // Context meter dedupe: emit only when the integer percentage moves.
    let mut last_ctx_pct: Option<u64> = None;
    // The runtime turn whose start was already announced.
    let mut announcements = TurnAnnouncements::default();
    // A delegate child's end wakes the pump here when the engine was
    // already idle: the boundary it closes is the pump's own.
    let boundary = st
        .lock()
        .live
        .as_ref()
        .map(|live| Arc::clone(&live.boundary))
        .unwrap_or_default();
    // Port identity: a superseded worker (`/new`, idle reap, cap eviction)
    // can still flush events while its kill is in flight. They belong to a
    // session that is no longer live — drop them instead of folding them
    // into the current one.
    let is_current = || {
        let g = st.lock();
        g.live
            .as_ref()
            .is_some_and(|live| Arc::ptr_eq(&live.port, &port))
    };
    loop {
        let ev = tokio::select! {
            ev = rx.recv() => ev,
            _ = boundary.notified() => {
                if is_current() {
                    delegate_boundary(&sh, &who, &st).await;
                }
                continue;
            }
        };
        let Some(ev) = ev else { break };
        if !is_current() {
            continue;
        }
        // Turn-scoped events carry the turn they belong to and the source
        // they belong to: surfaces with per-identity delivery route replies
        // to the originating chat, and a journal line that carries no turn
        // of its own (an error) still names it.
        let (turn_id, turn_source, private, delivery) = {
            let g = st.lock();
            let live = g.live.as_ref();
            (
                live.and_then(|l| l.current_turn.clone()),
                live.and_then(|l| l.current_turn_source.clone()),
                g.session.private,
                live.and_then(|l| l.current_turn_delivery.clone()),
            )
        };
        // A member's scheduled turn answers on their own surfaces.
        let stamp = delivery.or_else(|| turn_source.clone());
        let emit = |ev: AgentEvent| {
            sh.emit_tagged(
                ev,
                turn_id.as_ref().map(|t| t.as_str()),
                stamp.as_deref(),
                private,
            )
        };
        // Any event is activity: the idle reap's clock resets.
        {
            let mut g = st.lock();
            if let Some(live) = g.live.as_mut() {
                live.last_activity_ms = ka_agent_core::now_ms();
                live.watchdog_notified = false;
            }
            g.last_active_ms = ka_agent_core::now_ms();
        }
        match ev {
            PortEvent::ModelChanged(selector) => {
                // The engine is answering with a different model than the
                // configured one (a fallback hop): remember it for
                // status/doctor and tell surfaces (F3).
                *sh.live_model.lock().unwrap_or_else(|e| e.into_inner()) = Some(selector.clone());
                emit(AgentEvent::Settings {
                    model: Some(selector),
                    mode: None,
                    effort: None,
                    private: None,
                });
            }
            PortEvent::Bootstrap {
                strand_id,
                strand_path,
                replay_messages,
            } => {
                bind_strand(&sh, &st, &emit, strand_id, strand_path);
                if replay_messages > 0 {
                    emit(AgentEvent::Note {
                        text: format!(
                            "resumed session: {replay_messages} replayed messages (not re-delivered)"
                        ),
                    });
                }
            }
            PortEvent::Strand {
                strand_id,
                strand_path,
            } => {
                // The strand's file landed with the turn just delivered
                // (a fresh strand is written on its first append): bind it
                // now, so the next open resumes by path and `ka-agent
                // transcript` finds the file.
                bind_strand(&sh, &st, &emit, Some(strand_id), Some(strand_path));
            }
            PortEvent::TurnStarted => {
                // A new cycle cannot answer a session command sent before it.
                session_ops::clear_op(&st);
                let (turn, source) = {
                    let g = st.lock();
                    (
                        g.live
                            .as_ref()
                            .and_then(|l| l.current_turn.clone())
                            .map(|t| t.to_string())
                            .unwrap_or_default(),
                        g.live
                            .as_ref()
                            .and_then(|l| l.current_turn_source.clone())
                            .unwrap_or_default(),
                    )
                };
                if !announcements.admit(&turn) {
                    continue;
                }
                emit(AgentEvent::TurnStarted { turn, source });
            }
            PortEvent::DeltaText(t) => {
                let scheduled = {
                    let mut g = st.lock();
                    let mut scheduled = false;
                    if let Some(live) = g.live.as_mut() {
                        live.live_text.push_str(&t);
                        scheduled = is_scheduled(live.current_turn_source.as_deref());
                    }
                    scheduled
                };
                // Scheduled turns stay silent while running: the answer is
                // delivered as one chunk at the boundary (or not at all,
                // when it is `[SILENT]`). Tool events still flow.
                if !scheduled {
                    emit(AgentEvent::Delta { text: t });
                }
            }
            PortEvent::DeltaThought(t) => {
                let scheduled = {
                    let mut g = st.lock();
                    let mut scheduled = false;
                    if let Some(live) = g.live.as_mut() {
                        // Keep the reasoning's tail: an empty-final
                        // give-up quotes it as the model's last notes.
                        live.thought_tail.push_str(&t);
                        let len = live.thought_tail.chars().count();
                        if len > THOUGHT_TAIL_MAX {
                            let skip = len - THOUGHT_TAIL_MAX;
                            live.thought_tail = live.thought_tail.chars().skip(skip).collect();
                        }
                        scheduled = is_scheduled(live.current_turn_source.as_deref());
                    }
                    scheduled
                };
                if !scheduled {
                    emit(AgentEvent::Thought { text: t });
                }
            }
            PortEvent::CallStarted { tool, id, detail } => {
                // B12 paths: a touch parks the skill for the *next*
                // submit (single-writer — never mid-cycle). The
                // once-per-conversation marker is written at attach time,
                // so a touch whose marker is still set is a no-op.
                let sid = st.lock().session.id.clone();
                if !is_scheduled(turn_source.as_deref()) {
                    let resolved =
                        crate::skills::Skills::new(&sh.paths.user_engine_home(&who.username))
                            .resolved();
                    let hits = crate::skills::matched_paths(&detail, &resolved);
                    // A name already parked (or attached, marker set) is a
                    // no-op: the once-per-conversation rule.
                    let pending = st.lock().paths_pending.clone();
                    let mut park = Vec::new();
                    for name in hits {
                        if !pending.contains(&name)
                            && !crate::skills::path_marked(&sh.store, sid.as_str(), &name)
                        {
                            park.push(name);
                        }
                    }
                    if !park.is_empty() {
                        st.lock().paths_pending.extend(park);
                    }
                }
                let mut g = st.lock();
                if let Some(live) = g.live.as_mut() {
                    live.last_call = Some((tool.clone(), detail.clone()));
                    live.tool_started.insert(id.clone(), Instant::now());
                    live.tool_calls
                        .insert(id.clone(), (tool.clone(), detail.clone()));
                }
                drop(g);
                emit(AgentEvent::ToolStarted { id, tool, detail });
            }
            PortEvent::CallFinished { tool, id, ok } => {
                let started = {
                    let mut g = st.lock();
                    g.live.as_mut().and_then(|live| {
                        live.tool_calls.remove(&id);
                        live.tool_started.remove(&id)
                    })
                };
                let excerpt = {
                    let g = st.lock();
                    g.live
                        .as_ref()
                        .and_then(|live| live.tool_excerpt.get(&id))
                        .cloned()
                };
                let ms = started.map_or(0, |t| t.elapsed().as_millis() as u64);
                let error = if ok {
                    None
                } else {
                    excerpt
                        .as_deref()
                        .and_then(|e| e.lines().next())
                        .map(str::to_string)
                };
                let output = excerpt.clone().filter(|_| ok);
                emit(AgentEvent::ToolFinished {
                    id,
                    tool,
                    ok,
                    ms,
                    error,
                    output,
                });
            }
            PortEvent::CallOutput { excerpt, id, .. } => {
                // Keep the last excerpt per call: a failed call's first
                // line rides its `ToolFinished`, and a successful call's
                // excerpt rides it too.
                let capped: String = excerpt.chars().take(2000).collect();
                let mut g = st.lock();
                if let Some(live) = g.live.as_mut() {
                    live.tool_excerpt.insert(id, capped);
                }
            }
            PortEvent::Plan(items) => {
                emit(AgentEvent::Plan {
                    items: items
                        .into_iter()
                        .map(|(text, state)| PlanItem { text, state })
                        .collect(),
                });
            }
            PortEvent::Context { used, window } => {
                let pct = (used * 100).checked_div(window.max(1)).unwrap_or(0);
                if last_ctx_pct != Some(pct) {
                    last_ctx_pct = Some(pct);
                    emit(AgentEvent::Context { used, window });
                }
            }
            PortEvent::Title(title) => {
                if !title.is_empty() {
                    let mut g = st.lock();
                    if let Some(live) = g.live.as_mut() {
                        live.title = Some(title);
                    }
                }
            }
            PortEvent::Compacting { done } => {
                // B12: compaction resets the session's paths markers so the
                // next matching touch re-parks. Lazy re-attach only — no
                // eager re-injection across the port.
                if done {
                    let sid = st.lock().session.id.clone();
                    crate::skills::clear_path_markers(
                        &sh.store,
                        sid.as_str(),
                        &sh.paths.user_engine_home(&who.username),
                    );
                }
                emit(AgentEvent::Compacting { done });
            }
            PortEvent::Inventory { tools } => {
                let mut g = st.lock();
                if let Some(live) = g.live.as_mut() {
                    live.tools = tools;
                }
            }
            PortEvent::Ask {
                ask_id,
                question,
                detail,
                options,
            } => {
                // The one ask path (`ask_arrival`), for an ask this
                // session's own worker posed.
                let (port, last_call, turn) = {
                    let g = st.lock();
                    let live = g.live.as_ref();
                    (
                        live.map(|l| Arc::clone(&l.port)),
                        live.and_then(|l| {
                            call_behind(
                                &question,
                                l.last_call.clone(),
                                &l.tool_started,
                                &l.tool_calls,
                            )
                        }),
                        live.and_then(|l| l.current_turn.clone())
                            .unwrap_or_else(TurnId::generate),
                    )
                };
                let stamp = Stamp {
                    turn: Some(turn.clone()),
                    source: stamp.clone(),
                    private,
                };
                ask_arrival(
                    &sh,
                    &st,
                    &who,
                    ArrivingAsk {
                        ask_id: &ask_id,
                        question: &question,
                        detail: detail.as_deref(),
                        options: &options,
                    },
                    Asking {
                        port: port.as_ref(),
                        last_call,
                        turn,
                        delegate: None,
                    },
                    &stamp,
                )
                .await;
            }
            PortEvent::TurnFinished {
                stop,
                cost_usd,
                tokens,
            } => {
                // A settled turn ends any rate-limit throttle: the stamp
                // only survives while the engine is still retrying.
                st.lock().throttled_since_ms = None;
                let turn_result = { st.lock().live.as_ref().and_then(|l| l.current_turn.clone()) };
                let (full_text, private) = {
                    let g = st.lock();
                    (
                        g.live
                            .as_ref()
                            .map(|l| l.live_text.clone())
                            .unwrap_or_default(),
                        g.session.private,
                    )
                };
                // A done/length turn whose whole cycle streamed not one
                // character of answer text (a reasoning-only reply:
                // content empty, everything in thinking) is recorded with
                // the stop word `empty` instead of `done` — the silent
                // nothing-was-delivered family must be distinguishable
                // from a real answer in telemetry and /history, not just
                // cheaper to bill.
                let empty_final =
                    matches!(stop.as_str(), "done" | "length") && full_text.trim().is_empty();
                if let Some(tid) = turn_result.clone()
                    && let Some(mut t) = sh.store.get_turn(&tid).ok().flatten()
                {
                    t.stop = Some(if empty_final {
                        "empty".into()
                    } else {
                        stop.clone()
                    });
                    t.cost_usd = cost_usd;
                    t.tokens = tokens;
                    // The engine can finish a turn before the submit
                    // handshake recorded it as running: walk the record up
                    // so the finish always lands on a legal edge.
                    if t.status == TurnStatus::Submitted {
                        t.transition(TurnStatus::Running).ok();
                        sh.store.update_turn(&t).ok();
                    }
                    let next = match stop.as_str() {
                        "done" | "length" => Some(TurnStatus::Done),
                        "error" => Some(TurnStatus::Error),
                        "aborted" => Some(TurnStatus::Aborted),
                        _ => None,
                    };
                    if let Some(next) = next {
                        t.transition(next)
                            .map_err(|x| illegal_turn(t.status, x))
                            .ok();
                    }
                    if let Err(e) = sh.store.update_turn(&t) {
                        emit(AgentEvent::Error {
                            class: "internal".into(),
                            retryable: retryable_class("internal"),
                            message: format!("turn persist: {e}"),
                        });
                    }
                }
                // An ask outlives nothing: with its turn terminal, no
                // engine is blocked on the card's answer — waiting for
                // the card's TTL only parks the session in
                // `awaiting_approval`, during which inbound messages
                // would steer into a reply that no longer runs and
                // vanish (live finding, 2026-11-17: a `/stop` under an
                // open card silently swallowed the next prompt). Deny
                // the orphans now — same wording and settle path as a
                // late ask — so the boundary can close.
                let orphans: Vec<(ApprovalId, String, Arc<PortSession>)> = {
                    let mut g = st.lock();
                    g.live
                        .as_mut()
                        .map(|live| {
                            live.pending_asks
                                .drain()
                                .map(|(id, ask)| (id, ask, Arc::clone(&live.port)))
                                .collect()
                        })
                        .unwrap_or_default()
                };
                for (id, ask_id, port) in orphans {
                    let options = Runtime {
                        sh: Arc::clone(&sh),
                    }
                    .approval_options(id.as_str());
                    answer_ask(&port, ask_id, ApprovalDecision::Deny, &options)
                        .await
                        .ok();
                    sh.store
                        .decide_approval(&id, ApprovalStatus::Denied, ka_agent_core::now_ms())
                        .ok();
                    let mut rec = AuditRecord::new(
                        "runtime",
                        audit_actions::APPROVAL_DECIDE,
                        id.as_str(),
                        Some("deny: its turn already finished".into()),
                    )
                    .with_user(&who.username)
                    .with_role(&who.role);
                    let _ = sh.store.append_audit(&mut rec);
                    sh.emit(AgentEvent::ApprovalSettled {
                        id: id.as_str().to_string(),
                        status: format!("{:?}", ApprovalStatus::Denied),
                    });
                    emit(AgentEvent::Notice {
                        text: "ask auto-denied: its turn already finished (nothing to approve)"
                            .into(),
                    });
                }
                // Crash insurance (SEED §3.7): one prompt cycle can hold
                // several engine turns (auto-poke, verify) under a single
                // runtime turn, and the delivery boundary — `idle` — only
                // fires after the last one. From the first `turn_finished`
                // the answer so far is durable in the outbox: a crash or
                // restart mid-cycle redelivers it at startup instead of
                // losing turns the store already calls done while their
                // text lived only in the in-memory buffer. The rows are
                // cumulative — every finish rewrites them from the whole
                // buffered text — and `idle` still owns the actual
                // handoff: it re-pushes the final split before its
                // `FinalChunk` events go out, and the rows become `sent`
                // only through the delivering channel's own report
                // ([`handoff_chunk`]). A send that is refused goes to
                // `failed`, which the channel's retry pass redelivers
                // in-run. Private conversations write no rows (their
                // answers never outlive the session; delivery rides the
                // FinalChunk events only).
                if let Some(tid) = turn_result {
                    let silent = full_text.trim_start().starts_with("[SILENT]");
                    if !private && !silent && !full_text.trim().is_empty() {
                        for (i, chunk) in split_final_text(&full_text, FINAL_CHUNK_MAX)
                            .iter()
                            .enumerate()
                        {
                            let oc = OutboxChunk::new(tid.clone(), i as u32, chunk.clone());
                            sh.store.push_chunk(&oc).ok();
                        }
                    }
                }
                let (verdict, budget) = {
                    let mut g = st.lock();
                    g.budget.record(cost_usd, tokens, ka_agent_core::now_ms());
                    (g.budget.verdict(), g.budget.clone())
                };
                Runtime {
                    sh: Arc::clone(&sh),
                }
                .persist_budget(&who.username, &budget);
                let (ms, text) = {
                    let g = st.lock();
                    let live = g.live.as_ref();
                    (
                        live.and_then(|l| l.turn_started_at)
                            .map_or(0, |t| t.elapsed().as_millis() as u64),
                        turn_text(live.map(|l| l.live_text.as_str()).unwrap_or("")),
                    )
                };
                emit(AgentEvent::TurnFinished {
                    stop: stop.clone(),
                    cost_usd,
                    tokens,
                    ms,
                    text,
                });
                if verdict == BudgetVerdict::Exceeded {
                    let mut g = st.lock();
                    let from = g.session.status;
                    g.session
                        .transition(SessionStatus::Paused)
                        .map_err(|t| illegal_session(from, t))
                        .ok();
                    drop(g);
                    rt_persist_status(&sh, &st);
                    // Say it where it happened: this user's own surfaces.
                    emit(AgentEvent::Notice {
                        text: match budget.daily_usd_cap {
                            Some(cap) => format!(
                                "daily budget (${cap:.2}) reached — paused; /resume works once the \
                                 window rolls (tomorrow), or after you raise budgets.daily_usd"
                            ),
                            None => {
                                "daily token budget reached — paused; /resume works once the window \
                                 rolls (tomorrow), or after you raise budgets.daily_tokens"
                                    .to_string()
                            }
                        },
                    });
                }
                // A cycle can emit several `turn_finished` events (auto-poke,
                // verify): the first settles the status, the later ones only
                // refresh the cumulative usage.
                // B15b: a scheduled cycle ends here — restore the full
                // compile before the idle boundary can drain another
                // queued message against the lean one.
                if st
                    .lock()
                    .live
                    .as_ref()
                    .is_some_and(|l| is_scheduled(l.current_turn_source.as_deref()))
                    && let Err(e) = (Runtime {
                        sh: Arc::clone(&sh),
                    })
                    .refresh_compiled_memory_for(&who.username)
                {
                    emit(AgentEvent::Error {
                        class: "internal".into(),
                        retryable: retryable_class("internal"),
                        message: format!("memory restore: {e}"),
                    });
                }
                rt_maybe_idle(&sh, &st);
                // Another user may be waiting for a worker slot.
                Runtime {
                    sh: Arc::clone(&sh),
                }
                .spawn_drain();
                invariants::check_and_report(&sh, &st);
            }
            PortEvent::Idle => {
                // Delivery boundary (SEED.md §3.7): flush the buffered final
                // answer through the outbox, then drain the user's queue.
                let (text, turn_id, sid, private, source) = {
                    let mut g = st.lock();
                    let mut text = String::new();
                    let mut turn_id = None;
                    if let Some(live) = g.live.as_mut() {
                        text = std::mem::take(&mut live.live_text);
                        // The turn whose cycle this `idle` ends: the one the
                        // engine ran. A turn claimed after it (`current_turn`,
                        // row `submitted`) is still waiting at its contract
                        // lift, not in the engine: the text is the previous
                        // turn's, delivered under its own id.
                        turn_id = live
                            .engine_turn
                            .clone()
                            .or_else(|| live.current_turn.clone());
                    }
                    let private = g.session.private;
                    let sid = g.session.id.clone();
                    // The engine turn's own source (its origin row): the
                    // previous turn's while a newly claimed turn waits at
                    // its contract lift.
                    let source: Option<String> = g.live.as_ref().and_then(|l| {
                        l.engine_turn
                            .as_ref()
                            .and_then(|tid| sh.store.turn_origin(tid).ok().flatten())
                            .or_else(|| l.current_turn_source.clone())
                    });
                    (text, turn_id, sid, private, source)
                };
                // Stamp this boundary's events with the turn the engine
                // actually ran (and its origin), even if a newly claimed
                // turn is already waiting at its contract lift.
                let delivery = source.as_deref().and_then(|s| {
                    Runtime {
                        sh: Arc::clone(&sh),
                    }
                    .delivery_stamp(&who, s)
                });
                let stamp = delivery.as_deref().or(source.as_deref());
                let idle_turn = turn_id.as_ref().map(|t| t.as_str());
                let emit = |ev: AgentEvent| {
                    sh.emit_tagged(ev, idle_turn, stamp, private);
                };
                // `[SILENT]`: a scheduled turn with nothing to say delivers
                // nothing (the turn still finishes).
                let silent = text.trim_start().starts_with("[SILENT]");
                let scheduled = source.as_deref().is_some_and(|s| is_scheduled(Some(s)));
                let briefing = source.as_deref() == Some(crate::briefing::SOURCE);
                let settled_by_channel = channel_settles_outbox(source.as_deref());
                // The briefing's header travels with its answer, and a
                // silent one says so itself: a bare "☀ daily briefing" on a
                // quiet day would read like a lost message.
                let answered = !silent && !text.trim().is_empty();
                if briefing && scheduled {
                    let header = if silent {
                        "☀ daily briefing — nothing notable today"
                    } else if answered {
                        "☀ daily briefing"
                    } else {
                        ""
                    };
                    if !header.is_empty() {
                        emit(AgentEvent::Notice {
                            text: header.to_string(),
                        });
                    }
                }
                if answered && let Some(tid) = &turn_id {
                    if scheduled {
                        // Its streamed deltas were suppressed while it ran:
                        // deliver the whole answer once, here.
                        let mut whole = text.clone();
                        if !whole.ends_with('\n') {
                            whole.push('\n');
                        }
                        emit(AgentEvent::Delta { text: whole });
                    }
                    let parts = split_final_text(&text, FINAL_CHUNK_MAX);
                    for (i, chunk) in parts.iter().enumerate() {
                        // The outbox is the durable crash-recovery copy of
                        // the answer — a private conversation delivers
                        // through the FinalChunk events only.
                        if !private {
                            handoff_chunk(&sh, tid, i as u32, chunk, settled_by_channel);
                        }
                        let index = if parts.len() > 1 { i as u32 + 1 } else { 1 };
                        emit(AgentEvent::FinalChunk {
                            index,
                            turn: tid.as_str().to_string(),
                            text: chunk.clone(),
                            last: i + 1 == parts.len(),
                        });
                    }
                }
                // Episodic index (SEED.md §4.5): one user and one assistant
                // row per prompt cycle, at the delivery boundary. Private
                // conversations never enter it.
                if let (false, Some(tid)) = (private, &turn_id) {
                    let inbound = sh
                        .store
                        .get_turn(tid)
                        .ok()
                        .flatten()
                        .map(|t| t.inbound_text)
                        .unwrap_or_default();
                    sh.store.index_episode(&sid, tid, "user", &inbound).ok();
                    sh.store.index_episode(&sid, tid, "assistant", &text).ok();
                }
                // `idle` is a delivery boundary, not the end of the turn.
                let (turn_open, engine_turn) = {
                    let g = st.lock();
                    let status = g.session.status;
                    let live = g.live.as_ref();
                    let current = live.and_then(|l| l.current_turn.clone());
                    let engine_turn = live.and_then(|l| l.engine_turn.clone());
                    drop(g);
                    let open = match current {
                        Some(tid) => sh
                            .store
                            .get_turn(&tid)
                            .ok()
                            .flatten()
                            .is_some_and(|t| !t.status.is_terminal()),
                        None => status == SessionStatus::Running,
                    };
                    (open, engine_turn)
                };
                // A pending ask owns the boundary too: the engine is blocked
                // until its decision or TTL arrives.
                let ask_pending = st
                    .lock()
                    .live
                    .as_ref()
                    .is_some_and(|l| !l.pending_asks.is_empty());
                // The engine's own turn is over (its record terminal) or was
                // never recorded: it takes commands again. A turn claimed
                // after it and still at its contract lift is not in the
                // engine: this `idle` is the word that lift waits for.
                let engine_open = match &engine_turn {
                    Some(tid) => sh
                        .store
                        .get_turn(tid)
                        .ok()
                        .flatten()
                        .is_some_and(|t| !t.status.is_terminal()),
                    None => turn_open,
                };
                if !engine_open && let Some(live) = st.lock().live.as_mut() {
                    live.engine_idle = true;
                }
                // B15b: restore the full compile at the delivery boundary,
                // before any drain starts another turn.
                if scheduled
                    && let Err(e) = (Runtime {
                        sh: Arc::clone(&sh),
                    })
                    .refresh_compiled_memory_for(&who.username)
                {
                    emit(AgentEvent::Error {
                        class: "internal".into(),
                        retryable: retryable_class("internal"),
                        message: format!("memory restore: {e}"),
                    });
                }
                if !ask_pending && !turn_open {
                    // The turn that ended ran under this contract, when
                    // it ran under one: every turn start reconciles the
                    // engine's contract, so this is the ended turn's own.
                    // The next turn replaces or lifts it; until then the
                    // re-ask below is the same turn and keeps it.
                    let ended_contract = st.lock().live.as_ref().and_then(|l| l.contract.clone());
                    // A cycle that finished done/length without one
                    // character of answer text (reasoning-only reply:
                    // empty content, everything in thinking) used to end
                    // in total silence — the turn was done, nothing was
                    // delivered and nobody was told. The turn record
                    // carries stop `empty` (the finish handler rewrites
                    // it). Ask the model once more (every fresh prompt
                    // earns one nudge; a nudge turn never nudges again —
                    // that is the loop bound), and when the re-ask comes
                    // back empty too, deliver an explicit message through
                    // the hardened chunk pipeline — an outbox row plus
                    // a FinalChunk — never a bare Notice, which a
                    // surface with no known chat drops on the floor.
                    if text.trim().is_empty()
                        && let Some(tid) = &turn_id
                        && sh
                            .store
                            .get_turn(tid)
                            .ok()
                            .flatten()
                            .is_some_and(|t| t.stop.as_deref() == Some("empty"))
                        // F12: an `executing` plan's empty answer is the
                        // verify cycle's problem (its repair queue owns
                        // the re-feed); nudging too would double-feed
                        // the same failure. A `drafting` plan keeps the
                        // nudge — its capture has no other retry.
                        && !nudge_suppressed_for_plan(&sh, &st)
                    {
                        let turn_from_nudge =
                            st.lock().live.as_ref().is_some_and(|l| l.turn_from_nudge);
                        if !turn_from_nudge {
                            let nudge_source = source.clone().unwrap_or_else(|| "console".into());
                            emit(AgentEvent::Note {
                                text: "empty reply from the model — asking again".into(),
                            });
                            let item = ka_agent_core::QueueItem::new(
                                sid.clone(),
                                format!(
                                    "{NUDGE_PREFIX} Your last turn ended with no answer \
                                     text — only reasoning. Send the actual answer now, as \
                                     plain message text."
                                ),
                                &nudge_source,
                            )
                            // The re-ask is the same turn's: same bounds.
                            .confined(ended_contract);
                            if let Err(e) = sh.store.enqueue(&item) {
                                emit(AgentEvent::Error {
                                    class: "internal".into(),
                                    retryable: retryable_class("internal"),
                                    message: format!("nudge enqueue: {e}"),
                                });
                            }
                        } else {
                            // The re-ask failed too. Quote the model's
                            // last notes when it left any — the reasoning
                            // often carries the conclusion the answer
                            // never did.
                            let notes = {
                                let g = st.lock();
                                g.live
                                    .as_ref()
                                    .map(|l| thought_excerpt(&l.thought_tail))
                                    .unwrap_or_default()
                            };
                            let mut give_up = "⚠️ the model returned an empty answer \
                                               twice (reasoning only, no text was \
                                               delivered)."
                                .to_string();
                            if !notes.is_empty() {
                                give_up.push_str(&format!("\n\nIts last notes: “{notes}”"));
                            }
                            give_up.push_str("\n\n/retry or rephrase.");
                            if !private {
                                handoff_chunk(&sh, tid, 0, &give_up, settled_by_channel);
                            }
                            emit(AgentEvent::FinalChunk {
                                index: 1,
                                turn: tid.as_str().to_string(),
                                text: give_up,
                                last: true,
                            });
                        }
                    }
                    if super::delegate::delegates_live(&sh, &sid) {
                        // A delegate child keeps the session busy
                        // (`runtime/delegate.rs`): nothing drains into this
                        // engine while it works the workspace — two engines
                        // never do — and a plan's verify waits for the
                        // report turn that continues its cycle. The child's
                        // end wakes the pump (`delegate_boundary`).
                        let running = super::delegate::short_runs(&sh, &sid).join(", ");
                        emit(AgentEvent::Note {
                            text: format!(
                                "delegate {running} running — the session stays busy until it reports"
                            ),
                        });
                    } else {
                        // v4 F12 plan boundary: a `plan:<id>` turn either
                        // captures its answer into a drafting artifact or
                        // settles an executing one through the verify/repair
                        // cycle — before the drain, so a repair enqueued
                        // here starts in this same drain (single-writer
                        // untouched: the repair is an ordinary queued
                        // inbound).
                        plan_boundary(&sh, &who, &st, &text, turn_id.as_ref(), &sid).await;
                        drain_queue(&sh, &who, &st, true).await;
                    }
                }
                rt_maybe_idle(&sh, &st);
                invariants::check_and_report(&sh, &st);
            }
            PortEvent::Note(t) => {
                // A contract command's answer goes to whoever waits for
                // it; a drain that was parked on the command goes on.
                match super::contract::settle(&st, &t) {
                    None => emit(AgentEvent::Note { text: t }),
                    Some(Outcome::Answered) => {}
                    Some(Outcome::Resumed) => {
                        let loaded = st.lock().live.as_ref().and_then(|l| l.contract.clone());
                        if let Some(contract) = loaded {
                            super::contract::announce(&sh, None, &contract);
                        }
                        drain_queue(&sh, &who, &st, true).await;
                    }
                    Some(Outcome::Refused { item, why }) => {
                        super::contract::dropped(&sh, &item, &why);
                        drain_queue(&sh, &who, &st, true).await;
                    }
                }
            }
            // Engine notes the port types by their marker (ka v0.12).
            // The three session commands (`/diff`, `/context`, `/btw`)
            // answer here; the reply goes to the surface that asked.
            PortEvent::SideAnswer { text } => {
                let source = session_ops::take_source(&st, session_ops::SessionOp::Btw);
                sh.emit_from(
                    AgentEvent::Notice { text },
                    source.as_deref().or(turn_source.as_deref()),
                );
            }
            PortEvent::SessionDiff { summary } => {
                match session_ops::take_source(&st, session_ops::SessionOp::Diff) {
                    Some(source) => {
                        session_ops::reply_diff(&sh, &st, &source, summary).await;
                    }
                    None => emit(AgentEvent::Notice { text: summary }),
                }
            }
            PortEvent::ContextBreakdown { parts, window } => {
                let text = session_ops::render_context_breakdown(&parts, window);
                let source = session_ops::take_source(&st, session_ops::SessionOp::Context);
                sh.emit_from(
                    AgentEvent::Notice { text },
                    source.as_deref().or(turn_source.as_deref()),
                );
            }
            PortEvent::Recap { text } => session_ops::record_recap(&sh, &st, text),
            PortEvent::EngineError {
                class,
                message,
                retryable,
            } => {
                // A rate limit stamps the start so every status surface
                // shows the cooldown instead of a bare error (A6). The
                // class alone decides: by the time a report reaches the
                // runtime the engine has already spent its own backoff and
                // fallback hops and always reports `retryable: false`, so
                // keying on that flag never stamped anything. The next
                // settled turn clears it (TurnFinished).
                if class == "rate_limit" {
                    st.lock().throttled_since_ms = Some(ka_agent_core::now_ms());
                }
                // Safety-classifier refusals discard streamed partial text
                // upstream in `ka-engine`; clear `live_text` here too so
                // pre-refusal fragments never leak into outbox_chunks,
                // FinalChunk or episodes_fts on TurnFinished / Idle.
                if class == "protocol" && !retryable {
                    let lower = message.to_ascii_lowercase();
                    if lower.contains("safety classifier refused")
                        || lower.contains("content_policy_violation")
                        || lower.contains("content_filter")
                    {
                        let mut g = st.lock();
                        if let Some(live) = g.live.as_mut() {
                            live.live_text.clear();
                        }
                    }
                }
                emit(AgentEvent::Error {
                    class: class.clone(),
                    message: message.clone(),
                    retryable,
                });
                // The card carries the pause and the remedy itself (one
                // message per error): only the session's state changes here.
                if class == "auth" {
                    let mut g = st.lock();
                    let from = g.session.status;
                    g.session
                        .transition(SessionStatus::Paused)
                        .map_err(|t| illegal_session(from, t))
                        .ok();
                    drop(g);
                    rt_persist_status(&sh, &st);
                }
            }
            PortEvent::EngineClosed => {
                session_ops::clear_op(&st);
                let interrupted = { st.lock().live.as_ref().and_then(|l| l.current_turn.clone()) };
                if let Some(tid) = interrupted
                    && let Some(mut t) = sh.store.get_turn(&tid).ok().flatten()
                    && !t.status.is_terminal()
                {
                    t.transition(TurnStatus::Interrupted)
                        .map_err(|x| illegal_turn(t.status, x))
                        .ok();
                    sh.store.update_turn(&t).ok();
                }
                rt_on_engine_closed(&sh, &st, port.clone()).await;
                // B15b: the closed engine may have been mid-scheduled-turn
                // — put the full compile back (boot also self-heals).
                if st
                    .lock()
                    .live
                    .as_ref()
                    .is_some_and(|l| is_scheduled(l.current_turn_source.as_deref()))
                    && let Err(e) = (Runtime {
                        sh: Arc::clone(&sh),
                    })
                    .refresh_compiled_memory_for(&who.username)
                {
                    emit(AgentEvent::Error {
                        class: "internal".into(),
                        retryable: retryable_class("internal"),
                        message: format!("memory restore: {e}"),
                    });
                }
                invariants::check_and_report(&sh, &st);
            }
        }
    }
}

/// Bind the live session to its strand (what is known of it) and persist
/// the binding: the id and, once the file is on disk, its path — the next
/// open resumes by it and `ka-agent transcript` exports it.
fn bind_strand(
    sh: &Arc<Shared>,
    st: &UserHandle,
    emit: &impl Fn(AgentEvent),
    strand_id: Option<String>,
    strand_path: Option<String>,
) {
    let mut g = st.lock();
    if let Some(id) = strand_id {
        g.session.strand_id = Some(id);
    }
    if let Some(p) = strand_path {
        g.session.strand_path = Some(std::path::PathBuf::from(p));
    }
    g.session.updated_ms = ka_agent_core::now_ms();
    let snapshot = g.session.clone();
    drop(g);
    if let (Some(sid_ref), Some(path_ref)) = (&snapshot.strand_id, &snapshot.strand_path)
        && let Err(e) = sh.store.set_strand(&snapshot.id, sid_ref, path_ref)
    {
        emit(AgentEvent::Error {
            class: "internal".into(),
            retryable: retryable_class("internal"),
            message: format!("strand persist: {e}"),
        });
    }
}

/// The engine ask id carried by an approval (only `KaAsk` cards have one).
fn approval_ask_id(a: &Approval) -> String {
    match &a.kind {
        ApprovalKind::KaAsk { ask_id, .. } => ask_id.clone(),
        ApprovalKind::Intent { .. } => String::new(),
    }
}

/// Outcome of one plan verify run: the zero-token gate's shape (exit
/// word) with the raw exit code for the audit row and the capped output
/// for the repair prompt.
#[derive(Debug)]
enum VerifyOutcome {
    /// Exit 0 (output discarded — nothing to repair).
    Pass { exit: i32 },
    /// Non-zero exit, or the gate could not run (spawn error, timeout).
    Fail {
        output: String,
        exit: Option<i32>,
        why: String,
    },
}

/// The `plan:<id>` source family (v4 F12): the plan id a turn belongs to.
fn plan_source(source: Option<&str>) -> Option<String> {
    source
        .and_then(|s| s.strip_prefix("plan:"))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// The v4 F12 plan boundary, run inside `Idle` before the queue drain:
/// a `plan:<id>` turn either captures its answer into a `drafting`
/// artifact or settles an `executing` one through the verify/repair
/// cycle. Anything else (a plan another user owns, an unknown id) is a
/// no-op: the turn's answer still delivers as ordinary chat output.
async fn plan_boundary(
    sh: &Arc<Shared>,
    who: &Principal,
    st: &UserHandle,
    text: &str,
    turn_id: Option<&TurnId>,
    sid: &SessionId,
) {
    let source = st
        .lock()
        .live
        .as_ref()
        .and_then(|l| l.current_turn_source.clone());
    let Some(plan_id) = plan_source(source.as_deref()) else {
        return;
    };
    let Ok(Some(plan)) = sh.store.get_plan(&plan_id) else {
        return;
    };
    // The artifact belongs to its owner: a repair or capture never
    // lands on another user's plan.
    if plan.username != who.username {
        return;
    }
    match plan.status {
        PlanStatus::Drafting => plan_capture(sh, &plan, text, source.as_deref().unwrap_or("")),
        PlanStatus::Executing => {
            // The repair queues into the *live* session (where the
            // cycle's drain runs), not the plan's creation session.
            plan_verify_cycle(
                sh,
                who,
                st,
                &plan,
                turn_id,
                sid,
                source.as_deref().unwrap_or(""),
            )
            .await;
        }
        _ => {}
    }
}

/// Lift every `Verify:` line out of a captured plan body into the verify
/// column — the last one wins. `` `cmd` `` is unwrapped; `Verify: none`
/// (or a bare `Verify:`) records no gate.
fn split_verify_lines(body: &str) -> (String, Option<String>) {
    let mut verify: Option<String> = None;
    let mut kept: Vec<&str> = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        let rest = trimmed
            .strip_prefix("Verify:")
            .or_else(|| trimmed.strip_prefix("verify:"));
        match rest {
            Some(rest) => {
                let cmd = rest.trim().trim_matches('`').trim();
                verify =
                    (!cmd.is_empty() && !cmd.eq_ignore_ascii_case("none")).then(|| cmd.to_string());
            }
            None => kept.push(line),
        }
    }
    (kept.join("\n").trim().to_string(), verify)
}

/// Capture (v4 F12): the finished `plan:<id>` turn's whole cycle text
/// becomes the body of its `drafting` plan, the `Verify:` line lifts
/// into the column, and the row flips to `draft` (approval arms the
/// gate from here). An empty answer writes nothing — the empty-answer
/// nudge's re-ask (same source) appends instead; a still-empty cycle
/// stays `drafting` with the nudge's own notice.
fn plan_capture(sh: &Arc<Shared>, plan: &PlanRow, text: &str, source: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let emit = |ev: AgentEvent| sh.emit_from(ev, Some(source));
    let combined = if plan.body.trim().is_empty() {
        trimmed.to_string()
    } else {
        format!("{}\n\n{trimmed}", plan.body.trim_end())
    };
    let (body, verify) = split_verify_lines(&combined);
    if let Err(e) = sh.store.set_plan_body(&plan.id, &body) {
        emit(AgentEvent::Error {
            class: "internal".into(),
            retryable: retryable_class("internal"),
            message: format!("plan capture: {e}"),
        });
        return;
    }
    if let Some(v) = verify.as_deref()
        && let Err(e) = sh.store.set_plan_verify(&plan.id, Some(v))
    {
        emit(AgentEvent::Error {
            class: "internal".into(),
            retryable: retryable_class("internal"),
            message: format!("plan capture: {e}"),
        });
        return;
    }
    match sh
        .store
        .transition_plan(&plan.id, PlanStatus::Drafting, PlanStatus::Draft)
    {
        Ok(()) => {
            let armed = verify
                .as_deref()
                .map(|v| format!("verify `{v}` unarmed until /plan approve"))
                .unwrap_or_else(|| "no verify line — runs gateless".into());
            emit(AgentEvent::Notice {
                text: format!(
                    "plan {} captured as a draft — {armed}",
                    ka_agent_core::ids::short_id(&plan.id)
                ),
            });
        }
        Err(e) => emit(AgentEvent::Error {
            class: "internal".into(),
            retryable: retryable_class("internal"),
            message: format!("plan capture: {e}"),
        }),
    }
}

/// Which finished turns owe a verify gate run: everything except the
/// engine-failure family — a turn ending `error`/`aborted`/`interrupted`
/// runs no gate and auto-submits nothing (SEED §7.3). `empty` is a
/// done-family stop (the model said nothing): the gate is still the
/// authority on done-ness.
fn plan_turn_gates(stop: Option<&str>) -> bool {
    !matches!(stop, Some("error") | Some("aborted") | Some("interrupted"))
}

/// Whether the empty-answer nudge must stand down for this cycle: an
/// `executing` plan's re-feed belongs to its repair queue (nudging too
/// would double-feed the same failure); a `drafting` plan keeps the
/// nudge — its capture has no other retry.
fn nudge_suppressed_for_plan(sh: &Arc<Shared>, st: &UserHandle) -> bool {
    st.lock()
        .live
        .as_ref()
        .and_then(|l| l.current_turn_source.as_deref())
        .and_then(|s| plan_source(Some(s)))
        .is_some_and(|id| {
            sh.store
                .get_plan(&id)
                .ok()
                .flatten()
                .is_some_and(|p| p.status == PlanStatus::Executing)
        })
}

/// Verify/repair (v4 F12): a gate-eligible turn of an `executing` plan
/// runs its verify gate — `sh -c`, the session workspace, 30 s ceiling,
/// capped output, `spawn_blocking`-wrapped so this async `drive` task
/// never blocks. Pass (or no verify at all) settles `done`; a failure
/// spends one repair iteration and enqueues exactly one follow-up turn
/// whose gate output rides the `<gate-output>` envelope; at the cap the
/// plan settles `failed`.
async fn plan_verify_cycle(
    sh: &Arc<Shared>,
    who: &Principal,
    st: &UserHandle,
    plan: &PlanRow,
    turn_id: Option<&TurnId>,
    sid: &SessionId,
    source: &str,
) {
    let emit = |ev: AgentEvent| sh.emit_from(ev, Some(source));
    let clean = turn_id
        .and_then(|tid| sh.store.get_turn(tid).ok().flatten())
        .is_some_and(|t| plan_turn_gates(t.stop.as_deref()));
    if !clean {
        return;
    }
    // Gateless approved plan: a clean turn is the whole check.
    let Some(gate) = plan.verify.clone() else {
        match sh
            .store
            .transition_plan(&plan.id, PlanStatus::Executing, PlanStatus::Done)
        {
            Ok(()) => emit(AgentEvent::Notice {
                text: format!(
                    "plan {} done — clean turn, no verify command",
                    ka_agent_core::ids::short_id(&plan.id)
                ),
            }),
            Err(e) => emit(AgentEvent::Error {
                class: "internal".into(),
                retryable: retryable_class("internal"),
                message: format!("plan settle: {e}"),
            }),
        }
        return;
    };
    let workspace = Runtime { sh: Arc::clone(sh) }.workspace_for(who);
    let run = move || run_verify_gate(&gate, &workspace);
    let outcome = match tokio::task::spawn_blocking(run).await {
        Ok(outcome) => outcome,
        Err(e) => VerifyOutcome::Fail {
            output: String::new(),
            exit: None,
            why: format!("gate task: {e}"),
        },
    };
    // Every gate execution lands an audit row — outcome and exit — a
    // local shell exactly like a cron gate (README's intents rule stays
    // scoped to external writes).
    let (word, outcome_detail) = match &outcome {
        VerifyOutcome::Pass { exit } => ("pass", format!("exit {exit}")),
        VerifyOutcome::Fail { exit, why, .. } => (
            "fail",
            match exit {
                Some(code) => format!("exit {code}: {why}"),
                None => why.clone(),
            },
        ),
    };
    let mut rec = AuditRecord::new(
        "runtime",
        audit_actions::PLAN_VERIFY,
        &plan.id,
        Some(format!(
            "{word}; repair {}/{}; {outcome_detail}",
            plan.iterations, plan.max_iterations
        )),
    )
    .with_user(&who.username)
    .with_role(&who.role);
    let _ = sh.store.append_audit(&mut rec);
    match outcome {
        VerifyOutcome::Pass { .. } => {
            match sh
                .store
                .transition_plan(&plan.id, PlanStatus::Executing, PlanStatus::Done)
            {
                Ok(()) => emit(AgentEvent::Notice {
                    text: format!(
                        "plan {} done — verify passed",
                        ka_agent_core::ids::short_id(&plan.id)
                    ),
                }),
                Err(e) => emit(AgentEvent::Error {
                    class: "internal".into(),
                    retryable: retryable_class("internal"),
                    message: format!("plan settle: {e}"),
                }),
            }
        }
        VerifyOutcome::Fail { output, why, .. } => {
            // The gate ran for up to 30 s: an inbound message may have
            // claimed the cycle in the meantime. Never race a live turn
            // (SEED §7.3 — the runtime does not auto-submit into a
            // running cycle); the plan stays `executing` and the
            // operator re-runs it.
            let boundary_taken = st.lock().live.as_ref().is_some_and(|l| {
                !l.pending_asks.is_empty()
                    || l.current_turn
                        .as_ref()
                        .and_then(|tid| sh.store.get_turn(tid).ok().flatten())
                        .is_some_and(|t| !t.status.is_terminal())
            });
            if boundary_taken {
                return;
            }
            // The cron budget check gates each repair: a window with
            // nothing left stays `executing` for the operator to re-run.
            if (Runtime { sh: Arc::clone(sh) }).budget_verdict_for(&who.username)
                == ka_agent_core::BudgetVerdict::Exceeded
            {
                emit(AgentEvent::Notice {
                    text: format!(
                        "plan {}: verify failed ({why}) — repair deferred, today's budget is reached",
                        ka_agent_core::ids::short_id(&plan.id)
                    ),
                });
                return;
            }
            match sh.store.bump_plan_iteration(&plan.id) {
                Ok(spent) => {
                    let shown = if output.trim().is_empty() {
                        why.clone()
                    } else {
                        output
                    };
                    let prompt = format!(
                        "The verify gate of plan {} failed (repair {}/{}). Make the \
                         workspace pass the gate, then summarize what you changed.\n\n\
                         <plan>\n{}\n</plan>\n\n<gate-output>\n{}\n</gate-output>",
                        plan.id,
                        spent,
                        plan.max_iterations,
                        plan.body,
                        shown.trim_end()
                    );
                    let item = ka_agent_core::QueueItem::new(sid.clone(), prompt, source);
                    match sh.store.enqueue(&item) {
                        Ok(()) => emit(AgentEvent::Notice {
                            text: format!(
                                "plan {}: verify failed ({why}) — repair {spent}/{} queued",
                                ka_agent_core::ids::short_id(&plan.id),
                                plan.max_iterations
                            ),
                        }),
                        Err(e) => emit(AgentEvent::Error {
                            class: "internal".into(),
                            retryable: retryable_class("internal"),
                            message: format!("plan repair enqueue: {e}"),
                        }),
                    }
                }
                // At the cap (or the plan settled underneath us).
                Err(e) => match sh.store.transition_plan(
                    &plan.id,
                    PlanStatus::Executing,
                    PlanStatus::Failed,
                ) {
                    Ok(()) => emit(AgentEvent::Notice {
                        text: format!(
                            "plan {} failed after {} repair(s) — verify: {why} ({e})",
                            ka_agent_core::ids::short_id(&plan.id),
                            plan.iterations
                        ),
                    }),
                    Err(settle) => emit(AgentEvent::Error {
                        class: "internal".into(),
                        retryable: retryable_class("internal"),
                        message: format!("plan settle: {settle}"),
                    }),
                },
            }
        }
    }
}

/// Run one plan verify gate: `sh -c <gate>` (Windows `cmd /C`) in the
/// session workspace, 30 s ceiling (the whole process tree is killed),
/// stdout+stderr capped at 4 KiB — the `run_gate` shape, sync so it can
/// sit in `spawn_blocking`. Blocks the calling thread; never call from
/// the drive task directly.
fn run_verify_gate(gate: &str, workspace: &std::path::Path) -> VerifyOutcome {
    run_verify_gate_within(gate, workspace, GATE_TIMEOUT)
}

/// [`run_verify_gate`] with the ceiling made explicit (the tests inject a
/// short one).
fn run_verify_gate_within(
    gate: &str,
    workspace: &std::path::Path,
    timeout: std::time::Duration,
) -> VerifyOutcome {
    match run_shell_gate(gate, workspace, timeout) {
        ShellGate::Exited {
            status,
            stdout,
            stderr,
        } => {
            let output: String = format!("{stdout}{stderr}").chars().take(4096).collect();
            let code = status.code();
            if status.success() {
                VerifyOutcome::Pass {
                    exit: code.unwrap_or(0),
                }
            } else {
                VerifyOutcome::Fail {
                    output,
                    exit: code,
                    why: format!(
                        "gate `{gate}` exited {}",
                        code.map(|c| c.to_string())
                            .unwrap_or_else(|| "by signal".into())
                    ),
                }
            }
        }
        ShellGate::Failed(why) => VerifyOutcome::Fail {
            output: String::new(),
            exit: None,
            why,
        },
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{TurnAnnouncements, without_zero_estimate};

    #[test]
    fn a_zero_cost_estimate_is_dropped_from_the_card_text() {
        assert_eq!(
            without_zero_estimate(
                "run `ls`? (rough est. ≈ $0.000 — pricing is per-Mtok catalog data)".into()
            ),
            "run `ls`?"
        );
        let priced = "run `ls`? (rough est. ≈ $0.012 — pricing is per-Mtok catalog data)";
        assert_eq!(without_zero_estimate(priced.into()), priced);
        assert_eq!(
            without_zero_estimate(
                "plan mode: run `touch x`? (build with /build) (rough est. ≈ $0.000 — pricing is per-Mtok catalog data)".into()
            ),
            "plan mode: run `touch x`? (build with /build)"
        );
    }

    #[test]
    fn verify_line_lifts_out_of_the_body() {
        let body = "# Plan\n1. step\nVerify: `cargo test -q`\n2. more";
        let (body, verify) = super::split_verify_lines(body);
        assert_eq!(body, "# Plan\n1. step\n2. more");
        assert_eq!(verify.as_deref(), Some("cargo test -q"));
        // `none` records no gate; last one wins.
        let (body, verify) = super::split_verify_lines("Verify: a\nb\nverify: none");
        assert_eq!(body, "b");
        assert_eq!(verify, None);
        let (_, verify) = super::split_verify_lines("a\nverify: none\nVerify: `true`");
        assert_eq!(verify.as_deref(), Some("true"));
        // No line, no gate — and the body passes through untouched.
        let (body, verify) = super::split_verify_lines("just steps");
        assert_eq!(body, "just steps");
        assert_eq!(verify, None);
    }

    #[test]
    fn plan_source_parses_the_family() {
        assert_eq!(
            super::plan_source(Some("plan:plan_ab-12")),
            Some("plan_ab-12".to_string())
        );
        assert_eq!(super::plan_source(Some("cron")), None);
        assert_eq!(super::plan_source(Some("plan:")), None);
        assert_eq!(super::plan_source(None), None);
    }

    #[test]
    fn gate_runs_on_everything_but_engine_failures() {
        assert!(super::plan_turn_gates(Some("done")));
        assert!(super::plan_turn_gates(Some("length")));
        assert!(super::plan_turn_gates(Some("empty")));
        assert!(!super::plan_turn_gates(Some("error")));
        assert!(!super::plan_turn_gates(Some("aborted")));
        assert!(!super::plan_turn_gates(Some("interrupted")));
        assert!(super::plan_turn_gates(None));
    }

    #[test]
    fn verify_gate_runs_and_reports_exits() {
        let ws = std::env::temp_dir();
        match super::run_verify_gate("echo ok", &ws) {
            super::VerifyOutcome::Pass { exit } => {
                assert_eq!(exit, 0);
            }
            other => panic!("expected pass, got {other:?}"),
        }
        match super::run_verify_gate("echo bad >&2; exit 3", &ws) {
            super::VerifyOutcome::Fail { output, exit, .. } => {
                assert_eq!(exit, Some(3));
                assert!(output.contains("bad"), "{output}");
            }
            other => panic!("expected fail, got {other:?}"),
        }
    }

    #[test]
    fn a_card_for_an_ask_with_its_own_options_names_them() {
        let options = ["a", "b", "c", "decline"].map(String::from).to_vec();
        let shown = super::ask_with_options("Which one?", &options);
        assert!(
            shown.starts_with("Which one?\noptions: a · b · c · decline"),
            "{shown}"
        );
        assert!(shown.contains("allow answers “a”"), "{shown}");
        assert!(shown.contains("deny answers “decline”"), "{shown}");
        // An ask that offers nothing gets no affordance it cannot keep.
        assert_eq!(super::ask_with_options("Anything?", &[]), "Anything?");
    }

    #[cfg(unix)]
    #[test]
    fn a_verify_gate_past_its_ceiling_times_out() {
        let ws = std::env::temp_dir();
        let short = std::time::Duration::from_millis(300);
        match super::run_verify_gate_within("sleep 30", &ws, short) {
            super::VerifyOutcome::Fail { why, exit, .. } => {
                assert_eq!(why, "timed out after 300ms");
                assert_eq!(exit, None);
            }
            other => panic!("expected a timeout, got {other:?}"),
        }
    }

    #[test]
    fn an_ask_without_a_command_belongs_to_the_tool_that_asked() {
        // One response, two calls: the engine starts both, then asks for
        // the first — the latest call started is the bash one.
        let mut started = std::collections::HashMap::new();
        let mut calls = std::collections::HashMap::new();
        started.insert("c1".to_string(), std::time::Instant::now());
        calls.insert("c1".to_string(), ("kagent__delegate".into(), String::new()));
        std::thread::sleep(std::time::Duration::from_millis(2));
        started.insert("c2".to_string(), std::time::Instant::now());
        calls.insert("c2".to_string(), ("bash".into(), "echo hi > f".into()));
        let latest = Some(("bash".to_string(), "echo hi > f".to_string()));
        assert_eq!(
            super::call_behind("run ``?", latest.clone(), &started, &calls),
            Some(("kagent__delegate".to_string(), String::new()))
        );
        // A question with its own command is bash's: the latest call.
        assert_eq!(
            super::call_behind("run `echo hi > f`?", latest.clone(), &started, &calls),
            latest
        );
        // Nothing in flight (a session guard after the calls): as before.
        started.clear();
        calls.clear();
        assert_eq!(
            super::call_behind("run ``?", latest.clone(), &started, &calls),
            latest
        );
    }

    #[test]
    fn one_announcement_per_runtime_turn() {
        let mut announcements = TurnAnnouncements::default();
        assert!(announcements.admit("t1"));
        assert!(
            !announcements.admit("t1"),
            "a repeated start inside the same submit→idle cycle (auto-poke, verify) is not a new turn"
        );
        assert!(
            announcements.admit("t2"),
            "the next runtime turn carries a new recorded id"
        );
        assert!(!announcements.admit("t2"));
    }

    #[test]
    fn an_unclaimed_start_is_announced_only_once() {
        let mut announcements = TurnAnnouncements::default();
        assert!(
            announcements.admit(""),
            "no recorded turn yet: the surface still gets one reset"
        );
        assert!(
            !announcements.admit(""),
            "a second start without a recorded turn must not reset again"
        );
        assert!(announcements.admit("t1"));
    }
}

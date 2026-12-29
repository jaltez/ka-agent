//! One serde event model for everything the runtime tells a surface.
//!
//! Every outbound occurrence is an [`AgentEvent`] wrapped in a sequenced
//! [`Envelope`]; surfaces implement one method ([`crate::surface::Surface::emit`])
//! and pick the variants they render. `Hello` and `Reply` are per-connection
//! events synthesized by attach servers — the runtime never emits them.

use serde::{Deserialize, Serialize};

use crate::status::StatusReport;

/// One plan/todo item as the engine reports it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlanItem {
    pub text: String,
    pub state: String,
}

/// Everything the runtime can tell a surface, serde-tagged `"ev"`
/// (snake_case) — one JSON object per line on every wire (NDJSON attach,
/// SSE, the ring replay).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "ev", rename_all = "snake_case")]
pub enum AgentEvent {
    /// First event on an attach connection (per-connection; never
    /// broadcast).
    Hello { report: Box<StatusReport> },
    /// A router reply for one client (per-connection; never broadcast).
    Reply { text: String },
    /// An inbound message accepted from any channel (for cross-channel
    /// transcripts).
    Inbound { source: String, text: String },
    /// A prompt cycle started: the turn id (may be empty when the engine
    /// reports the start before the submit handshake records one) and who
    /// started it (`console`, `telegram`, `cron`, …).
    TurnStarted { turn: String, source: String },
    /// Streamed assistant text.
    Delta { text: String },
    /// Streamed reasoning. The runtime does not buffer it into the final
    /// answer; surfaces may drop it.
    Thought { text: String },
    /// A tool call began.
    ToolStarted {
        id: String,
        tool: String,
        detail: String,
    },
    /// A tool call finished; `error` is the first line of its output when
    /// the call failed, and `output` is a bounded excerpt of what a
    /// successful call printed (surfaces show it on demand, dim).
    ToolFinished {
        id: String,
        tool: String,
        ok: bool,
        ms: u64,
        error: Option<String>,
        output: Option<String>,
    },
    /// The model's live plan (whole-list replacement).
    Plan { items: Vec<PlanItem> },
    /// Context meter (emitted only when the integer percentage changes).
    Context { used: u64, window: u64 },
    /// A context digest (compaction) started (`done: false`) or finished.
    Compacting { done: bool },
    /// In-turn progress or diagnostics; a surface may fold or drop these.
    Note { text: String },
    /// A message the operator must receive as its own message (reminders,
    /// cron output, pauses, recovery, queue state).
    Notice { text: String },
    /// A reminder fired (a notification, never a model turn).
    Reminder { id: String, text: String },
    /// A new approval is pending; render the card.
    Approval {
        id: String,
        question: String,
        detail: Option<String>,
        options: Vec<String>,
        expires_at_ms: i64,
    },
    /// A pending approval settled (decision, expiry or cancellation).
    ApprovalSettled { id: String, status: String },
    /// The model proposed a memory (`memory_propose`): offer the operator
    /// a one-tap keep/discard.
    MemoryProposal { id: String, text: String },
    /// The model proposed a skill; offer accept/reject.
    SkillProposal {
        id: String,
        name: String,
        description: String,
    },
    /// A file for the operator.
    File {
        path: String,
        name: String,
        caption: String,
    },
    /// One chunk of the final answer at the `idle` delivery boundary.
    /// `turn` names the outbox row the chunk came from, so a surface
    /// that fails to deliver it can requeue exactly that row. `last` marks
    /// the answer's final chunk so surfaces can release per-turn state.
    FinalChunk {
        index: u32,
        turn: String,
        text: String,
        #[serde(default)]
        last: bool,
    },
    /// The turn settled. `text` is the final answer capped at 4 KiB.
    TurnFinished {
        stop: String,
        cost_usd: f64,
        tokens: u64,
        ms: u64,
        text: String,
    },
    /// A scheduled job's run settled.
    CronFinished { id: String, status: String },
    /// How deep the durable queue is after an enqueue.
    Queue { depth: u32 },
    /// Model/mode/effort changed (any field may be absent).
    Settings {
        model: Option<String>,
        mode: Option<String>,
        effort: Option<String>,
        /// Set when the privacy kind of the live session changed: a
        /// private (incognito) conversation started or ended.
        #[serde(default)]
        private: Option<bool>,
    },
    /// The session's status moved.
    Session { status: String },
    /// Engine-level error (class + human message); presentation only.
    /// `retryable` marks transient classes worth a manual ↻ Retry.
    Error {
        class: String,
        message: String,
        #[serde(default)]
        retryable: bool,
    },
}

/// One sequenced event on the wire: a monotonically increasing `seq`
/// (per runtime, starting at 1) and the wall clock it was emitted at.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Envelope {
    pub seq: u64,
    pub at_ms: i64,
    /// Who the event belongs to (`telegram:<uid>`, `console`, `cron`, …).
    /// Surfaces with per-identity delivery route a turn's replies to its
    /// originating chat; `None` marks an admin-only event (approval cards,
    /// memory proposals).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The event belongs to a private (incognito) conversation: what it
    /// carries may reach the operator's own live surfaces and nothing
    /// else — no hook runs on it. Off (and off the wire) on every other
    /// envelope.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub private: bool,
    /// The turn the event belongs to, stamped with the source on every
    /// event a live turn produces — so a line that carries none of its
    /// own (an error report) still names the turn in a journal.
    /// Unset (and off the wire) outside a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    #[serde(flatten)]
    pub ev: AgentEvent,
}

impl Envelope {
    /// Wrap `ev` with the given sequence number and `now` as `at_ms`.
    pub fn new(seq: u64, ev: AgentEvent) -> Self {
        Self {
            seq,
            at_ms: ka_agent_core::now_ms(),
            source: None,
            private: false,
            turn: None,
            ev,
        }
    }

    /// The same envelope stamped with the source it belongs to.
    pub fn from(seq: u64, ev: AgentEvent, source: Option<&str>) -> Self {
        Self {
            seq,
            at_ms: ka_agent_core::now_ms(),
            source: source.map(str::to_string),
            private: false,
            turn: None,
            ev,
        }
    }

    /// The same envelope, marked as belonging (or not) to a private
    /// conversation.
    pub fn private(mut self, private: bool) -> Self {
        self.private = private;
        self
    }

    /// The same envelope, stamped with the turn it belongs to.
    pub fn turn(mut self, turn: Option<&str>) -> Self {
        self.turn = turn.map(str::to_string);
        self
    }
}

/// Cap for [`AgentEvent::TurnFinished`] text.
pub const TURN_TEXT_MAX: usize = 4096;

/// A turn's final text as carried by [`AgentEvent::TurnFinished`] (capped
/// at 4 KiB on a char boundary).
pub fn turn_text(text: &str) -> String {
    ka_agent_core::outbox::truncate_at_char(text, TURN_TEXT_MAX).to_string()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn envelopes_serialize_with_snake_case_tag_and_flattened_payload() {
        let env = Envelope::new(7, AgentEvent::Delta { text: "hi".into() });
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"seq": 7, "at_ms": env.at_ms, "ev": "delta", "text": "hi"})
        );
        let back: Envelope = serde_json::from_value(v).unwrap();
        assert_eq!(back, env);
    }

    #[test]
    fn the_turn_stamp_rides_the_wire_only_when_set() {
        let unstamped = Envelope::new(1, AgentEvent::Note { text: "n".into() });
        assert_eq!(unstamped.turn, None);
        assert!(
            serde_json::to_value(&unstamped)
                .unwrap()
                .get("turn")
                .is_none(),
            "an event outside a turn keeps today's wire shape"
        );
        let stamped = Envelope::from(2, AgentEvent::Note { text: "n".into() }, Some("console"))
            .turn(Some("01J8TURN"));
        let wire = serde_json::to_value(&stamped).unwrap();
        assert_eq!(wire["turn"], "01J8TURN");
        assert_eq!(serde_json::from_value::<Envelope>(wire).unwrap(), stamped);
    }

    #[test]
    fn turn_text_caps_at_4k_bytes_on_a_char_boundary() {
        let long = "α".repeat(5000);
        assert!(turn_text(&long).len() <= TURN_TEXT_MAX);
        assert!(turn_text(&long).chars().all(|c| c == 'α'));
        assert_eq!(turn_text("short"), "short");
    }
}

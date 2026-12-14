//! The durable inbound queue (SEED.md §3.8, gap G4 mitigation): ka drops
//! prompts that arrive mid-cycle, so Ka Agent queues every message that is
//! not submittable right now and drains one per `idle`.

use serde::{Deserialize, Serialize};

use crate::ids::{QueueId, SessionId};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueItem {
    pub id: QueueId,
    pub session: SessionId,
    pub text: String,
    pub source: String,
    pub enqueued_ms: i64,
    /// Set when the item became a turn (submitted or interrupted).
    pub turned: Option<crate::ids::TurnId>,
    /// The tool narrowing the queued message must run with — a cron fire's
    /// `tools`, re-clamped against the role when it drains. `None` = the
    /// message never asked to narrow.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// The contract the queued message's turn runs under — a cron fire's
    /// own, kept however long it waits. `None` = no contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<crate::TaskContract>,
}

impl QueueItem {
    pub fn new(session: SessionId, text: String, source: &str) -> Self {
        Self {
            id: QueueId::generate(),
            session,
            text,
            source: source.to_string(),
            enqueued_ms: crate::now_ms(),
            turned: None,
            tools: None,
            contract: None,
        }
    }

    /// The same message with the tool allowlist its turn must keep, however
    /// long it waits in the queue.
    pub fn narrowed(mut self, tools: Option<Vec<String>>) -> Self {
        self.tools = tools;
        self
    }

    /// The same message under a task contract.
    pub fn confined(mut self, contract: Option<crate::TaskContract>) -> Self {
        self.contract = contract;
        self
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    #[test]
    fn queue_item_fields() {
        let q = super::QueueItem::new(
            crate::ids::SessionId::generate(),
            "later".into(),
            "telegram:123",
        );
        assert!(q.id.0.starts_with("q_"));
        assert_eq!(q.source, "telegram:123");
        assert!(q.turned.is_none());
        assert!(q.tools.is_none());
        assert!(q.contract.is_none());
        let confined = super::QueueItem::new(q.session, "x".into(), "cron").confined(Some(
            crate::TaskContract::new("job", &["a.rs".to_string()], &[], &[]).unwrap(),
        ));
        let back: super::QueueItem =
            serde_json::from_str(&serde_json::to_string(&confined).unwrap()).unwrap();
        assert_eq!(back.contract, confined.contract);
        // A row written before the field existed loads without one.
        let old: super::QueueItem = serde_json::from_str(
            r#"{"id":"q_1","session":"s_1","text":"x","source":"cron","enqueued_ms":1,"turned":null}"#,
        )
        .unwrap();
        assert!(old.contract.is_none());
    }

    #[test]
    fn a_narrowed_item_keeps_its_empty_allowlist() {
        // An empty list is a real narrowing (no tools), not "anything goes".
        let q = super::QueueItem::new(crate::ids::SessionId::generate(), "later".into(), "cron")
            .narrowed(Some(Vec::new()));
        assert_eq!(q.tools, Some(Vec::new()));
        assert!(
            super::QueueItem::new(q.session, "x".into(), "cron")
                .narrowed(None)
                .tools
                .is_none()
        );
    }
}

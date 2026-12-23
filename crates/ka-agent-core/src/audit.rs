//! Audit records (SEED.md §8.7). Append-only; the hash chain is computed by
//! the store, which owns serialization and hashing. This type stays pure
//! data.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditRecord {
    /// 1-based sequence, assigned by the store.
    pub seq: i64,
    pub at_ms: i64,
    /// `operator`, `telegram:<user_id>`, `system`, `runtime`.
    pub actor: String,
    /// Dotted action name, e.g. `approval.decide`, `session.new`,
    /// `memory.accept`, `worker.restart`.
    pub action: String,
    /// Free-form subject (ids, tool names). Never secrets.
    pub subject: String,
    pub detail: Option<String>,
    /// The role the acting subject belonged to (`admin` for local
    /// surfaces and every row that predates roles). Stored beside the
    /// chain, not hashed into it, so pre-RBAC rows keep verifying.
    #[serde(default = "crate::admin_role")]
    pub role: String,
    /// The user the acting subject was (`operator` for local surfaces and
    /// every row that predates users). Also beside the chain.
    #[serde(default = "crate::operator_user")]
    pub username: String,
    /// Hash chain: `hash = sha256(prev_hash || canonical-json(record))`.
    /// Computed by the store; empty until persisted.
    pub prev_hash: String,
    pub hash: String,
}

impl AuditRecord {
    /// New pending record; seq/prev_hash/hash are filled by the store.
    pub fn new(actor: &str, action: &str, subject: &str, detail: Option<String>) -> Self {
        Self {
            seq: 0,
            at_ms: crate::now_ms(),
            actor: actor.to_string(),
            action: action.to_string(),
            subject: subject.to_string(),
            detail,
            role: crate::ADMIN_ROLE.to_string(),
            username: crate::OPERATOR_USER.to_string(),
            prev_hash: String::new(),
            hash: String::new(),
        }
    }

    /// Stamp the acting user (beside the hash chain, exactly like `role`:
    /// rows written before users existed keep verifying unchanged).
    pub fn with_user(mut self, username: &str) -> Self {
        self.username = username.to_string();
        self
    }

    /// Stamp the acting role.
    pub fn with_role(mut self, role: &str) -> Self {
        self.role = role.to_string();
        self
    }
}

/// The audit chain as last verified: every record links to the one
/// before it (how many), or the first one that does not (its seq, and
/// why — a hash mismatch, or a `prev_hash` that links elsewhere).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AuditChain {
    Intact { records: usize },
    Broken { seq: i64, why: String },
}

/// Actions worth auditing, as constants to avoid string drift.
pub mod actions {
    pub const SESSION_NEW: &str = "session.new";
    pub const SESSION_RESUME: &str = "session.resume";
    pub const MODE_SET: &str = "mode.set";
    pub const APPROVAL_DECIDE: &str = "approval.decide";
    pub const APPROVAL_EXPIRE: &str = "approval.expire";
    /// An approval whose actor lost the right to execute it (disabled user,
    /// removed role, withdrawn grant): denied at execute time (D9).
    pub const APPROVAL_STALE: &str = "approval.stale";
    pub const WORKER_RESTART: &str = "worker.restart";
    pub const MEMORY_ACCEPT: &str = "memory.accept";
    pub const MEMORY_EDIT: &str = "memory.edit";
    pub const MEMORY_DREAM: &str = "memory.dream";
    /// A dream pass the maintenance tick started by itself
    /// (`memory.dream.auto`): the user, the session and the outcome.
    pub const MEMORY_DREAM_AUTO: &str = "dream.auto";
    pub const BUDGET_PAUSE: &str = "budget.pause";
    pub const IDENTITY_LINK: &str = "identity.link";
    pub const IDENTITY_UNLINK: &str = "identity.unlink";
    pub const IDENTITY_PAIR: &str = "identity.pair";
    pub const IDENTITY_ROLE: &str = "identity.role";
    /// A durable allow-rule was stored (`/y <id> always`, v4 B7).
    pub const RULE_ADD: &str = "rule.add";
    /// A durable allow-rule was removed (`/rules rm <id>`).
    pub const RULE_RM: &str = "rule.rm";
    /// A plan verify gate ran (v4 F12): every execution of the
    /// operator-approved command, pass or fail, with outcome and exit in
    /// the detail — a local shell, exactly like a cron gate.
    pub const PLAN_VERIFY: &str = "plan.verify";
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    #[test]
    fn new_record_is_pending_hash_material() {
        let r =
            super::AuditRecord::new("operator", super::actions::APPROVAL_DECIDE, "appr_x", None);
        assert_eq!(r.seq, 0);
        assert_eq!(r.hash, "");
        assert_eq!(r.action, "approval.decide");
    }
}

//! Ka Agent domain types and state machines.
//!
//! This crate is the shared contract between every other crate: it has no I/O
//! and no Ka dependencies (SEED.md §11.2 — `ka-agent-core` has no I/O deps).
//! Everything here must be constructible and checkable in isolation; the
//! persistence layer (`ka-agent-store`) and the runtime (`ka-agent-runtime`)
//! build on these types.

pub mod approval;
pub mod audit;
pub mod budget;
pub mod config;
pub mod config_file;
pub mod config_keys;
pub mod contract;
pub mod fs;
pub mod ids;
pub mod labels;
pub mod layout;
pub mod markdown;
pub mod outbox;
pub mod principal;
pub mod queue;
pub mod retry;
pub mod rules;
pub mod secret;
pub mod session;
pub mod skills;
pub mod task;
pub mod time;
pub mod turn;
pub mod when;

pub use approval::{Approval, ApprovalDecision, ApprovalKind, ApprovalStatus};
pub use audit::AuditRecord;
pub use budget::{BudgetState, BudgetVerdict};
pub use config::{
    Approvals, Calendar, Channels, DaemonConfig, DiscordSettings, Error as ConfigError,
    MatrixSettings, McpServer, Notify, Retention, RoleSpec, RuntimeSettings, Search, SlackSettings,
    Tools, TurnWatchdog, Voice, Web, WorkerRestart, valid_feature_spec, valid_role_name,
};
pub use contract::{
    SplitContract, TaskContract, contract_from_flags, reply_with_contract, split_contract_argv,
};
pub use fs::FileScope;
pub use ids::{ApprovalId, IntentId, MemoryId, QueueId, RuleId, RunId, SessionId, TaskId, TurnId};
pub use outbox::{OutboxChunk, OutboxStatus, truncate_at_char};
pub use principal::Principal;
pub use queue::QueueItem;
pub use session::{Session, SessionStatus};
pub use task::{
    CronMode, CronSpec, SHELL_WATCH, Task, TaskStatus, TriggerKind, TriggerMemoryScope, TriggerSpec,
};
pub use time::{fmt_interval, parse_duration};
pub use turn::{Turn, TurnStatus};
pub use when::When;

/// The implicit role of every local surface (terminal, web panel, CLI) and
/// of every subject that predates roles.
pub const ADMIN_ROLE: &str = "admin";

pub(crate) fn admin_role() -> String {
    ADMIN_ROLE.to_string()
}

/// The operator's username: the user every local surface and every
/// pre-users row belongs to (ADR-0004).
pub const OPERATOR_USER: &str = "operator";

pub(crate) fn operator_user() -> String {
    OPERATOR_USER.to_string()
}

/// True when `source` names a local surface — the terminal (`console`),
/// CLI, web panel or loopback API — exactly (`"console"`) or with a suffix
/// (`"cli:…"`, `"web:…"`). Phone channels and scheduled sources are false.
pub fn is_local_source(source: &str) -> bool {
    ["console", "cli", "web", "api"].iter().any(|name| {
        source
            .strip_prefix(name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
    })
}

/// Milliseconds since the Unix epoch (UTC). All timestamps in Ka Agent state
/// are stored as this integer; rendering to a human format is a surface
/// concern.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Is this turn source one a schedule started? Cron, briefing, and a
/// schedule-kind trigger carry these shapes. A webhook trigger carries
/// `trigger:<id>` and is not a scheduled turn.
pub fn is_scheduled_source(source: &str) -> bool {
    source == "cron"
        || source.starts_with("cron:")
        || source == "briefing"
        || source.starts_with("trigger:sched:")
}

/// Day index since the Unix epoch (UTC) — the budget window key.
pub fn day_key(now_ms: i64) -> i64 {
    now_ms.div_euclid(86_400_000)
}

/// Expand a leading `~` to the home directory (`$HOME`, else
/// `%USERPROFILE%`). Untouched otherwise (relative paths stay relative to
/// the daemon's working directory).
pub fn expand_home(path: &str) -> std::path::PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        let home = layout::home();
        if !home.as_os_str().is_empty() {
            return home.join(rest);
        }
    }
    std::path::PathBuf::from(path)
}

#[cfg(test)]
mod scheduled_source_tests {
    use super::is_scheduled_source;

    #[test]
    fn schedule_sources_are_distinct_from_webhooks() {
        for source in ["cron", "cron:nightly", "briefing", "trigger:sched:task_1"] {
            assert!(is_scheduled_source(source), "{source}");
        }
        for source in ["console", "telegram", "trigger:task_1", "webhook"] {
            assert!(!is_scheduled_source(source), "{source}");
        }
    }
}

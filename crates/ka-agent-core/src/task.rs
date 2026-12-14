//! Tasks: units of work tracked by Ka Agent with a persisted state machine
//! (SEED.md §2.10, §7.2). The scheduler arrives in Phase 3; the machine and
//! the restart rules are fixed now.

use serde::{Deserialize, Serialize};

use crate::ids::{SessionId, TaskId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    Running,
    WaitingApproval,
    Succeeded,
    Failed,
    Cancelled,
    /// Found `running` at startup after a crash.
    Interrupted,
    /// A side effect may or may not have happened; never auto-retried
    /// (SEED.md §7.3).
    Unknown,
    /// A scheduled fire that sat overdue beyond the late-grace window
    /// (SEED.md §7.2): recorded, reported, never fired.
    Missed,
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TaskStatus::Succeeded
                | TaskStatus::Failed
                | TaskStatus::Cancelled
                | TaskStatus::Interrupted
                | TaskStatus::Unknown
                | TaskStatus::Missed
        )
    }

    pub fn can_transition_to(self, next: Self) -> bool {
        use TaskStatus::*;
        matches!(
            (self, next),
            (Queued, Running)
                | (Queued, Cancelled)
                | (Running, WaitingApproval)
                | (WaitingApproval, Running)
                | (WaitingApproval, Cancelled)
                | (Running, Succeeded)
                | (Running, Failed)
                | (Running, Cancelled)
                | (Running, Interrupted)
                | (WaitingApproval, Interrupted)
                | (Running, Unknown)
                | (WaitingApproval, Unknown)
                // operator-driven reconciliation only
                | (Interrupted, Queued)
                | (Unknown, Queued)
                | (Interrupted, Cancelled)
                | (Unknown, Cancelled)
            | (Failed, Queued)
            | (Running, Missed)
        )
    }

    /// Restart reconciliation (SEED.md §7.2): `running` becomes interrupted;
    /// approvals for intents survive (the action never executed).
    pub fn on_restart(self) -> Self {
        match self {
            TaskStatus::Running => TaskStatus::Interrupted,
            other => other,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub session: Option<SessionId>,
    pub title: String,
    pub kind: String,
    pub status: TaskStatus,
    /// True for read-only kinds, which may be re-queued automatically once.
    pub read_only: bool,
    pub scheduled_at_ms: Option<i64>,
    /// JSON payload for kinds that need one (`kind = "cron"` stores its
    /// [`CronSpec`] here); NULL for every other kind.
    pub payload: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

impl Task {
    pub fn new(title: String, kind: &str, read_only: bool) -> Self {
        let now = crate::now_ms();
        Self {
            id: TaskId::generate(),
            session: None,
            title,
            kind: kind.to_string(),
            status: TaskStatus::Queued,
            read_only,
            scheduled_at_ms: None,
            payload: None,
            created_ms: now,
            updated_ms: now,
        }
    }

    pub fn transition(&mut self, next: TaskStatus) -> Result<(), TaskStatus> {
        if self.status.can_transition_to(next) {
            self.status = next;
            self.updated_ms = crate::now_ms();
            Ok(())
        } else {
            Err(next)
        }
    }
}

/// What a cron task runs when it fires (M11): a prompt for the agent, or a
/// no-agent handler registered by kind in the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CronMode {
    /// The text is submitted to the engine as a prompt (a normal turn).
    Agent,
    /// The text is the argument for a runtime-registered handler (e.g.
    /// "calendar"): no engine, no LLM, deterministic output.
    NoAgent(String),
}

/// The `no_agent` kind of a shell watcher (`/watch <when> <name> --
/// <command>`): the text is a shell command, run on its schedule with no
/// model, that speaks only when it prints. Built into the runtime, not a
/// registered handler.
pub const SHELL_WATCH: &str = "shell";

impl CronMode {
    /// Whether this is the built-in shell watcher.
    pub fn is_shell_watch(&self) -> bool {
        matches!(self, Self::NoAgent(kind) if kind == SHELL_WATCH)
    }
}

impl Serialize for CronMode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(if matches!(self, CronMode::Agent) {
            1
        } else {
            2
        }))?;
        match self {
            CronMode::Agent => map.serialize_entry("mode", "agent")?,
            CronMode::NoAgent(kind) => {
                map.serialize_entry("mode", "no_agent")?;
                map.serialize_entry("kind", kind)?;
            }
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for CronMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = CronMode;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a cron mode object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<CronMode, A::Error> {
                let mut mode: Option<String> = None;
                let mut kind: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "mode" => mode = Some(map.next_value()?),
                        "kind" => kind = Some(map.next_value()?),
                        _ => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                match mode.as_deref() {
                    Some("agent") => Ok(CronMode::Agent),
                    Some("no_agent") => Ok(CronMode::NoAgent(kind.unwrap_or_default())),
                    _ => Err(serde::de::Error::custom("missing or unknown mode")),
                }
            }
        }
        deserializer.deserialize_map(V)
    }
}

/// The days an anchored recurrence fires on, from the persisted fields
/// (`month_day` wins; empty weekdays = every day). Shared by
/// [`CronSpec::day_rule`] and [`TriggerSpec::day_rule`].
fn day_rule_of(month_day: Option<u8>, weekdays: &[u8]) -> crate::when::DayRule {
    use crate::when::DayRule;
    if let Some(d) = month_day {
        return DayRule::MonthDay(d);
    }
    let days: Vec<jiff::civil::Weekday> = weekdays
        .iter()
        .filter_map(|w| jiff::civil::Weekday::from_monday_zero_offset(*w as i8).ok())
        .collect();
    if days.is_empty() {
        DayRule::Daily
    } else {
        DayRule::Weekdays(days)
    }
}

/// Shortest interval a recurring job may have: every fire is a full agent
/// turn, so a runaway `every 1s` would burn the budget in minutes.
pub const MIN_CRON_EVERY_MS: u64 = 60_000;

/// A duration a schedule can use: real, and no longer than the 366-day
/// cap. `Err` is the operator-facing reason.
fn schedule_duration(dur: &str) -> Result<u64, String> {
    let ms = crate::parse_duration(dur)
        .ok_or_else(|| format!("bad duration {dur:?}; use Ns, Nm, Nh or Nd (366 days at most)"))?;
    if ms == 0 {
        return Err(format!(
            "{dur:?} is no time at all — give a real duration, e.g. 1m"
        ));
    }
    Ok(ms)
}
/// One generalized cron entry (M11), persisted as the `payload` of a
/// `kind = "cron"` task row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronSpec {
    /// The prompt (Agent) or the handler argument (NoAgent).
    pub text: String,
    /// Who created it: "operator", "kagent", ...
    pub source: String,
    /// Fixed interval between fires in ms; `None` = one-shot.
    pub recurrence_ms: Option<i64>,
    pub mode: CronMode,
    /// Anchored recurrence: the local wall-clock time ("HH:MM") each
    /// occurrence fires at, in the operator zone (DST-correct). When set,
    /// the next fire is computed from it instead of `recurrence_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_local: Option<String>,
    /// With `at_local`: only on these weekdays (0 = Monday); empty = every
    /// day.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weekdays: Vec<u8>,
    /// With `at_local`: this day of the month (1–31, clamped to month end).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub month_day: Option<u8>,
    /// A zero-token gate: `sh -c <gate>` runs first; exit non-zero skips
    /// the occurrence (no turn, no spend), exit 0 runs it with the
    /// output appended as context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    /// The creator's role: the fired turn runs in that role's session and
    /// toolset (`None`/absent = admin, so old payloads load unchanged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The creator's user: the fired turn runs in that user's partition
    /// (`None`/absent = the operator, so old payloads load unchanged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Exact hand names this job may use; re-clamped to the role's
    /// effective toolset at every fire (config changes only narrow).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    /// A wake-watch's rule: the [`Self::gate`] must also print something
    /// for the occurrence to run. A checker that exits 0 silently is
    /// silence, not a wake (a plain gate runs on exit 0 whatever it says).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gate_must_print: bool,
    /// What each fired turn may do ([`crate::TaskContract`]): enforced by
    /// the engine for the turn, and carried along when a fire has to wait
    /// in the queue. Absent = the turn runs under the session's own rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<crate::TaskContract>,
}

impl CronSpec {
    /// Serialize to the task-row payload (plain JSON, one line).
    ///
    /// Infallible for this plain struct (strings + integers); the scoped
    /// allow covers the workspace's `expect_used` gate.
    #[allow(clippy::expect_used)]
    pub fn to_payload(&self) -> String {
        serde_json::to_string(self).expect("CronSpec always serializes")
    }

    /// The days an anchored (`at_local`) recurrence fires on.
    pub fn day_rule(&self) -> crate::when::DayRule {
        day_rule_of(self.month_day, &self.weekdays)
    }

    /// Store a [`crate::when::DayRule`] in the spec's fields.
    pub fn set_day_rule(&mut self, rule: &crate::when::DayRule) {
        use crate::when::DayRule;
        self.weekdays.clear();
        self.month_day = None;
        match rule {
            DayRule::Daily => {}
            DayRule::Weekdays(days) => {
                self.weekdays = days
                    .iter()
                    .map(|d| d.to_monday_zero_offset() as u8)
                    .collect();
            }
            DayRule::MonthDay(d) => self.month_day = Some(*d),
        }
    }

    /// An agent cron from operator words — `in <dur> <text>`, `every <dur>
    /// <text>`, or `every <day rule> [at] <time> <text>` — with its first
    /// fire time. `Err` is the operator-facing reason (or the usage).
    pub fn from_words(
        words: &[&str],
        source: &str,
        now: &jiff::Zoned,
    ) -> Result<(Self, i64), String> {
        let usage = "usage: in <duration> <text> · every <duration> <text> · every day|weekday|mon,wed|month on the 1st at <time> <text>";
        let mut spec = Self {
            text: String::new(),
            source: source.to_string(),
            recurrence_ms: None,
            mode: CronMode::Agent,
            at_local: None,
            weekdays: Vec::new(),
            month_day: None,
            gate: None,
            role: None,
            username: None,
            tools: Vec::new(),
            gate_must_print: false,
            contract: None,
        };
        let now_ms = now.timestamp().as_millisecond();
        let (first_at, used) = match words {
            ["in", dur, ..] => {
                let ms = schedule_duration(dur)?;
                (now_ms + ms as i64, 2)
            }
            ["every", rest @ ..] => {
                if let Some((rule, (hh, mm), used)) = crate::when::parse_recurrence(rest) {
                    spec.recurrence_ms = Some(86_400_000);
                    spec.at_local = Some(format!("{hh:02}:{mm:02}"));
                    spec.set_day_rule(&rule);
                    (crate::when::next_local(hh, mm, &rule, now), 1 + used)
                } else {
                    let dur = rest.first().ok_or(usage)?;
                    // `every day …` with no clock time is the anchored
                    // grammar half-written: show the grammar, not a
                    // duration error.
                    if !dur.bytes().any(|b| b.is_ascii_digit()) {
                        return Err(format!("{usage} — `every {dur}` needs `at <time>`"));
                    }
                    let ms = schedule_duration(dur)?;
                    if ms < MIN_CRON_EVERY_MS {
                        return Err(format!(
                            "every {dur} is too often — a recurring job fires at most once a \
                             minute (each fire is a full agent turn)"
                        ));
                    }
                    spec.recurrence_ms = Some(ms as i64);
                    (now_ms + ms as i64, 2)
                }
            }
            _ => return Err(usage.into()),
        };
        spec.text = words.get(used..).unwrap_or_default().join(" ");
        if spec.text.trim().is_empty() {
            return Err(usage.into());
        }
        Ok((spec, first_at))
    }

    /// Parse a task-row payload; `None` on malformed or foreign JSON.
    pub fn from_payload(payload: &str) -> Option<Self> {
        serde_json::from_str(payload).ok()
    }
}

/// What fires an inbound trigger (ADR-0005): a clock schedule or a webhook
/// delivery. Exactly two kinds — GitHub-label triggers are webhook events,
/// so one ingress lane plus the payload filter covers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    /// Fires on its recurrence (the `when.rs` grammar, like a cron).
    Schedule,
    /// Fires when an accepted, non-duplicate delivery arms it.
    Webhook,
}

/// Which memory a trigger fire runs with — B15b's automation bracket,
/// extended to webhooks. `Automation` is the machine-facts compile with
/// `memory_search` and `memory_propose` refused; `Creator` is the
/// creator's full memory and memory tools, an explicit opt-in recorded in
/// the payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerMemoryScope {
    /// Machine facts only — the default, so every payload written before
    /// the scope existed loads closed.
    #[default]
    Automation,
    /// The creator's full memory.
    Creator,
}

impl TriggerMemoryScope {
    /// The per-user turn-context spelling (`turnctx:<user>:memory_scope`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Automation => "automation",
            Self::Creator => "creator",
        }
    }

    /// Read the scope back from its [`as_str`](Self::as_str) spelling;
    /// `None` for anything else (a turn context that predates the field).
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "automation" => Some(Self::Automation),
            "creator" => Some(Self::Creator),
            _ => None,
        }
    }

    fn is_automation(&self) -> bool {
        matches!(self, Self::Automation)
    }
}

/// One inbound trigger (C2/B14, ADR-0005), persisted as the `payload` of a
/// `kind = "trigger"` task row beside the cron entries. Fires run as the
/// creator (role re-resolved from the user row at fire time) and submit
/// into the pinned lineage session, never the creator's live chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerSpec {
    pub kind: TriggerKind,
    /// The prompt template. For a webhook delivery the normalized body is
    /// appended, fenced in an `<event-payload>` envelope.
    pub text: String,
    /// Who created it: "operator", "kagent", ... (provenance only; the
    /// fired turn's identity is `username`/`role` below).
    pub source: String,
    /// The lineage session this trigger always fires into (pinned at
    /// creation; the session row carries username/role).
    pub session_id: String,
    /// The creator's role snapshot; the fire re-resolves the live role
    /// from the user row (`None`/absent = admin, so old payloads load).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The creator's user (`None`/absent = the operator).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Exact hand names this job may use; re-clamped to the role's
    /// effective toolset at every fire (config changes only narrow).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    /// Consecutive failed fires; at [`TriggerSpec::ERROR_STRIKES`] the
    /// task pauses as `interrupted` with one Error notice. A success
    /// resets it.
    #[serde(default)]
    pub error_streak: u32,
    // --- schedule kind ---
    /// Fixed interval between fires in ms (`None` = one-shot / armed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recurrence_ms: Option<i64>,
    /// Anchored local wall-clock time ("HH:MM"), operator zone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_local: Option<String>,
    /// With `at_local`: only these weekdays (0 = Monday); empty = daily.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weekdays: Vec<u8>,
    /// With `at_local`: this day of month (1–31, clamped to month end).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub month_day: Option<u8>,
    /// Zero-token shell gate (schedule triggers): exit non-zero skips the
    /// occurrence, exit 0 appends the output as context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    // --- webhook kind ---
    /// Hook path prefix under `/api/hook/` (the route is
    /// `/api/hook/<hook_path>`; unique across triggers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_path: Option<String>,
    /// The per-trigger `secret:` ref name. `None` = `trigger.<hook_path>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    /// Regex over the normalized body: match → fire, no match → the lane
    /// answers `filtered` without arming.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// Body cap in bytes; `None` = 16 KiB. Clamped to 64 KiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_body_bytes: Option<usize>,
    /// Stage 3: run the cheap preflight gate (ephemeral readonly worker,
    /// scratch engine-home, no tools) before spending the real turn.
    #[serde(default)]
    pub preflight: bool,
    /// Which memory a webhook fire runs with ([`TriggerMemoryScope`]).
    /// Absent = `Automation`: every payload written before the scope
    /// existed loads closed, and a default-scoped trigger's payload stays
    /// byte-identical. A schedule trigger always runs `Automation`,
    /// whatever this says ([`TriggerSpec::effective_memory_scope`]).
    #[serde(default, skip_serializing_if = "TriggerMemoryScope::is_automation")]
    pub memory_scope: TriggerMemoryScope,
    /// What each fired turn may do ([`crate::TaskContract`]). A trigger
    /// fire has nobody to answer a contract ask, so a write outside
    /// `allowed_paths` is denied, not asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<crate::TaskContract>,
}

impl TriggerSpec {
    /// Consecutive failures that pause the trigger (ADR-0005 §8).
    pub const ERROR_STRIKES: u32 = 3;

    /// The default body cap (16 KiB) and the hard ceiling (64 KiB).
    pub const DEFAULT_BODY_BYTES: usize = 16 * 1024;
    pub const MAX_BODY_BYTES: usize = 64 * 1024;

    /// Serialize to the task-row payload (plain JSON, one line).
    ///
    /// Infallible for this plain struct (strings + integers); the scoped
    /// allow covers the workspace's `expect_used` gate.
    #[allow(clippy::expect_used)]
    pub fn to_payload(&self) -> String {
        serde_json::to_string(self).expect("TriggerSpec always serializes")
    }

    /// Parse a task-row payload; `None` on malformed or foreign JSON.
    pub fn from_payload(payload: &str) -> Option<Self> {
        serde_json::from_str(payload).ok()
    }

    /// The effective body cap: the per-trigger choice clamped into
    /// [`Self::DEFAULT_BODY_BYTES`]..=[`Self::MAX_BODY_BYTES`] (a 0 or
    /// absurd value degrades to the default, never to zero).
    pub fn body_cap(&self) -> usize {
        match self.max_body_bytes {
            Some(n) if n >= Self::DEFAULT_BODY_BYTES => n.min(Self::MAX_BODY_BYTES),
            _ => Self::DEFAULT_BODY_BYTES,
        }
    }

    /// The memory scope a fire of this trigger runs under: a schedule
    /// trigger is always [`TriggerMemoryScope::Automation`] (B15b), a
    /// webhook follows its own `memory_scope`.
    pub fn effective_memory_scope(&self) -> TriggerMemoryScope {
        match self.kind {
            TriggerKind::Schedule => TriggerMemoryScope::Automation,
            TriggerKind::Webhook => self.memory_scope,
        }
    }

    /// The days an anchored (`at_local`) recurrence fires on.
    pub fn day_rule(&self) -> crate::when::DayRule {
        day_rule_of(self.month_day, &self.weekdays)
    }

    /// A schedule trigger from a cron-shaped recurrence: the `when.rs`
    /// grammar (`CronSpec::from_words`) stays the one parser; the schedule
    /// fields carry over, the cron-only fields do not. `session_id` is
    /// pinned by the caller (the runtime creates the lineage session).
    pub fn from_schedule(cron: CronSpec, session_id: String) -> Self {
        Self {
            kind: TriggerKind::Schedule,
            text: cron.text,
            source: cron.source,
            session_id,
            role: cron.role,
            username: cron.username,
            tools: cron.tools,
            error_streak: 0,
            recurrence_ms: cron.recurrence_ms,
            at_local: cron.at_local,
            weekdays: cron.weekdays,
            month_day: cron.month_day,
            gate: cron.gate,
            hook_path: None,
            secret: None,
            filter: None,
            max_body_bytes: None,
            preflight: false,
            memory_scope: TriggerMemoryScope::Automation,
            contract: cron.contract,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn restart_reconciles_running_only() {
        assert_eq!(TaskStatus::Running.on_restart(), TaskStatus::Interrupted);
        assert_eq!(TaskStatus::Queued.on_restart(), TaskStatus::Queued);
        assert_eq!(
            TaskStatus::WaitingApproval.on_restart(),
            TaskStatus::WaitingApproval
        );
    }

    #[test]
    fn unknown_never_auto_reruns() {
        let mut t = Task::new("digest".into(), "rss", true);
        t.transition(TaskStatus::Running).unwrap();
        t.transition(TaskStatus::Unknown).unwrap();
        // only the operator can re-queue
        assert!(t.transition(TaskStatus::Running).is_err());
        t.transition(TaskStatus::Queued).unwrap();
    }
}

#[cfg(test)]
mod cron_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn cronspec_payload_roundtrip() {
        let one_shot = CronSpec {
            text: "say \"ping\" \\ now".into(),
            source: "kagent".into(),
            recurrence_ms: None,
            mode: CronMode::Agent,
            at_local: None,
            weekdays: Vec::new(),
            month_day: None,
            gate: None,
            role: None,
            username: None,
            tools: Vec::new(),
            gate_must_print: false,
            contract: None,
        };
        assert_eq!(
            CronSpec::from_payload(&one_shot.to_payload()),
            Some(one_shot)
        );

        let recurring = CronSpec {
            text: "/home/op/cal.ics".into(),
            source: "operator".into(),
            recurrence_ms: Some(86_400_000),
            mode: CronMode::NoAgent("calendar".into()),
            at_local: Some("08:00".into()),
            weekdays: Vec::new(),
            month_day: None,
            gate: None,
            role: None,
            username: None,
            tools: Vec::new(),
            gate_must_print: false,
            contract: None,
        };
        let payload = recurring.to_payload();
        assert!(payload.contains(r#""mode":"no_agent""#), "{payload}");
        assert!(payload.contains(r#""kind":"calendar""#), "{payload}");
        assert_eq!(CronSpec::from_payload(&payload), Some(recurring));
    }

    #[test]
    fn cronspec_role_and_tools_roundtrip_and_old_payloads_load() {
        let mut spec = CronSpec {
            text: "check the report".into(),
            source: "operator".into(),
            recurrence_ms: Some(3_600_000),
            mode: CronMode::Agent,
            at_local: None,
            weekdays: Vec::new(),
            month_day: None,
            gate: None,
            role: Some("guest".into()),
            username: Some("guest".into()),
            tools: vec!["read".into(), "grep".into()],
            gate_must_print: false,
            contract: None,
        };
        let back = CronSpec::from_payload(&spec.to_payload()).unwrap();
        // A wake-watch's rule round-trips; absent, it is no rule at all
        // (payloads written before the rule existed stay byte-identical).
        assert!(!back.gate_must_print);
        assert!(!spec.to_payload().contains("gate_must_print"));
        spec.gate_must_print = true;
        assert!(
            CronSpec::from_payload(&spec.to_payload())
                .unwrap()
                .gate_must_print
        );
        assert_eq!(back.role.as_deref(), Some("guest"));
        assert_eq!(back.username.as_deref(), Some("guest"));
        assert_eq!(back.tools, vec!["read", "grep"]);
        // Absent fields mean admin with no narrowing: pre-RBAC payloads
        // load unchanged.
        spec.role = None;
        spec.username = None;
        spec.tools.clear();
        let old =
            r#"{"text":"ping","source":"operator","recurrence_ms":null,"mode":{"mode":"agent"}}"#;
        let old = CronSpec::from_payload(old).unwrap();
        assert!(old.role.is_none());
        assert!(old.tools.is_empty());
    }

    #[test]
    fn cronspec_payload_rejects_malformed() {
        assert_eq!(CronSpec::from_payload(""), None);
        assert_eq!(CronSpec::from_payload("not json"), None);
        assert_eq!(CronSpec::from_payload(r#"{"text":"x"}"#), None);
    }
}

#[cfg(test)]
mod trigger_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn webhook_spec() -> TriggerSpec {
        TriggerSpec {
            kind: TriggerKind::Webhook,
            text: "triage the delivery".into(),
            source: "operator".into(),
            session_id: "sess_x".into(),
            role: Some("member".into()),
            username: Some("member".into()),
            tools: vec!["read".into()],
            error_streak: 0,
            recurrence_ms: None,
            at_local: None,
            weekdays: Vec::new(),
            month_day: None,
            gate: None,
            hook_path: Some("github/label".into()),
            secret: None,
            filter: Some(r#""action":\s*"opened""#.into()),
            max_body_bytes: None,
            preflight: false,
            memory_scope: TriggerMemoryScope::Automation,
            contract: None,
        }
    }

    #[test]
    fn triggerspec_payload_roundtrip_and_old_payloads_load() {
        let spec = webhook_spec();
        let payload = spec.to_payload();
        assert!(payload.contains(r#""kind":"webhook""#), "{payload}");
        assert_eq!(TriggerSpec::from_payload(&payload), Some(spec));

        // Absent optional fields default: an old or minimal payload loads
        // as an admin-owned trigger with no narrowing and no cap.
        let minimal = TriggerSpec::from_payload(
            r#"{"kind":"schedule","text":"ping","source":"operator","session_id":"sess_x"}"#,
        )
        .unwrap();
        assert_eq!(minimal.kind, TriggerKind::Schedule);
        assert!(minimal.role.is_none());
        assert!(minimal.username.is_none());
        assert!(minimal.tools.is_empty());
        assert_eq!(minimal.error_streak, 0);
        assert!(!minimal.preflight);
    }

    #[test]
    fn triggerspec_body_cap_clamps() {
        let mut spec = webhook_spec();
        assert_eq!(spec.body_cap(), TriggerSpec::DEFAULT_BODY_BYTES);
        spec.max_body_bytes = Some(TriggerSpec::MAX_BODY_BYTES);
        assert_eq!(spec.body_cap(), TriggerSpec::MAX_BODY_BYTES);
        // The ceiling holds even for a hand-crafted payload.
        spec.max_body_bytes = Some(1 << 20);
        assert_eq!(spec.body_cap(), TriggerSpec::MAX_BODY_BYTES);
        // A zero cap degrades to the default, never to zero.
        spec.max_body_bytes = Some(0);
        assert_eq!(spec.body_cap(), TriggerSpec::DEFAULT_BODY_BYTES);
    }

    #[test]
    fn triggerspec_memory_scope_defaults_closed_and_roundtrips() {
        // The default is not written: a payload written today stays
        // byte-identical to one written before the scope existed.
        let payload = webhook_spec().to_payload();
        assert!(!payload.contains("memory_scope"), "{payload}");
        let old = TriggerSpec::from_payload(
            r#"{"kind":"webhook","text":"triage","source":"operator","session_id":"sess_x"}"#,
        )
        .unwrap();
        assert_eq!(old.memory_scope, TriggerMemoryScope::Automation);
        assert_eq!(old.effective_memory_scope(), TriggerMemoryScope::Automation);

        // The opt-in survives the payload; a schedule trigger ignores it.
        let mut spec = webhook_spec();
        spec.memory_scope = TriggerMemoryScope::Creator;
        let payload = spec.to_payload();
        assert!(payload.contains(r#""memory_scope":"creator""#), "{payload}");
        let mut back = TriggerSpec::from_payload(&payload).unwrap();
        assert_eq!(back.effective_memory_scope(), TriggerMemoryScope::Creator);
        back.kind = TriggerKind::Schedule;
        assert_eq!(
            back.effective_memory_scope(),
            TriggerMemoryScope::Automation
        );
        let now = jiff::Timestamp::now().to_zoned(jiff::tz::TimeZone::UTC);
        let (cron, _first_at) = CronSpec::from_words(
            &["every", "day", "at", "09:00", "check CI"],
            "operator",
            &now,
        )
        .unwrap();
        assert_eq!(
            TriggerSpec::from_schedule(cron, "sess_x".into()).effective_memory_scope(),
            TriggerMemoryScope::Automation
        );

        // The turn-context spelling reads back; anything else is not a scope.
        for scope in [TriggerMemoryScope::Automation, TriggerMemoryScope::Creator] {
            assert_eq!(TriggerMemoryScope::parse(scope.as_str()), Some(scope));
        }
        assert_eq!(TriggerMemoryScope::parse("personal"), None);
    }

    #[test]
    fn triggerspec_day_rule_mirrors_cron() {
        let mut spec = webhook_spec();
        spec.kind = TriggerKind::Schedule;
        spec.at_local = Some("09:00".into());
        spec.weekdays = vec![0, 4];
        let cron_days = spec.day_rule();
        let mut cron = CronSpec {
            text: String::new(),
            source: String::new(),
            recurrence_ms: Some(86_400_000),
            mode: CronMode::Agent,
            at_local: Some("09:00".into()),
            weekdays: vec![0, 4],
            month_day: None,
            gate: None,
            role: None,
            username: None,
            tools: Vec::new(),
            gate_must_print: false,
            contract: None,
        };
        assert_eq!(cron_days, cron.day_rule());
        cron.month_day = Some(7);
        spec.month_day = Some(7);
        spec.weekdays.clear();
        assert_eq!(spec.day_rule(), cron.day_rule());
    }

    #[test]
    fn triggerspec_from_schedule_carries_the_recurrence() {
        let now = jiff::Timestamp::now().to_zoned(jiff::tz::TimeZone::UTC);
        let (cron, first_at) = CronSpec::from_words(
            &["every", "day", "at", "09:00", "check CI"],
            "operator",
            &now,
        )
        .unwrap();
        let spec = TriggerSpec::from_schedule(cron, "sess_x".into());
        assert_eq!(spec.kind, TriggerKind::Schedule);
        assert_eq!(spec.text, "check CI");
        assert!(spec.recurrence_ms.is_some());
        assert!(first_at > now.timestamp().as_millisecond());
        assert!(spec.hook_path.is_none());
        assert_eq!(spec.session_id, "sess_x");
    }

    #[test]
    fn triggerspec_payload_rejects_malformed() {
        assert_eq!(TriggerSpec::from_payload(""), None);
        assert_eq!(TriggerSpec::from_payload("not json"), None);
        // A cron payload is foreign JSON: fields are missing, kind is not.
        assert_eq!(TriggerSpec::from_payload(r#"{"text":"x"}"#), None);
        let cron = CronSpec {
            text: "x".into(),
            source: "operator".into(),
            recurrence_ms: None,
            mode: CronMode::Agent,
            at_local: None,
            weekdays: Vec::new(),
            month_day: None,
            gate: None,
            role: None,
            username: None,
            tools: Vec::new(),
            gate_must_print: false,
            contract: None,
        };
        assert_eq!(TriggerSpec::from_payload(&cron.to_payload()), None);
    }
}

//! `ka-agent.toml` — strict daemon configuration (SEED.md §11.2: unknown
//! keys are hard errors, mirroring ka). Secrets are never in this file: the
//! Telegram token is a name in the secret store.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("read {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("parse {path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("invalid config: {0}")]
    Validate(String),
    /// A `config_file` edit that cannot be expressed (array/table targets,
    /// write failures).
    #[error("{0}")]
    Edit(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct WorkerRestart {
    /// First backoff after a worker crash.
    pub backoff_start_ms: u64,
    /// Backoff ceiling.
    pub backoff_max_ms: u64,
    /// Crash-loop window and threshold: N crashes inside the window degrade
    /// the session.
    pub crash_window_secs: u64,
    pub crash_max: u32,
}

impl Default for WorkerRestart {
    fn default() -> Self {
        Self {
            backoff_start_ms: 1_000,
            backoff_max_ms: 60_000,
            crash_window_secs: 600,
            crash_max: 5,
        }
    }
}

/// The turn watchdog: a staged deadline for a wedged-but-alive engine.
/// `silent_secs` after the last engine event a "still working" notice
/// goes out (once per turn); `abort_secs` after the last event the turn
/// is aborted like `/stop`. `0` disables either stage.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct TurnWatchdog {
    /// Seconds of engine silence before the "still working" notice.
    pub silent_secs: u32,
    /// Seconds of engine silence before the turn is aborted; `0` = never.
    pub abort_secs: u32,
}

impl Default for TurnWatchdog {
    fn default() -> Self {
        Self {
            silent_secs: 180,
            abort_secs: 900,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Budgets {
    /// Daily USD cap across sessions (ka usage accounting).
    pub daily_usd: Option<f64>,
    /// Daily token cap (input+output+cache); the only cap that binds for
    /// unpriced models.
    pub daily_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Ka {
    /// Optional ka engine layer (ka's own strict `ka.toml` format), validated
    /// with `Config::parse_layer` by the worker.
    pub engine_layer: Option<PathBuf>,
    /// Engine scaffolding posture: `standard` (default), `minimal` (lean
    /// core hands, wire-only resource meter, append-only `context` hand,
    /// overflow-only compaction, zero auto-pokes) or `local` (ka 0.14: the
    /// six coding hands, compact system prompt, serial tool calls, 75%
    /// auto-compaction — for 8B–32B local models). Unset keeps `standard`
    /// (or what `engine_layer` sets).
    pub posture: Option<String>,
    /// Append a wire-only one-line resource meter (`[ka] step N | ctx …`)
    /// to model-facing step boundaries (never persisted into the strand).
    /// Unset follows the posture (`false` in `standard`, `true` in
    /// `minimal` and `local`).
    pub model_meter: Option<bool>,
    /// Expose the engine's append-only `context` hand (`inspect` / `drop` /
    /// `replace`, tool-pair safe, user messages untouched, automatic
    /// rollback on provider rejection). Unset follows the posture (`true`
    /// in `minimal`, `false` in `standard` and `local` — `local` does not
    /// offer the hand at all).
    pub model_edit: Option<bool>,
    /// Engine `/undo` snapshot backend: `files` (per-file `edit`/`write`
    /// journal, default) or `git` (private-repo whole-tree snapshots per
    /// turn so `/undo` also reverts `bash` mutations). Unset keeps `files`
    /// (or what `engine_layer` sets).
    pub snapshots: Option<String>,
}

/// The profile-wide engine feature baseline (`[tools]`): subtractive specs
/// in the engine's own `[features] disable` grammar. Every worker spawns
/// with them (the admin role included); a role may narrow further.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Tools {
    /// Engine feature specs disabled for every worker.
    #[serde(default)]
    pub disable: Vec<String>,
}

/// One role (`[[role]]`): a linked identity's slice of the instance.
/// `admin` is implicit (terminal, web panel, CLI) and cannot be defined.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct RoleSpec {
    /// `[a-z0-9-]{1,32}`, unique, never `admin`.
    pub name: String,
    /// Permission-mode ceiling AND default for the role's sessions
    /// (`ask|accept_edits|allow|readonly`, old aliases accepted).
    pub mode: String,
    /// Per-turn allowlist of exact hand names. Mutually exclusive with
    /// `disable`.
    pub allow: Vec<String>,
    /// Subtractive engine feature specs for this role's workers.
    pub disable: Vec<String>,
    /// The role's workspace; default `<data>/roles/<name>/workspace`.
    pub workspace: Option<PathBuf>,
    /// Daily USD cap for the role (unset = the profile budget applies).
    pub budget_daily_usd: Option<f64>,
    /// Chat-command allowlist (unset = every command the role may reach).
    pub commands: Vec<String>,
    /// Tools that always escalate to the admin (D9): exact hand names and
    /// `mcp:<server>[:<tool>]` — same spec grammar as `allow`.
    #[serde(default)]
    pub escalate: Vec<String>,
    /// Role grants; only `path` is honored (`install`/`full`/`advisory`
    /// stay admin-only and are refused when set non-default).
    pub grants: Grants,
}

impl Default for RoleSpec {
    fn default() -> Self {
        Self {
            name: String::new(),
            mode: "ask".to_string(),
            allow: Vec::new(),
            disable: Vec::new(),
            workspace: None,
            budget_daily_usd: None,
            commands: Vec::new(),
            escalate: Vec::new(),
            grants: Grants::default(),
        }
    }
}

impl RoleSpec {
    /// The canonical mode word (old aliases normalized), or `None` when
    /// the configured word names no mode.
    pub fn mode_canonical(&self) -> Option<String> {
        normalize_mode(&self.mode)
    }

    /// The role's workspace with `~` expanded; the explicit path, else
    /// `<data>/roles/<name>/workspace`.
    pub fn workspace_path(&self, data: &Path) -> PathBuf {
        match &self.workspace {
            Some(p) => crate::expand_home(&p.display().to_string()),
            None => data.join("roles").join(&self.name).join("workspace"),
        }
    }
}

/// The engine feature-spec grammar (`[features] disable`), duplicated here
/// because core may not depend on the engine crates. The port cross-checks
/// every spec against the engine's own parser before a worker spawns, so a
/// drift between the two fails closed with the offending spec named.
pub fn valid_feature_spec(s: &str) -> bool {
    fn name(s: &str, min: usize, max: usize, ok: impl Fn(char) -> bool) -> bool {
        (min..=max).contains(&s.len()) && s.chars().all(ok)
    }
    match s {
        "agents" | "skills" | "mcp" | "hooks" | "web" | "lsp" | "debug" | "cron" | "monitor"
        | "generate_image" => true,
        _ => {
            if let Some(n) = s.strip_prefix("mcp:") {
                name(n, 1, 32, |c| {
                    c.is_ascii_alphanumeric() || c == '_' || c == '-'
                })
            } else if let Some(n) = s.strip_prefix("skill:") {
                name(n, 1, 48, |c| {
                    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'
                })
            } else if let Some(n) = s.strip_prefix("tool:") {
                name(n, 1, 64, |c| c.is_ascii_alphanumeric() || c == '_')
            } else if let Some(n) = s.strip_prefix("agent:") {
                name(n, 1, 64, |c| {
                    c.is_ascii_alphanumeric() || c == '_' || c == '-'
                })
            } else {
                false
            }
        }
    }
}

/// A role name: `[a-z0-9-]`, 1..=32 (the profile alphabet).
pub fn valid_role_name(s: &str) -> bool {
    crate::layout::valid_profile_name(s)
}

/// One operator hook (`[[hooks]]`, plan 2.7).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct HookSpec {
    /// The event to react to: an agent event (`message_received`,
    /// `turn_finished`, `approval_requested`, `approval_settled`,
    /// `reminder_fired`, `cron_finished`, `session_paused`,
    /// `memory_proposed`) or an engine event (`pre_tool_use`,
    /// `post_tool_use`, `user_prompt_submit`, `session_start`,
    /// `session_end`, `stop`, `turn_end`, `pre_compact`,
    /// `subagent_start`, `subagent_stop`, `pre_model_switch`,
    /// `post_model_switch`, `post_compact`, `permission_request`,
    /// `permission_denied`).
    pub on: String,
    /// `sh -c <command>` (agent events) / the engine's own hook contract
    /// (engine events).
    pub command: String,
    /// Only this tool (engine tool-call events only).
    pub tool: Option<String>,
    /// Hook timeout in seconds (1–60; unset = the runner's default, 10).
    /// An agent event keeps it here; an engine event is forwarded as the
    /// engine's own `timeout_secs` (the engine takes 1–600 and defaults
    /// to 10, so every value this file accepts is valid there too).
    pub timeout_secs: Option<u64>,
}

/// The agent-event names a `[[hooks]]` entry may use.
pub const AGENT_HOOK_EVENTS: &[&str] = &[
    "message_received",
    "turn_finished",
    "approval_requested",
    "approval_settled",
    "reminder_fired",
    "cron_finished",
    "session_paused",
    "memory_proposed",
];

/// The engine-event names a `[[hooks]]` entry may use (the engine's
/// `HookEvent` vocabulary). The port re-checks every emitted row with
/// the engine's own parser before a worker spawns.
pub const ENGINE_HOOK_EVENTS: &[&str] = &[
    "pre_tool_use",
    "post_tool_use",
    "user_prompt_submit",
    "session_start",
    "session_end",
    "stop",
    "turn_end",
    "pre_compact",
    "subagent_start",
    "subagent_stop",
    "pre_model_switch",
    "post_model_switch",
    "post_compact",
    "permission_request",
    "permission_denied",
];

/// The Matrix channel (Phase 6): strict `[matrix]` section.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct MatrixSettings {
    pub enabled: bool,
    /// Base URL of the homeserver; tests point it at a local fake.
    pub homeserver: Option<String>,
    /// The bot account, `@ka-agent:example.org`.
    pub user_id: String,
    /// Name of the access token in the secret store.
    pub token_secret: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Telegram {
    /// Enable the Telegram channel in the daemon.
    pub enabled: bool,
    /// Name of the bot token in the secret store.
    pub token_secret: Option<String>,
    /// Deprecated: paired operator user ids. Migrated into the identities
    /// table at startup (SEED.md §8.1); link identities with
    /// `ka-agent identity link` instead.
    pub allow_user_ids: Vec<i64>,
    /// Bot API base URL. Default `https://api.telegram.org`; tests point it
    /// at a local fake server.
    pub api_base: Option<String>,
    /// Stream replies as they are written (Bot API `sendMessageDraft`,
    /// private chats). Falls back to the finished message by itself when
    /// the API refuses drafts. Default on.
    pub stream: bool,
}

impl Default for Telegram {
    fn default() -> Self {
        Self {
            enabled: false,
            token_secret: None,
            allow_user_ids: Vec::new(),
            api_base: None,
            stream: true,
        }
    }
}

impl Telegram {
    pub fn api_base(&self) -> &str {
        self.api_base
            .as_deref()
            .unwrap_or("https://api.telegram.org")
    }
}

/// WhatsApp over wacli (`[whatsapp]`): the daemon runs one
/// `wacli sync --follow` child per install — a linked WhatsApp Web
/// device, i.e. the operator's own account — and receives the self-chat
/// ("message yourself") through a loopback webhook. Self-chat only: every
/// other chat is the operator's human correspondence and is never
/// answered (`docs/contract/whatsapp.md`).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct WhatsappSettings {
    /// Start the channel at all (`ka-agent pair whatsapp` links the
    /// device first).
    pub enabled: bool,
    /// The wacli binary: a name on PATH or an absolute path (tests point
    /// it at a fake).
    pub binary: String,
    /// wacli's store directory (linked-device session, message store,
    /// send socket). Unset: `<data>/whatsapp`.
    pub store: Option<String>,
    /// Let wacli download inbound media into its store.
    pub download_media: bool,
}

impl Default for WhatsappSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            binary: "wacli".to_string(),
            store: None,
            download_media: false,
        }
    }
}

/// The Slack workspace app (`[slack]`): one app install serves the whole
/// workspace, so the daemon must be the single process answering it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct SlackSettings {
    pub enabled: bool,
    /// Secret-store name of the app-level token (`xapp-…`,
    /// `connections:write`) used only to open the Socket Mode connection.
    pub app_token_secret: Option<String>,
    /// Secret-store name of the bot token (`xoxb-…`) used for Web API calls.
    pub bot_token_secret: Option<String>,
    /// Workspaces that may talk to this daemon (`T0123…`). Everything else
    /// is ignored with one audit row.
    pub teams: Vec<String>,
    /// Create a user for an unknown sender in an allowed workspace (named
    /// after the platform handle, with `channels.default_role`).
    pub auto_provision: bool,
    /// API base (tests point it at a local fake).
    pub api_base: Option<String>,
}

impl SlackSettings {
    pub fn api_base(&self) -> &str {
        self.api_base.as_deref().unwrap_or("https://slack.com")
    }
}

/// The Discord bot (`[discord]`): gateway WebSocket, guild allowlist.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct DiscordSettings {
    pub enabled: bool,
    /// Secret-store name of the bot token.
    pub bot_token_secret: Option<String>,
    /// Guilds (servers) that may talk to this daemon.
    pub guilds: Vec<String>,
    pub auto_provision: bool,
    /// API base (tests point it at a local fake).
    pub api_base: Option<String>,
}

impl DiscordSettings {
    pub fn api_base(&self) -> &str {
        self.api_base.as_deref().unwrap_or("https://discord.com")
    }
}

/// Workplace-channel policy (`[channels]`).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Channels {
    /// The role a shared-channel turn runs as (never a user's own memory or
    /// grants leak into a shared surface). Default: the built-in `channel`
    /// role (read-only, no personal data).
    pub shared_channel_role: String,
    /// The role an auto-provisioned workspace user gets.
    pub default_role: String,
}

impl Default for Channels {
    fn default() -> Self {
        Self {
            shared_channel_role: "channel".to_string(),
            default_role: "member".to_string(),
        }
    }
}

/// The local web control panel: strict `[web]` section.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Web {
    /// Serve the web UI.
    pub enabled: bool,
    pub port: u16,
    /// Interface to bind (`127.0.0.1` by default; `0.0.0.0` only with TLS
    /// or a reverse proxy in front — see `docs/design/web-relay.md`).
    pub bind: String,
    /// Public base URL printed in login/pairing links
    /// (e.g. `https://agent.example.com`). `None` = the local URL.
    pub public_url: Option<String>,
}

impl Default for Web {
    fn default() -> Self {
        Self {
            enabled: true,
            port: 8480,
            bind: "127.0.0.1".to_string(),
            public_url: None,
        }
    }
}

/// The calendar digest: strict `[calendar]` section.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Calendar {
    /// Local clock time (operator zone) of the daily digest, `HH:MM`.
    pub digest_time: String,
}

impl Default for Calendar {
    fn default() -> Self {
        Self {
            digest_time: "08:00".to_string(),
        }
    }
}

/// Web search for the engine's `web_search` tool: strict `[search]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Search {
    /// `tavily` | `brave` | `bing`.
    pub provider: String,
    /// API base override (proxies, test fixtures).
    #[serde(default)]
    pub base_url: Option<String>,
}

impl Search {
    pub const PROVIDERS: &'static [&'static str] = &["tavily", "brave", "bing"];

    /// The engine `.env` / environment variable holding this provider's key.
    pub fn key_env(&self) -> String {
        format!("{}_API_KEY", self.provider.to_ascii_uppercase())
    }
}

/// Approval tuning: strict `[approvals]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Approvals {
    /// Let the engine's fast model auto-allow unmistakably safe commands
    /// (it never denies; anything uncertain still asks you). Off by default.
    pub auto_review: bool,
}
/// One `[[grants.path]]` entry's reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    /// Writable without asking (the engine's sandbox allowlist plus
    /// allow rules for `write`/`edit`).
    Allow,
    /// The engine's own ask flow decides (the same as no entry).
    Ask,
    /// Blocked in every mode, for bash and the file tools alike.
    Deny,
}

impl<'de> Deserialize<'de> for Access {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = Access;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("allow | ask | deny (`always` still reads as allow)")
            }
            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Access, E> {
                match s {
                    "allow" | "always" => Ok(Access::Allow),
                    "ask" => Ok(Access::Ask),
                    "deny" => Ok(Access::Deny),
                    other => Err(E::unknown_variant(other, &["allow", "ask", "deny"])),
                }
            }
        }
        deserializer.deserialize_str(V)
    }
}

/// One per-directory grant (`[[grants.path]]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PathGrant {
    /// Absolute directory the grant covers.
    pub dir: PathBuf,
    /// The grant's reach: allow | ask | deny (`always` = allow).
    pub access: Access,
}

/// Operator grants (`[grants]`): what the engine may do without an
/// approval card — pre-approved directories, installs, or everything.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Grants {
    /// App/package installs (`sudo apt-get install`, `npm i -g`,
    /// `pip install`, `cargo install`, `go install`, `nix-env -i`, …)
    /// run without asking; `false` denies them naming this switch.
    #[serde(default)]
    pub install: bool,
    /// Full access: the OS sandbox is off, installs are granted and
    /// path denies are ignored. ka-agent's own files stay protected.
    #[serde(default)]
    pub full: bool,
    /// Keep the one-line full-access advisory in `status` and `doctor`
    /// (`false` silences it; the access itself is unchanged).
    #[serde(default = "default_true")]
    pub advisory: bool,
    /// Per-directory grants (`[[grants.path]]`).
    #[serde(default)]
    pub path: Vec<PathGrant>,
}

fn default_true() -> bool {
    true
}

impl Default for Grants {
    fn default() -> Self {
        Self {
            install: false,
            full: false,
            advisory: true,
            path: Vec::new(),
        }
    }
}

/// Proactive-message manners: strict `[notify]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Notify {
    /// `"22:00-07:00"`: scheduled prompts (crons, the briefing) that fall
    /// due inside this local window wait until it ends. Reminders and
    /// approvals are never held.
    pub quiet_hours: Option<String>,
}

impl Notify {
    /// The parsed window: (start, end) as (hh, mm).
    pub fn quiet_window(&self) -> Option<((u8, u8), (u8, u8))> {
        let (a, b) = self.quiet_hours.as_deref()?.split_once('-')?;
        Some((crate::when::parse_hhmm(a)?, crate::when::parse_hhmm(b)?))
    }

    /// When `now` falls inside the quiet window: the instant it ends.
    pub fn quiet_until(&self, now: &jiff::Zoned) -> Option<i64> {
        let ((sh, sm), (eh, em)) = self.quiet_window()?;
        let minute = |h: u8, m: u8| u32::from(h) * 60 + u32::from(m);
        let (start, end) = (minute(sh, sm), minute(eh, em));
        let t = minute(now.hour() as u8, now.minute() as u8);
        let inside = if start <= end {
            t >= start && t < end
        } else {
            // Over midnight (22:00-07:00).
            t >= start || t < end
        };
        inside.then(|| crate::when::next_local(eh, em, &crate::when::DayRule::Daily, now))
    }
}

/// Voice-note transcription: strict `[voice]`. OpenAI-compatible
/// `/audio/transcriptions` — OpenAI, Groq, or a local Whisper server.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Voice {
    /// `openai` | `groq` | `local`.
    pub provider: String,
    /// API base (required for `local`, e.g. `http://127.0.0.1:8000/v1`).
    #[serde(default)]
    pub base_url: Option<String>,
    /// Transcription model; a sensible default per provider.
    #[serde(default)]
    pub model: Option<String>,
    /// Reply as voice notes too (`/audio/speech` on the same provider
    /// base): the settled answer goes out as audio on the channels that
    /// can carry it, as text where they cannot. Off: text only.
    #[serde(default)]
    pub out: bool,
    /// Speech model for voice-out; a sensible default per provider,
    /// required for a local server.
    #[serde(default)]
    pub out_model: Option<String>,
    /// The voice the speech model speaks with; a sensible default per
    /// provider, required for a local server.
    #[serde(default)]
    pub out_voice: Option<String>,
}

impl Voice {
    pub const PROVIDERS: &'static [&'static str] = &["openai", "groq", "local"];

    /// Speech model for voice-out: the configured one, else the
    /// provider's (`None` for a local server that was given none).
    pub fn out_model(&self) -> Option<String> {
        self.out_model
            .clone()
            .or_else(|| match self.provider.as_str() {
                "openai" => Some("tts-1".into()),
                "groq" => Some("playai-tts".into()),
                _ => None,
            })
    }

    /// Voice for voice-out: the configured one, else the provider's
    /// (`None` for a local server that was given none).
    pub fn out_voice(&self) -> Option<String> {
        self.out_voice
            .clone()
            .or_else(|| match self.provider.as_str() {
                "openai" => Some("alloy".into()),
                "groq" => Some("Celeste-PlayAI".into()),
                _ => None,
            })
    }

    /// API base without the trailing `/audio/transcriptions`.
    pub fn base(&self) -> String {
        match (&self.base_url, self.provider.as_str()) {
            (Some(b), _) => b.trim_end_matches('/').to_string(),
            (None, "groq") => "https://api.groq.com/openai/v1".into(),
            (None, _) => "https://api.openai.com/v1".into(),
        }
    }

    pub fn model(&self) -> String {
        match (&self.model, self.provider.as_str()) {
            (Some(m), _) => m.clone(),
            (None, "groq") => "whisper-large-v3-turbo".into(),
            (None, _) => "whisper-1".into(),
        }
    }

    /// The engine `.env` key the provider needs (`None` for a local server).
    pub fn key_env(&self) -> Option<&'static str> {
        match self.provider.as_str() {
            "openai" => Some("OPENAI_API_KEY"),
            "groq" => Some("GROQ_API_KEY"),
            _ => None,
        }
    }
}

/// One operator-declared MCP server (`[[mcp]]`). Values written
/// `secret:<name>` in `env`/`headers` resolve from the secret store when the
/// worker starts, so tokens never live in the config file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpServer {
    /// Tool prefix: tools appear to the model as `<name>.<tool>`.
    pub name: String,
    /// stdio transport: the executable (exclusive with `url`).
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Streamable-HTTP transport (exclusive with `command`).
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, String>,
    /// Roles allowed to see this server (absent = every role, including
    /// admin). A user whose role is not listed gets the server subtracted.
    #[serde(default)]
    pub roles: Option<Vec<String>>,
}

impl McpServer {
    /// `[a-z0-9_-]`, 1..=32, not the built-in bridge's `kagent`.
    pub fn valid_name(name: &str) -> bool {
        (1..=32).contains(&name.len())
            && name != "kagent"
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    }
}

/// Engine supervision (`[runtime]`): how many workers may run at once and
/// whether each one is wrapped in the engine bubblewrap profile (ADR-0003).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct RuntimeSettings {
    /// Live engine workers at once (1..=64). Over the cap an idle worker is
    /// evicted; if every worker is busy the message queues for a slot.
    pub max_workers: usize,
    /// Wrap each worker in the engine bubblewrap profile (mount + PID
    /// namespace, shared network). Off by default: the P0 spike measured
    /// 2.7x startup and +12% memory (ADR-0003), and a release build
    /// 3.5x and +26 %.
    pub sandbox_engine: bool,
    /// Also wrap the workers of every non-admin user while
    /// `sandbox_engine` is off — the team case: members share a host with
    /// the operator and with each other, so they get the sandbox at its
    /// measured cost and the operator's own workers do not.
    pub sandbox_members: bool,
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            max_workers: 8,
            sandbox_engine: false,
            sandbox_members: false,
        }
    }
}

/// Agent commit attribution (`[git]`, A14): the identity any git the
/// engine's shell tool runs commits under. `None` keeps today's behavior
/// (no env pinned); a set field pulls its per-username default.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Git {
    /// Author/committer name; default `ka-agent (<username>)`.
    pub name: Option<String>,
    /// Author/committer email; default `<username>@ka-agent.local`.
    pub email: Option<String>,
}

/// Retention knobs (D12): 0 = keep forever, the default (an internal tool
/// keeps everything unless an organization asks otherwise).
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Retention {
    /// Delete turns (and their search rows) older than this many days.
    pub turns_days: u32,
    /// Delete attachment files older than this many days.
    pub attachments_days: u32,
    /// Delete session strand files older than this many days — the
    /// engine's own transcript, which a resumed session replays. Only a
    /// strand nothing needs goes: never that of a session with a live
    /// worker, an open turn or a turn still in the store.
    pub strands_days: u32,
}
/// Memory extraction gating (`[memory]`, B15c) plus phase B1 recall and
/// embedding settings. Every default keeps today's behavior: no automatic
/// recall, no embeddings.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Memory {
    /// Recorded turns a session needs before `memory_propose` is allowed
    /// (the warm-up gate); `0` turns the gate off.
    pub extraction_min_turns: u32,
    /// Hard cap for the per-prompt memory context, including the compiled
    /// `MEMORY.md` estimate and the recall block.
    pub max_context_tokens: u32,
    pub recall: MemoryRecall,
    pub embeddings: MemoryEmbeddings,
    pub rerank: MemoryRerank,
    pub dream: MemoryDream,
}

/// Automatic recall block (`[memory.recall]`).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct MemoryRecall {
    /// Inject the bounded `<recalled_memory>` block into interactive turns.
    pub enabled: bool,
    /// Maximum number of items in the block.
    pub top_k: u32,
    /// Maximum tokens for the block itself.
    pub budget_tokens: u32,
}

impl Default for MemoryRecall {
    fn default() -> Self {
        Self {
            enabled: true,
            top_k: 6,
            budget_tokens: 600,
        }
    }
}

/// Optional embedding backend (`[memory.embeddings]`). `provider = "none"`
/// keeps the FTS-only path.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct MemoryEmbeddings {
    /// `none`, `openai` (any OpenAI-compatible endpoint), `ollama`
    /// (alias for the compatible endpoint), or `local` (fastembed).
    pub provider: String,
    /// Base URL for an HTTP endpoint. `/v1/embeddings` is appended when
    /// the URL does not already name the embeddings path.
    pub base_url: Option<String>,
    /// Model name. For `local`, `embeddinggemma-300m`, `embeddinggemma-300m-q4`,
    /// `all-minilm-l6-v2`, or `qwen3-embedding-0.6b` (a `local-qwen3` build).
    pub model: Option<String>,
    /// Expected dimension; `None` discovers it from the backend.
    pub dimensions: Option<u32>,
    /// API key or `secret:<name>` reference. Never a literal secret in
    /// the config file.
    pub api_key: Option<String>,
    /// Per-request timeout for the HTTP backend.
    pub timeout_secs: u64,
    /// Texts per embedding request.
    pub batch_size: u32,
}

/// The reranker `[memory.rerank] model` names when it is unset.
pub const DEFAULT_RERANKER_MODEL: &str = "BAAI/bge-reranker-v2-m3";

/// Optional reranker (`[memory.rerank]`): a local cross-encoder that
/// re-scores recalled candidates by how well each answers the query. Off
/// by default; it needs a `local-embeddings` build.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct MemoryRerank {
    /// Rerank the recalled candidates with the local cross-encoder.
    pub enabled: bool,
    /// Reranker name. Unset keeps `BAAI/bge-reranker-v2-m3`, a
    /// multilingual model (about 2.3 GB, downloaded on first use under
    /// `<data>/models`).
    pub model: Option<String>,
}

impl MemoryRerank {
    /// The reranker to load: the configured name, or the default.
    pub fn model_name(&self) -> &str {
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(DEFAULT_RERANKER_MODEL)
    }
}

impl Default for MemoryRerank {
    fn default() -> Self {
        Self {
            enabled: false,
            model: Some(DEFAULT_RERANKER_MODEL.into()),
        }
    }
}

/// Background memory extraction (`[memory.dream]`). Off by default; the
/// `/memory dream` command runs one pass when enabled, and `auto` lets the
/// scheduler run one by itself on a session that has gone idle.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct MemoryDream {
    pub enabled: bool,
    /// Run the pass without a command once a session has been idle for
    /// `idle_hours` (the maintenance tick checks; needs `enabled`).
    pub auto: bool,
    /// A session must be idle this long before it is eligible.
    pub idle_hours: u64,
    /// Eligible turns a session needs before extraction runs.
    pub min_turns: u32,
    /// Maximum candidates one pass may create.
    pub max_candidates: u32,
    /// Child deadline in seconds.
    pub timeout_secs: u64,
}

impl Default for MemoryDream {
    fn default() -> Self {
        Self {
            enabled: false,
            auto: false,
            idle_hours: 3,
            min_turns: 10,
            max_candidates: 5,
            timeout_secs: 120,
        }
    }
}

impl Default for MemoryEmbeddings {
    fn default() -> Self {
        Self {
            provider: "none".into(),
            base_url: None,
            model: None,
            dimensions: None,
            api_key: None,
            timeout_secs: 20,
            batch_size: 16,
        }
    }
}

impl Default for Memory {
    fn default() -> Self {
        Self {
            extraction_min_turns: 5,
            max_context_tokens: 2_000,
            recall: MemoryRecall::default(),
            embeddings: MemoryEmbeddings::default(),
            rerank: MemoryRerank::default(),
            dream: MemoryDream::default(),
        }
    }
}

/// Shadow-git checkpoints (`[checkpoint]`, v4 B1): the safety net under
/// approved writes.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Checkpoint {
    /// Snapshot the workspace before every approved write. `false` turns
    /// the net off entirely (`/rewind` answers "no checkpoints").
    pub enabled: bool,
    /// How long checkpoint rows and their shadow repos live (Gemini's
    /// documented 30-day default); pruning is destructive.
    pub keep_days: u32,
}

impl Default for Checkpoint {
    fn default() -> Self {
        Self {
            enabled: true,
            keep_days: 30,
        }
    }
}

/// Read-only research children (`[scout]`, v4 F13/C1 slice).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Scout {
    /// Offer `kagent__scout` to the model at all.
    pub enabled: bool,
    /// Children allowed to run at once (the rest queue; over the queue a
    /// spawn answers busy).
    pub max_concurrent: u32,
    /// Per-child deadline in seconds — kept under the `__mcp` relay's
    /// 120 s IPC read timeout.
    pub timeout_secs: u64,
    /// Cap on the summary returned to the parent (chars).
    pub max_summary_chars: usize,
}

impl Default for Scout {
    fn default() -> Self {
        Self {
            enabled: false,
            max_concurrent: 2,
            timeout_secs: 90,
            max_summary_chars: 6000,
        }
    }
}

/// Supervised delegate children (`[delegate]`): one child per
/// `kagent__delegate` call that may write, inside the session's own
/// posture — its asks are the session's cards, its approved writes
/// checkpoint, its spend is the user's. Off by default like the scout.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Delegate {
    /// Offer `kagent__delegate` to the model at all.
    pub enabled: bool,
    /// Delegates allowed to run at once across the daemon; past it a
    /// start answers busy.
    pub max_concurrent: u32,
    /// Per-child deadline in seconds, approval cards included — a
    /// delegate outlives its tool call, so the `__mcp` relay's read
    /// timeout does not bound it.
    pub timeout_secs: u64,
    /// Cap on the report a finished delegate feeds back into the session
    /// (chars).
    pub max_report_chars: usize,
}

impl Default for Delegate {
    fn default() -> Self {
        Self {
            enabled: false,
            max_concurrent: 1,
            timeout_secs: 900,
            max_report_chars: 6000,
        }
    }
}

/// Idle recaps (`[recap]`): after this many idle minutes the engine's
/// fast role summarizes where the session stands. The note reaches the
/// runtime as a recap event and is recorded on the strand
/// (`x.ka.recap`). The engine needs a fast role for it: `[roles] fast`,
/// which the engine layer composes from `background_model` when that is
/// set.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Recap {
    /// Minutes of quiet before a recap fires (1–1440). `0` (default)
    /// keeps the engine's idle task off.
    pub idle_minutes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct DaemonConfig {
    /// The single workspace directory every engine runs in (MVP). The
    /// default lives under the default data root — a relative default
    /// would silently create `ka-agent-workspace/` wherever the operator
    /// happened to stand.
    pub workspace: PathBuf,
    /// Default ka model selector for new sessions.
    pub model: Option<String>,
    /// Models tried in order when the main one fails (outage, rate
    /// limit); at most two hops per turn.
    pub fallback: Vec<String>,
    /// Reasoning effort sent to the engine (`off|low|medium|high|max`);
    /// `None` keeps the model's own default.
    pub effort: Option<String>,
    /// Model for background turns (crons, the briefing, `--background`
    /// asks and `-bg` sources); `None` uses the main model.
    pub background_model: Option<String>,
    /// OS sandbox for bash: `auto` (default: fs when a backend exists) |
    /// `fs` | `off`.
    pub sandbox: String,
    /// A message that arrives mid-turn: `steer` (default, rides the
    /// running reply) or `queue` (durable, next turn).
    pub busy_messages: String,
    /// Bare interrupt keywords (`stop`, `wait`, …): `on` (default) aborts
    /// the running turn when such a short message arrives mid-cycle and
    /// makes it the next one; `off` keeps the plain `busy_messages`
    /// behavior.
    pub interrupts: String,
    /// `ask` (default) | `accept_edits` | `allow` | `readonly`. The old
    /// names (`guarded`, `free`, `plan`, `accept-edits`) are accepted
    /// forever and normalized at load ([`normalize_mode`]).
    pub mode: String,
    /// Approval card TTL; deny on expiry.
    pub approval_ttl_secs: u64,
    /// Grace after `/stop` before SIGTERM/SIGKILL escalation.
    pub turn_grace_secs: u64,
    /// Stop an engine worker after this many idle seconds (no live turn,
    /// no pending ask) to release its process; the next message restarts
    /// it and resumes the strand. `0` keeps the worker forever. A resident
    /// daemon that answers once a day should not pay 24/7 for it.
    pub worker_idle_timeout_secs: u64,
    #[serde(rename = "worker_restart")]
    pub worker_restart: WorkerRestart,
    #[serde(rename = "turn_watchdog")]
    pub turn_watchdog: TurnWatchdog,
    pub budgets: Budgets,
    pub ka: Ka,
    pub telegram: Telegram,
    /// The Matrix channel (Phase 6).
    #[serde(default)]
    pub matrix: MatrixSettings,
    /// Operator timezone (IANA name, e.g. `Europe/Madrid`). `None` uses the
    /// system zone (UTC when it cannot be determined).
    pub timezone: Option<String>,
    /// Operator language for assistant replies and channel chrome
    /// (`en` | `es`; default `en`).
    pub language: String,
    pub web: Web,
    pub calendar: Calendar,
    /// Web search for the engine (`None` = the `web_search` tool is off).
    pub search: Option<Search>,
    /// Operator-declared MCP servers.
    pub mcp: Vec<McpServer>,
    /// Voice-note transcription (`None` = voice notes get a setup hint).
    pub voice: Option<Voice>,
    pub notify: Notify,
    pub approvals: Approvals,
    /// Operator grants (`[grants]`): paths, installs, full access.
    pub grants: Grants,
    /// Per-profile engine feature baseline (`[tools]`), subtractive.
    #[serde(default)]
    pub tools: Tools,
    /// Engine supervision (`[runtime]`): worker pool size and the engine
    /// sandbox.
    pub runtime: RuntimeSettings,
    /// Agent commit attribution (`[git]`).
    pub git: Git,
    /// Data retention (`[retention]`): 0 = keep forever.
    pub retention: Retention,
    /// The Slack workspace app (`[slack]`).
    pub slack: SlackSettings,
    /// The Discord bot (`[discord]`).
    pub discord: DiscordSettings,
    /// Workplace-channel policy (`[channels]`).
    pub channels: Channels,
    /// Roles for linked identities (`[[role]]`); `admin` is implicit.
    #[serde(rename = "role")]
    #[serde(default)]
    pub roles: Vec<RoleSpec>,
    /// Operator hooks ([[hooks]]).
    #[serde(default)]
    pub hooks: Vec<HookSpec>,
    /// Memory extraction gating (`[memory]`).
    #[serde(default)]
    pub memory: Memory,
    /// Shadow-git checkpoints (`[checkpoint]`).
    #[serde(default)]
    pub checkpoint: Checkpoint,
    /// Read-only research children (`[scout]`).
    #[serde(default)]
    pub scout: Scout,
    /// Supervised write-capable delegate children (`[delegate]`).
    #[serde(default)]
    pub delegate: Delegate,
    /// WhatsApp over a linked-device wacli child (`[whatsapp]`).
    #[serde(default)]
    pub whatsapp: WhatsappSettings,
    /// Idle recaps (`[recap]`).
    #[serde(default)]
    pub recap: Recap,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            workspace: PathBuf::from("~/.ka-agent/profiles/default/workspace"),
            model: None,
            fallback: Vec::new(),
            effort: None,
            background_model: None,
            sandbox: "auto".to_string(),
            busy_messages: "steer".to_string(),
            interrupts: "on".to_string(),
            mode: "ask".to_string(),
            approval_ttl_secs: 900,
            turn_grace_secs: 10,
            worker_idle_timeout_secs: 900,
            worker_restart: WorkerRestart::default(),
            turn_watchdog: TurnWatchdog::default(),
            budgets: Budgets::default(),
            ka: Ka::default(),
            telegram: Telegram::default(),
            matrix: MatrixSettings::default(),
            timezone: None,
            language: "en".to_string(),
            web: Web::default(),
            calendar: Calendar::default(),
            search: None,
            mcp: Vec::new(),
            voice: None,
            notify: Notify::default(),
            approvals: Approvals::default(),
            grants: Grants::default(),
            tools: Tools::default(),
            git: Git::default(),
            runtime: RuntimeSettings::default(),
            retention: Retention::default(),
            slack: SlackSettings::default(),
            discord: DiscordSettings::default(),
            channels: Channels::default(),
            roles: Vec::new(),
            hooks: Vec::new(),
            memory: Memory::default(),
            checkpoint: Checkpoint::default(),
            scout: Scout::default(),
            delegate: Delegate::default(),
            whatsapp: WhatsappSettings::default(),
            recap: Recap::default(),
        }
    }
}

/// The canonical permission-mode word for an operator's input, or `None`
/// when it names no mode. The pre-rename vocabulary is accepted forever:
/// `guarded` → `ask`, `free` → `allow`, `plan` → `readonly`,
/// `accept-edits` → `accept_edits` (`accept_edits` kept its name).
pub fn normalize_mode(s: &str) -> Option<String> {
    Some(
        match s {
            "ask" | "guarded" => "ask",
            "accept_edits" | "accept-edits" => "accept_edits",
            "allow" | "free" => "allow",
            "readonly" | "plan" => "readonly",
            _ => return None,
        }
        .to_string(),
    )
}

/// Strictness rank of a mode word (canonical or legacy): `allow` = 0 <
/// `accept_edits` = 1 < `ask` = 2 < `readonly` = 3. `None` names no mode.
/// Shared by `/mode`'s phone rule, role ceilings and durable rules
/// (a rule fires only in its creation mode and more permissive ones:
/// `rank(current) <= rank(rule.mode)`).
pub fn mode_rank(s: &str) -> Option<u8> {
    Some(match s {
        "allow" | "free" => 0,
        "accept_edits" | "accept-edits" => 1,
        "ask" | "guarded" => 2,
        "readonly" | "plan" => 3,
        _ => return None,
    })
}

/// The validation error for a mode word that names nothing (neither the
/// canonical vocabulary nor one of the old aliases).
fn unknown_mode(mode: &str) -> String {
    format!(
        "unknown mode {mode:?} (ask | accept_edits | allow | readonly; \
         the old names guarded/accept_edits/free/plan still work)"
    )
}

/// The editor hint published configs carry (`"$schema" = "…"`). It is
/// not a daemon setting: `load`/`parse_toml` drop it before the strict
/// `deny_unknown_fields` parse so editors can autocomplete without the
/// daemon refusing the file.
const EDITOR_SCHEMA_KEY: &str = "$schema";

fn strip_editor_schema(text: &str) -> std::borrow::Cow<'_, str> {
    let Ok(mut doc) = toml::from_str::<toml::Value>(text) else {
        return std::borrow::Cow::Borrowed(text);
    };
    let Some(table) = doc.as_table_mut() else {
        return std::borrow::Cow::Borrowed(text);
    };
    if table.remove(EDITOR_SCHEMA_KEY).is_none() {
        return std::borrow::Cow::Borrowed(text);
    }
    match toml::to_string(&doc) {
        Ok(clean) => std::borrow::Cow::Owned(clean),
        Err(_) => std::borrow::Cow::Borrowed(text),
    }
}

impl DaemonConfig {
    /// Parse config text, tolerating the editor-only `"$schema"` key.
    pub fn parse_toml(text: &str) -> Result<Self, toml::de::Error> {
        let clean = strip_editor_schema(text);
        toml::from_str(clean.as_ref())
    }

    /// The published JSON Schema (`docs/schema/ka-agent.schema.json`):
    /// derived from the serde model, so every field's doc comment and
    /// `deny_unknown_fields` reaches the editor. `"$schema"` itself is
    /// declared so a file carrying the hint validates in the editor too.
    pub fn json_schema() -> serde_json::Value {
        let mut schema = serde_json::to_value(schemars::schema_for!(DaemonConfig))
            .unwrap_or(serde_json::Value::Null);
        if let Some(props) = schema.get_mut("properties").and_then(|p| p.as_object_mut()) {
            props.insert(
                EDITOR_SCHEMA_KEY.to_string(),
                serde_json::json!({
                    "type": "string",
                    "description": "Editor hint: the URL of this schema. Ignored by the daemon.",
                }),
            );
        }
        schema
    }

    /// Load and validate. `~` expands against `$HOME`.
    pub fn load(path: &Path) -> Result<Self, Error> {
        let text = std::fs::read_to_string(path).map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let clean = strip_editor_schema(&text);
        let cfg: Self = toml::from_str(clean.as_ref()).map_err(|e| Error::Parse {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
        // A config that pins nothing gets the ACTIVE profile's workspace —
        // profiles must never share one by accident of the default value.
        let has_workspace = toml::from_str::<toml::Value>(clean.as_ref())
            .ok()
            .and_then(|v| v.get("workspace").cloned())
            .is_some();
        let mut cfg = cfg;
        cfg.set_default_workspace(has_workspace, &crate::layout::default_root());
        // Old-vocabulary modes normalize here: everything downstream
        // (badges, `/mode` replies, the worker's mode word) speaks only
        // `ask | accept_edits | allow | readonly`.
        cfg.mode =
            normalize_mode(&cfg.mode).ok_or_else(|| Error::Validate(unknown_mode(&cfg.mode)))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), Error> {
        if normalize_mode(&self.mode).is_none() {
            return Err(Error::Validate(unknown_mode(&self.mode)));
        }
        if let Some(posture) = &self.ka.posture
            && !matches!(posture.as_str(), "standard" | "minimal" | "local")
        {
            return Err(Error::Validate(format!(
                "unknown ka.posture {posture:?} (standard | minimal | local)"
            )));
        }
        if let Some(snapshots) = &self.ka.snapshots
            && !matches!(snapshots.as_str(), "files" | "git")
        {
            return Err(Error::Validate(format!(
                "unknown ka.snapshots {snapshots:?} (files | git)"
            )));
        }
        for h in &self.hooks {
            if !AGENT_HOOK_EVENTS.contains(&h.on.as_str())
                && !ENGINE_HOOK_EVENTS.contains(&h.on.as_str())
            {
                let near = AGENT_HOOK_EVENTS
                    .iter()
                    .chain(ENGINE_HOOK_EVENTS)
                    .min_by_key(|e| e.chars().zip(h.on.chars()).filter(|(a, b)| a != b).count());
                return Err(Error::Validate(format!(
                    "unknown hook event {:?} (did you mean {:?}?)",
                    h.on,
                    near.unwrap_or(&"turn_finished")
                )));
            }
            if h.command.trim().is_empty() {
                return Err(Error::Validate(format!(
                    "hook {:?}: command must not be empty",
                    h.on
                )));
            }
            if h.on != "pre_tool_use" && h.on != "post_tool_use" && h.tool.is_some() {
                return Err(Error::Validate(format!(
                    "hook {:?}: `tool` only applies to pre_tool_use/post_tool_use",
                    h.on
                )));
            }
            if let Some(t) = h.timeout_secs
                && !(1..=60).contains(&t)
            {
                return Err(Error::Validate(format!(
                    "hook {:?}: timeout_secs must be in 1..=60",
                    h.on
                )));
            }
        }
        if self.memory.max_context_tokens < 500 || self.memory.max_context_tokens > 8_000 {
            return Err(Error::Validate(
                "memory.max_context_tokens must be in 500..=8000".into(),
            ));
        }
        if self.memory.recall.top_k == 0 || self.memory.recall.top_k > 20 {
            return Err(Error::Validate(
                "memory.recall.top_k must be in 1..=20".into(),
            ));
        }
        if self.memory.recall.budget_tokens == 0 || self.memory.recall.budget_tokens > 2_000 {
            return Err(Error::Validate(
                "memory.recall.budget_tokens must be in 1..=2000".into(),
            ));
        }
        let provider = self.memory.embeddings.provider.as_str();
        if !matches!(provider, "none" | "openai" | "ollama" | "local") {
            return Err(Error::Validate(format!(
                "unknown memory.embeddings.provider {provider:?} (none|openai|ollama|local)"
            )));
        }
        if provider != "none" {
            if self
                .memory
                .embeddings
                .model
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                return Err(Error::Validate(
                    "memory.embeddings.model is required when the provider is enabled".into(),
                ));
            }
            if matches!(provider, "openai" | "ollama")
                && self
                    .memory
                    .embeddings
                    .base_url
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
            {
                return Err(Error::Validate(
                    "memory.embeddings.base_url is required for the HTTP provider".into(),
                ));
            }
        }
        if self.memory.embeddings.timeout_secs == 0 || self.memory.embeddings.timeout_secs > 300 {
            return Err(Error::Validate(
                "memory.embeddings.timeout_secs must be in 1..=300".into(),
            ));
        }
        if self.memory.embeddings.batch_size == 0 || self.memory.embeddings.batch_size > 128 {
            return Err(Error::Validate(
                "memory.embeddings.batch_size must be in 1..=128".into(),
            ));
        }
        if self
            .memory
            .rerank
            .model
            .as_deref()
            .is_some_and(|m| m.trim().is_empty())
        {
            return Err(Error::Validate(
                "memory.rerank.model must not be blank; unset it to use the default reranker"
                    .into(),
            ));
        }
        if self.memory.dream.idle_hours > 720 {
            return Err(Error::Validate(
                "memory.dream.idle_hours must be 0..=720".into(),
            ));
        }
        if self.memory.dream.min_turns > 1_000 {
            return Err(Error::Validate(
                "memory.dream.min_turns must be 0..=1000".into(),
            ));
        }
        if self.memory.dream.max_candidates == 0 || self.memory.dream.max_candidates > 20 {
            return Err(Error::Validate(
                "memory.dream.max_candidates must be in 1..=20".into(),
            ));
        }
        if self.memory.dream.timeout_secs < 10 || self.memory.dream.timeout_secs > 600 {
            return Err(Error::Validate(
                "memory.dream.timeout_secs must be in 10..=600".into(),
            ));
        }
        if self.runtime.max_workers == 0 || self.runtime.max_workers > 64 {
            return Err(Error::Validate(
                "runtime.max_workers must be in 1..=64".into(),
            ));
        }
        if self.retention.turns_days > 3650 || self.retention.attachments_days > 3650 {
            return Err(Error::Validate(
                "retention.turns_days/attachments_days must be 0 (keep forever) or at most 3650"
                    .into(),
            ));
        }
        if self.retention.strands_days > 3650 {
            return Err(Error::Validate(
                "retention.strands_days must be 0 (keep forever) or at most 3650".into(),
            ));
        }
        if let Some(effort) = &self.effort
            && !matches!(effort.as_str(), "off" | "low" | "medium" | "high" | "max")
        {
            return Err(Error::Validate(format!(
                "unknown effort {effort:?} (off|low|medium|high|max)"
            )));
        }
        if !matches!(self.sandbox.as_str(), "auto" | "fs" | "off") {
            return Err(Error::Validate(format!(
                "unknown sandbox {:?} (auto|fs|off)",
                self.sandbox
            )));
        }
        if !matches!(self.busy_messages.as_str(), "steer" | "queue") {
            return Err(Error::Validate(format!(
                "unknown busy_messages {:?} (steer|queue)",
                self.busy_messages
            )));
        }
        if !matches!(self.interrupts.as_str(), "on" | "off") {
            return Err(Error::Validate(format!(
                "unknown interrupts {:?} (on|off)",
                self.interrupts
            )));
        }
        if self.approval_ttl_secs == 0 || self.approval_ttl_secs > 86_400 {
            return Err(Error::Validate(
                "approval_ttl_secs must be in 1..=86400".into(),
            ));
        }
        if self.turn_grace_secs == 0 || self.turn_grace_secs > 600 {
            return Err(Error::Validate("turn_grace_secs must be in 1..=600".into()));
        }
        // The watchdog stages are independent (either may be 0 = off);
        // when both are armed the abort must outlive the notice.
        for (name, v) in [
            ("silent_secs", self.turn_watchdog.silent_secs),
            ("abort_secs", self.turn_watchdog.abort_secs),
        ] {
            if v > 86_400 {
                return Err(Error::Validate(format!(
                    "turn_watchdog.{name} must be in 0..=86400"
                )));
            }
        }
        if self.turn_watchdog.silent_secs > 0
            && self.turn_watchdog.abort_secs > 0
            && self.turn_watchdog.abort_secs <= self.turn_watchdog.silent_secs
        {
            return Err(Error::Validate(
                "turn_watchdog.abort_secs must be greater than turn_watchdog.silent_secs \
                 (or 0 to disable the abort)"
                    .into(),
            ));
        }
        // 0 disables the idle reap; anything set is capped at a week so a
        // typo cannot silently disable it forever.
        if self.worker_idle_timeout_secs > 7 * 86_400 {
            return Err(Error::Validate(
                "worker_idle_timeout_secs must be 0 (off) or at most one week".into(),
            ));
        }
        if self.workspace.as_os_str().is_empty() {
            return Err(Error::Validate("workspace must not be empty".into()));
        }
        // The workspace is what the engine may write freely; ka-agent's own
        // files are guarded by path. A workspace that overlaps them either
        // way round would fight the guard (or starve the engine) — refuse.
        {
            let base = crate::layout::base_dir();
            let data = crate::layout::default_root();
            let protected = [
                data.join("config.toml"),
                data.join("state.db"),
                data.join("secrets"),
                data.join("memory"),
                data.join("engine-home"),
                data.join("engine-state"),
                data.join("ka"),
                data.join("backups"),
                data.join("logs"),
                // Every role's root is ka-agent's own tree: neither the
                // profile workspace nor a role workspace may nest there.
                data.join("roles"),
                base.join("config.toml"),
                base.join("active_profile"),
                base.join("skills"),
            ];
            let ws = self.workspace_path();
            // canonical when it exists; lexical fallback otherwise
            let ws = std::fs::canonicalize(&ws).unwrap_or(ws);
            if self.ka.snapshots.as_deref() == Some("git") {
                let os_home = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
                if ws.parent().is_none() || os_home.as_ref() == Some(&ws) {
                    return Err(Error::Validate(format!(
                        "workspace {} cannot use ka.snapshots = \"git\" — pick a subdirectory rather than / or $HOME",
                        ws.display()
                    )));
                }
            }
            for p in &protected {
                let p = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
                if ws == p || ws.starts_with(&p) || p.starts_with(&ws) {
                    return Err(Error::Validate(format!(
                        "workspace {} overlaps ka-agent's own files ({}) — pick a directory outside the data and profile roots",
                        ws.display(),
                        p.display()
                    )));
                }
            }
        }
        if let Some(usd) = self.budgets.daily_usd
            && usd <= 0.0
        {
            return Err(Error::Validate("budgets.daily_usd must be positive".into()));
        }
        if self.slack.enabled {
            if self.slack.app_token_secret.is_none() || self.slack.bot_token_secret.is_none() {
                return Err(Error::Validate(
                    "slack.enabled requires slack.app_token_secret and slack.bot_token_secret (secret-store names)"
                        .into(),
                ));
            }
            if self.slack.teams.is_empty() {
                return Err(Error::Validate(
                    "slack.enabled requires slack.teams (a bot with no allowed workspace answers nobody)"
                        .into(),
                ));
            }
        }
        if self.discord.enabled {
            if self.discord.bot_token_secret.is_none() {
                return Err(Error::Validate(
                    "discord.enabled requires discord.bot_token_secret (a secret-store name)"
                        .into(),
                ));
            }
            if self.discord.guilds.is_empty() {
                return Err(Error::Validate(
                    "discord.enabled requires discord.guilds (a bot with no allowed guild answers nobody)"
                        .into(),
                ));
            }
        }
        if self.channels.shared_channel_role == crate::ADMIN_ROLE
            || self.channels.default_role == crate::ADMIN_ROLE
        {
            return Err(Error::Validate(
                "channels.shared_channel_role/default_role must not be \"admin\"".into(),
            ));
        }
        if self.telegram.enabled && self.telegram.token_secret.is_none() {
            return Err(Error::Validate(
                "telegram.enabled requires telegram.token_secret (a secret-store name)".into(),
            ));
        }
        if self.matrix.enabled {
            if self.matrix.homeserver.is_none() {
                return Err(Error::Validate(
                    "matrix.enabled requires matrix.homeserver".into(),
                ));
            }
            if self.matrix.user_id.is_empty() || !self.matrix.user_id.starts_with('@') {
                return Err(Error::Validate(
                    "matrix.enabled requires matrix.user_id (@user:domain)".into(),
                ));
            }
            if self.matrix.token_secret.is_none() {
                return Err(Error::Validate(
                    "matrix.enabled requires matrix.token_secret (a secret-store name)".into(),
                ));
            }
        }
        for server in &self.mcp {
            if let Some(roles) = &server.roles
                && let Some(bad) = roles.iter().find(|r| {
                    **r != crate::ADMIN_ROLE && !self.roles.iter().any(|spec| spec.name == **r)
                })
            {
                return Err(Error::Validate(format!(
                    "mcp server {:?}: roles entry {bad:?} is not a configured [[role]] (or \"admin\")",
                    server.name
                )));
            }
        }
        if let Some(name) = &self.timezone
            && jiff::tz::TimeZone::get(name).is_err()
        {
            return Err(Error::Validate(format!(
                "timezone {name:?} is not a known IANA zone (e.g. \"Europe/Madrid\")"
            )));
        }
        if !matches!(self.language.as_str(), "en" | "es") {
            return Err(Error::Validate("language must be \"en\" or \"es\"".into()));
        }
        if self.web.port == 0 {
            return Err(Error::Validate("web.port must not be 0".into()));
        }
        if self.web.bind.parse::<std::net::IpAddr>().is_err() {
            return Err(Error::Validate(format!(
                "web.bind {:?} is not an IP address (127.0.0.1, 0.0.0.0, ::1, …)",
                self.web.bind
            )));
        }
        if let Some(url) = &self.web.public_url {
            let ok = (url.starts_with("https://") || url.starts_with("http://"))
                && url
                    .split_once("://")
                    .is_some_and(|(_, host)| !host.trim_matches('/').is_empty())
                && !url.chars().any(char::is_whitespace);
            if !ok {
                return Err(Error::Validate(format!(
                    "web.public_url {url:?} must be an absolute http(s) URL (https://agent.example.com)"
                )));
            }
        }
        if crate::when::parse_hhmm(&self.calendar.digest_time).is_none() {
            return Err(Error::Validate(
                "calendar.digest_time must be HH:MM (24h)".into(),
            ));
        }
        if self.fallback.len() > 2 {
            return Err(Error::Validate(
                "fallback takes at most 2 models (the engine tries 2 hops per turn)".into(),
            ));
        }
        if let Some(search) = &self.search
            && !Search::PROVIDERS.contains(&search.provider.as_str())
        {
            return Err(Error::Validate(format!(
                "search.provider {:?}: tavily | brave | bing",
                search.provider
            )));
        }
        if self.notify.quiet_hours.is_some() && self.notify.quiet_window().is_none() {
            return Err(Error::Validate(
                "notify.quiet_hours must be \"HH:MM-HH:MM\" (e.g. \"22:00-07:00\")".into(),
            ));
        }
        if let Some(v) = &self.voice {
            if !Voice::PROVIDERS.contains(&v.provider.as_str()) {
                return Err(Error::Validate(format!(
                    "voice.provider {:?}: openai | groq | local",
                    v.provider
                )));
            }
            if v.provider == "local" && v.base_url.is_none() {
                return Err(Error::Validate(
                    "voice.provider = \"local\" needs voice.base_url (your Whisper server)".into(),
                ));
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for m in &self.mcp {
            if !McpServer::valid_name(&m.name) {
                return Err(Error::Validate(format!(
                    "mcp name {:?}: [a-z0-9_-], up to 32 chars, not \"kagent\"",
                    m.name
                )));
            }
            if !seen.insert(m.name.as_str()) {
                return Err(Error::Validate(format!(
                    "mcp name {:?} is used twice",
                    m.name
                )));
            }
            if m.command.is_some() == m.url.is_some() {
                return Err(Error::Validate(format!(
                    "mcp {:?} needs exactly one of `command` (stdio) or `url` (http)",
                    m.name
                )));
            }
        }
        let mut grant_dirs = std::collections::BTreeSet::new();
        for g in &self.grants.path {
            if !g.dir.is_absolute() {
                return Err(Error::Validate(format!(
                    "grants.path dir {} must be absolute",
                    g.dir.display()
                )));
            }
            if !grant_dirs.insert(g.dir.clone()) {
                return Err(Error::Validate(format!(
                    "grants.path dir {} is listed twice",
                    g.dir.display()
                )));
            }
        }
        let mut specs = std::collections::BTreeSet::new();
        for spec in &self.tools.disable {
            if !valid_feature_spec(spec) {
                return Err(Error::Validate(format!(
                    "tools.disable spec {spec:?}: \
                     agents|skills|mcp|hooks|web|lsp|debug|cron|monitor|generate_image \
                     or mcp:<server>|skill:<name>|tool:<hand>|agent:<name>"
                )));
            }
            if !specs.insert(spec.as_str()) {
                return Err(Error::Validate(format!(
                    "tools.disable spec {spec:?} is listed twice"
                )));
            }
        }
        // The registry's bounds for `recap.idle_minutes` equal these
        // edges (`registry_int_bounds_match_validate_edges`).
        if self.recap.idle_minutes > 1_440 {
            return Err(Error::Validate(
                "recap.idle_minutes must be 0 (off) or at most 1440".into(),
            ));
        }
        self.validate_roles()?;
        Ok(())
    }

    /// Role table rules: name alphabet/uniqueness, allow XOR disable, the
    /// mode vocabulary, workspace disjointness, budget and grant shape.
    fn validate_roles(&self) -> Result<(), Error> {
        let data = crate::layout::default_root();
        let profile_ws = {
            let ws = self.workspace_path();
            std::fs::canonicalize(&ws).unwrap_or(ws)
        };
        let mut names = std::collections::BTreeSet::new();
        let mut workspaces: Vec<(String, PathBuf)> = Vec::new();
        for role in &self.roles {
            if role.name == "admin" {
                return Err(Error::Validate(
                    "reserved role name \"admin\" — it is implicit (terminal, web panel, CLI)"
                        .into(),
                ));
            }
            if !valid_role_name(&role.name) {
                return Err(Error::Validate(format!(
                    "role name {:?}: [a-z0-9-], 1..=32 chars",
                    role.name
                )));
            }
            if !names.insert(role.name.as_str()) {
                return Err(Error::Validate(format!(
                    "role name {:?} is used twice",
                    role.name
                )));
            }
            if role.mode_canonical().is_none() {
                return Err(Error::Validate(format!(
                    "role {:?}: {}",
                    role.name,
                    unknown_mode(&role.mode)
                )));
            }
            if !role.allow.is_empty() && !role.disable.is_empty() {
                return Err(Error::Validate(format!(
                    "role {:?}: set either allow or disable, not both",
                    role.name
                )));
            }
            for name in &role.allow {
                if name.trim().is_empty() || name.chars().any(char::is_whitespace) || name == "mcp:"
                {
                    return Err(Error::Validate(format!(
                        "role {:?}: allow entry {name:?} must be one exact tool name",
                        role.name
                    )));
                }
            }
            let mut specs = std::collections::BTreeSet::new();
            for spec in &role.disable {
                if !valid_feature_spec(spec) {
                    return Err(Error::Validate(format!(
                        "role {:?}: disable spec {spec:?}: \
                         agents|skills|mcp|hooks|web|lsp|debug|cron|monitor|generate_image \
                         or mcp:<server>|skill:<name>|tool:<hand>|agent:<name>",
                        role.name
                    )));
                }
                if !specs.insert(spec.as_str()) {
                    return Err(Error::Validate(format!(
                        "role {:?}: disable spec {spec:?} is listed twice",
                        role.name
                    )));
                }
            }
            if let Some(usd) = role.budget_daily_usd
                && usd <= 0.0
            {
                return Err(Error::Validate(format!(
                    "role {:?}: budget_daily_usd must be positive",
                    role.name
                )));
            }
            for c in &role.commands {
                if c.trim().is_empty() {
                    return Err(Error::Validate(format!(
                        "role {:?}: commands entries must not be empty",
                        role.name
                    )));
                }
            }
            // Escalation specs use the same grammar as `allow`: an exact
            // engine hand name, or `mcp:<server>[:<tool>]`.
            for spec in &role.escalate {
                let ok = if let Some(rest) = spec.strip_prefix("mcp:") {
                    let (server, tool) = match rest.split_once(':') {
                        Some((s, t)) => (s, Some(t)),
                        None => (rest, None),
                    };
                    !server.is_empty()
                        && server
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                        && tool.is_none_or(|t| !t.is_empty() && !t.chars().any(char::is_whitespace))
                } else {
                    !spec.trim().is_empty() && !spec.chars().any(char::is_whitespace)
                };
                if !ok {
                    return Err(Error::Validate(format!(
                        "role {:?}: escalate entry {spec:?} must be one exact tool name                          or mcp:<server>[:<tool>]",
                        role.name
                    )));
                }
            }
            // Role grants: only the path list is a role surface. `full` or
            // `install` on a role would defeat RBAC; `advisory` is an
            // admin-only display switch.
            if role.grants.install || role.grants.full || !role.grants.advisory {
                return Err(Error::Validate(format!(
                    "role {:?}: grants supports only [[role.grants.path]] \
                     (install/full/advisory are admin-only)",
                    role.name
                )));
            }
            let mut dirs = std::collections::BTreeSet::new();
            for g in &role.grants.path {
                if !g.dir.is_absolute() {
                    return Err(Error::Validate(format!(
                        "role {:?}: grants.path dir {} must be absolute",
                        role.name,
                        g.dir.display()
                    )));
                }
                if !dirs.insert(g.dir.clone()) {
                    return Err(Error::Validate(format!(
                        "role {:?}: grants.path dir {} is listed twice",
                        role.name,
                        g.dir.display()
                    )));
                }
            }
            if role.workspace.is_some() {
                let ws = role.workspace_path(&data);
                if !ws.is_absolute() {
                    return Err(Error::Validate(format!(
                        "role {:?}: workspace {} must be absolute or ~-relative",
                        role.name,
                        ws.display()
                    )));
                }
                let ws = std::fs::canonicalize(&ws).unwrap_or(ws);
                // Role workspaces must not nest with the profile workspace,
                // ka-agent's own tree (the whole `roles/` root included),
                // or another role's workspace.
                for p in [
                    data.join("config.toml"),
                    data.join("state.db"),
                    data.join("secrets"),
                    data.join("memory"),
                    data.join("engine-home"),
                    data.join("engine-state"),
                    data.join("ka"),
                    data.join("backups"),
                    data.join("logs"),
                    data.join("roles"),
                ] {
                    let p = std::fs::canonicalize(&p).unwrap_or(p);
                    if ws == p || ws.starts_with(&p) || p.starts_with(&ws) {
                        return Err(Error::Validate(format!(
                            "role {:?}: workspace {} overlaps ka-agent's own files ({}) — pick a directory outside the data and profile roots",
                            role.name,
                            ws.display(),
                            p.display()
                        )));
                    }
                }
                if ws == profile_ws || ws.starts_with(&profile_ws) || profile_ws.starts_with(&ws) {
                    return Err(Error::Validate(format!(
                        "role {:?}: workspace {} overlaps the profile workspace ({}) — pick a directory outside it",
                        role.name,
                        ws.display(),
                        profile_ws.display()
                    )));
                }
                for (other_name, other) in &workspaces {
                    if ws == *other || ws.starts_with(other) || other.starts_with(&ws) {
                        return Err(Error::Validate(format!(
                            "role {:?}: workspace {} overlaps role {:?}'s workspace ({})",
                            role.name,
                            ws.display(),
                            other_name,
                            other.display()
                        )));
                    }
                }
                workspaces.push((role.name.clone(), ws));
            }
        }
        Ok(())
    }

    /// The operator's zone: the configured IANA zone, else the system zone
    /// (jiff falls back to UTC when the system zone is unknown).
    pub fn time_zone(&self) -> jiff::tz::TimeZone {
        self.timezone
            .as_deref()
            .and_then(|name| jiff::tz::TimeZone::get(name).ok())
            .unwrap_or_else(jiff::tz::TimeZone::system)
    }

    /// The per-turn instruction that pins the model's reply language to
    /// the operator's choice. It rides the same context the timezone
    /// does (`memory_preamble`, runtime). English is the engine's
    /// default and needs no instruction, so existing operators see no
    /// change.
    pub fn language_preamble(&self) -> String {
        match self.language.as_str() {
            "es" => {
                "El idioma del operador es el español: responde siempre en español.".to_string()
            }
            _ => String::new(),
        }
    }

    /// When the file pins no `workspace`, resolve it inside `root` (the
    /// active data root) instead of the hardcoded default-profile path.
    fn set_default_workspace(&mut self, has_key: bool, root: &Path) {
        if !has_key {
            self.workspace = root.join("workspace");
        }
    }

    /// Workspace path with `~` expanded.
    pub fn workspace_path(&self) -> PathBuf {
        crate::expand_home(&self.workspace.display().to_string())
    }

    /// Engine layer path with `~` expanded.
    pub fn engine_layer_path(&self) -> Option<PathBuf> {
        self.ka
            .engine_layer
            .as_ref()
            .map(|p| crate::expand_home(&p.display().to_string()))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn write_tmp(name: &str, content: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ka-agent-core-cfg-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("ka-agent.toml");
        std::fs::write(&p, content).unwrap();
        p
    }

    /// Follow `$ref`s into `$defs` (schemars emits nested structs there).
    fn resolve<'a>(
        root: &'a serde_json::Value,
        mut node: &'a serde_json::Value,
    ) -> &'a serde_json::Value {
        for _ in 0..16 {
            if let Some(name) = node
                .get("$ref")
                .and_then(|r| r.as_str())
                .and_then(|r| r.strip_prefix("#/$defs/"))
            {
                let Some(next) = root.get("$defs").and_then(|d| d.get(name)) else {
                    break;
                };
                node = next;
                continue;
            }
            // `Option<T>` renders as `anyOf [T, null]`.
            if node.get("properties").is_none()
                && let Some(next) = node.get("anyOf").and_then(|a| a.as_array()).and_then(|a| {
                    a.iter()
                        .find(|b| b.get("$ref").is_some() || b.get("properties").is_some())
                })
            {
                node = next;
                continue;
            }
            break;
        }
        node
    }

    /// A16: the schema kills typos at typing time, so it must cover every
    /// key the registry advertises — a registered key missing from the
    /// derived schema is drift and fails here.
    #[test]
    fn every_registered_key_appears_in_the_derived_schema() {
        let schema = DaemonConfig::json_schema();
        for spec in crate::config_keys::KEYS {
            let mut node = resolve(&schema, &schema);
            for segment in spec.path.split('.') {
                let next = resolve(&schema, node)
                    .get("properties")
                    .and_then(|props| props.get(segment));
                let Some(next) = next else {
                    panic!(
                        "registered key `{}` is missing from the JSON schema \
                         (no property `{segment}`)",
                        spec.path
                    );
                };
                node = next;
            }
        }
    }

    #[test]
    fn editor_schema_key_is_tolerated_and_unknown_keys_still_fail() {
        let p = write_tmp(
            "editor-schema",
            "\"$schema\" = \"https://json.schemastore.org/ka-agent.json\"\nmode = \"ask\"\n",
        );
        let cfg = DaemonConfig::load(&p).unwrap();
        assert_eq!(cfg.mode, "ask");
        // The strict parse is unchanged: a real typo is still an error.
        assert!(DaemonConfig::parse_toml("modee = \"ask\"").is_err());
    }

    #[test]
    fn workspace_default_follows_the_active_root_when_absent() {
        let mut cfg = DaemonConfig::default();
        cfg.set_default_workspace(false, std::path::Path::new("/data/pinned"));
        assert_eq!(
            cfg.workspace_path(),
            std::path::PathBuf::from("/data/pinned/workspace")
        );
        // An explicit key is untouched.
        let mut explicit = DaemonConfig {
            workspace: std::path::PathBuf::from("/explicit/ws"),
            ..DaemonConfig::default()
        };
        explicit.set_default_workspace(true, std::path::Path::new("/data/pinned"));
        assert_eq!(
            explicit.workspace_path(),
            std::path::PathBuf::from("/explicit/ws")
        );
    }

    #[test]
    fn minimal_config_loads_with_defaults() {
        let p = write_tmp("minimal", "workspace = \"/tmp/ws\"\n");
        let cfg = DaemonConfig::load(&p).unwrap();
        assert_eq!(cfg.mode, "ask");
        assert_eq!(cfg.approval_ttl_secs, 900);
        assert!(cfg.model.is_none());
    }

    #[test]
    fn unknown_keys_are_hard_errors() {
        let p = write_tmp(
            "unknown",
            "workspace = \"/tmp/ws\"\ntelegram-token = \"x\"\n",
        );
        let err = DaemonConfig::load(&p).unwrap_err();
        assert!(err.to_string().contains("parse"), "{err}");
    }

    #[test]
    fn unknown_mode_rejected() {
        let cfg = DaemonConfig {
            mode: "yolo".into(),
            ..DaemonConfig::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(
            err.contains("ask | accept_edits | allow | readonly"),
            "{err}"
        );
        assert!(
            err.contains("guarded/accept_edits/free/plan still work"),
            "{err}"
        );
    }

    #[test]
    fn normalize_mode_maps_old_names_and_keeps_canonical() {
        // Canonical words pass through untouched.
        for word in ["ask", "accept_edits", "allow", "readonly"] {
            assert_eq!(normalize_mode(word).as_deref(), Some(word));
        }
        // The old vocabulary is accepted forever as an alias.
        assert_eq!(normalize_mode("guarded").as_deref(), Some("ask"));
        assert_eq!(normalize_mode("free").as_deref(), Some("allow"));
        assert_eq!(normalize_mode("plan").as_deref(), Some("readonly"));
        assert_eq!(
            normalize_mode("accept-edits").as_deref(),
            Some("accept_edits")
        );
        // Anything else names no mode.
        assert_eq!(normalize_mode("yolo"), None);
        assert_eq!(normalize_mode(""), None);
    }

    #[test]
    fn old_mode_names_normalize_at_load() {
        let p = write_tmp("alias-ask", "workspace = \"/tmp/ws\"\nmode = \"guarded\"\n");
        assert_eq!(DaemonConfig::load(&p).unwrap().mode, "ask");
        let p = write_tmp("alias-allow", "workspace = \"/tmp/ws\"\nmode = \"free\"\n");
        assert_eq!(DaemonConfig::load(&p).unwrap().mode, "allow");
        let p = write_tmp(
            "alias-readonly",
            "workspace = \"/tmp/ws\"\nmode = \"plan\"\n",
        );
        assert_eq!(DaemonConfig::load(&p).unwrap().mode, "readonly");
        let p = write_tmp(
            "alias-kebab",
            "workspace = \"/tmp/ws\"\nmode = \"accept-edits\"\n",
        );
        assert_eq!(DaemonConfig::load(&p).unwrap().mode, "accept_edits");
    }

    #[test]
    fn quiet_hours_span_midnight_and_end_at_the_window_end() {
        let n = Notify {
            quiet_hours: Some("22:00-07:00".into()),
        };
        let at = |s: &str| -> jiff::Zoned { s.parse().unwrap() };
        let night = at("2026-10-29T23:30:00+01:00[Europe/Madrid]");
        let end = n.quiet_until(&night).expect("inside");
        let end = jiff::Timestamp::from_millisecond(end)
            .unwrap()
            .to_zoned(night.time_zone().clone());
        assert_eq!((end.day(), end.hour(), end.minute()), (30, 7, 0));
        assert!(
            n.quiet_until(&at("2026-10-30T06:59:00+01:00[Europe/Madrid]"))
                .is_some()
        );
        assert!(
            n.quiet_until(&at("2026-10-30T07:00:00+01:00[Europe/Madrid]"))
                .is_none()
        );
        assert!(
            n.quiet_until(&at("2026-10-30T12:00:00+01:00[Europe/Madrid]"))
                .is_none()
        );
        let day = Notify {
            quiet_hours: Some("13:00-15:00".into()),
        };
        assert!(
            day.quiet_until(&at("2026-10-30T14:00:00+01:00[Europe/Madrid]"))
                .is_some()
        );
        let cfg = DaemonConfig {
            notify: Notify {
                quiet_hours: Some("late-early".into()),
            },
            ..DaemonConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn telegram_no_longer_requires_allow_user_ids() {
        // Enabled with no allow_user_ids is valid: identities live in the
        // store now and the config list is only a migration source.
        let cfg = DaemonConfig {
            telegram: Telegram {
                enabled: true,
                token_secret: Some("telegram.bot_token".into()),
                ..Telegram::default()
            },
            ..DaemonConfig::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn full_shape_roundtrips() {
        let toml_src = r#"
workspace = "~/ws"
model = "zai/glm-5.3-flash"
mode = "plan"
approval_ttl_secs = 300
turn_grace_secs = 5
timezone = "Europe/Madrid"

[worker_restart]
backoff_start_ms = 500
backoff_max_ms = 30_000
crash_window_secs = 300
crash_max = 3

[budgets]
daily_usd = 5.0
daily_tokens = 1_000_000

[ka]
engine_layer = "~/engine.toml"

[telegram]
enabled = false
token_secret = "telegram.bot_token"
allow_user_ids = [12345]

[web]
enabled = false
port = 9000

[calendar]
digest_time = "07:30"
"#;
        let p = write_tmp("full", toml_src);
        let cfg = DaemonConfig::load(&p).unwrap();
        // `plan` is the old name; load answers with the canonical word.
        assert_eq!(cfg.mode, "readonly");
        assert_eq!(cfg.worker_restart.crash_max, 3);
        assert_eq!(cfg.budgets.daily_usd, Some(5.0));
        assert_eq!(cfg.telegram.allow_user_ids, vec![12345]);
        assert!(cfg.workspace_path().ends_with("ws"));
        assert_eq!(cfg.timezone.as_deref(), Some("Europe/Madrid"));
        assert_eq!(cfg.time_zone().iana_name(), Some("Europe/Madrid"));
        assert!(!cfg.web.enabled);
        assert_eq!(cfg.web.port, 9000);
        assert_eq!(cfg.calendar.digest_time, "07:30");
    }

    #[test]
    fn memory_rerank_defaults_off_and_resolves_its_model() {
        let cfg = DaemonConfig::default();
        assert!(!cfg.memory.rerank.enabled);
        assert_eq!(cfg.memory.rerank.model_name(), DEFAULT_RERANKER_MODEL);

        // Enabled without a model: valid, and the default reranker applies.
        let cfg = DaemonConfig::parse_toml("[memory.rerank]\nenabled = true\n").unwrap();
        assert!(cfg.validate().is_ok());
        assert!(cfg.memory.rerank.enabled);
        assert_eq!(cfg.memory.rerank.model_name(), DEFAULT_RERANKER_MODEL);

        let cfg = DaemonConfig::parse_toml(
            "[memory.rerank]\nenabled = true\nmodel = \" bge-reranker-base \"\n",
        )
        .unwrap();
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.memory.rerank.model_name(), "bge-reranker-base");

        // A blank name is a typo in the file, not the default; an unknown
        // key is refused at parse time.
        let cfg = DaemonConfig::parse_toml("[memory.rerank]\nmodel = \"  \"\n").unwrap();
        assert!(cfg.validate().is_err());
        assert!(DaemonConfig::parse_toml("[memory.rerank]\nenabledd = true\n").is_err());
    }

    #[test]
    fn web_and_calendar_defaults() {
        let cfg = DaemonConfig::default();
        assert!(cfg.web.enabled);
        assert_eq!(cfg.web.port, 8480);
        assert_eq!(cfg.calendar.digest_time, "08:00");
        assert!(cfg.timezone.is_none());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn bad_timezone_rejected() {
        let cfg = DaemonConfig {
            timezone: Some("Mars/Olympus".into()),
            ..DaemonConfig::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert_eq!(
            err,
            "invalid config: timezone \"Mars/Olympus\" is not a known IANA zone (e.g. \"Europe/Madrid\")"
        );
    }

    #[test]
    fn web_port_zero_rejected() {
        let mut cfg = DaemonConfig::default();
        cfg.web.port = 0;
        assert!(cfg.validate().unwrap_err().to_string().contains("web.port"));
    }

    #[test]
    fn bad_digest_time_rejected() {
        let mut cfg = DaemonConfig::default();
        cfg.calendar.digest_time = "25:00".into();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(
            err.contains("calendar.digest_time must be HH:MM (24h)"),
            "{err}"
        );
    }

    #[test]
    fn default_workspace_is_absolute_under_the_data_root() {
        // A relative default would create the workspace wherever the
        // operator happened to stand (`ka-agent-workspace/` litter).
        let ws = DaemonConfig::default().workspace_path();
        assert!(
            ws.is_absolute(),
            "default workspace must be absolute: {ws:?}"
        );
        assert!(
            ws.ends_with(".ka-agent/profiles/default/workspace"),
            "default workspace lives under the default profile root: {ws:?}"
        );
    }

    #[test]
    fn grants_parse_with_the_always_alias() {
        let p = write_tmp(
            "grants",
            "workspace = \"/tmp/ws\"\n\
             [grants]\ninstall = true\nfull = true\n\
             [[grants.path]]\ndir = \"/srv/data\"\naccess = \"allow\"\n\
             [[grants.path]]\ndir = \"/srv/always\"\naccess = \"always\"\n\
             [[grants.path]]\ndir = \"/srv/ask\"\naccess = \"ask\"\n\
             [[grants.path]]\ndir = \"/srv/deny\"\naccess = \"deny\"\n",
        );
        let cfg = DaemonConfig::load(&p).unwrap();
        assert!(cfg.grants.install && cfg.grants.full && cfg.grants.advisory);
        assert_eq!(cfg.grants.path.len(), 4);
        assert_eq!(cfg.grants.path[0].access, Access::Allow);
        assert_eq!(cfg.grants.path[1].access, Access::Allow, "always = allow");
        assert_eq!(cfg.grants.path[2].access, Access::Ask);
        assert_eq!(cfg.grants.path[3].access, Access::Deny);
    }

    #[test]
    fn grants_default_off_but_advisory_on() {
        let p = write_tmp("grants-default", "workspace = \"/tmp/ws\"\n");
        let cfg = DaemonConfig::load(&p).unwrap();
        assert!(!cfg.grants.install);
        assert!(!cfg.grants.full);
        assert!(cfg.grants.advisory);
        assert!(cfg.grants.path.is_empty());
    }

    #[test]
    fn grants_reject_relative_and_duplicate_dirs() {
        let mut cfg = DaemonConfig::default();
        cfg.grants.path = vec![PathGrant {
            dir: PathBuf::from("rel/dir"),
            access: Access::Allow,
        }];
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("must be absolute"), "{err}");

        let mut dup = DaemonConfig::default();
        dup.grants.path = vec![
            PathGrant {
                dir: PathBuf::from("/srv/x"),
                access: Access::Allow,
            },
            PathGrant {
                dir: PathBuf::from("/srv/x"),
                access: Access::Deny,
            },
        ];
        let err = dup.validate().unwrap_err().to_string();
        assert!(err.contains("listed twice"), "{err}");

        // Absolute, distinct dirs validate.
        dup.grants.path[1].dir = PathBuf::from("/srv/y");
        assert!(dup.validate().is_ok());
    }

    #[test]
    fn language_defaults_en_validates_and_becomes_a_preamble() {
        let mut cfg = DaemonConfig::default();
        assert_eq!(cfg.language, "en");
        // English is the engine's default: no instruction.
        assert_eq!(cfg.language_preamble(), "");
        cfg.language = "es".into();
        cfg.validate().unwrap();
        assert!(
            cfg.language_preamble().contains("español"),
            "{}",
            cfg.language_preamble()
        );
        cfg.language = "fr".into();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("language must be"), "{err}");
    }

    #[test]
    fn turn_watchdog_defaults_bounds_and_stage_order() {
        let cfg = DaemonConfig::default();
        assert_eq!(cfg.turn_watchdog.silent_secs, 180);
        assert_eq!(cfg.turn_watchdog.abort_secs, 900);
        assert!(cfg.validate().is_ok());

        // Either stage may be off; both off is fine.
        let mut cfg = DaemonConfig::default();
        cfg.turn_watchdog.abort_secs = 0;
        assert!(cfg.validate().is_ok());
        cfg.turn_watchdog.silent_secs = 0;
        assert!(cfg.validate().is_ok());

        // Bounds: 0..=86400.
        let mut cfg = DaemonConfig::default();
        cfg.turn_watchdog.silent_secs = 86_401;
        assert!(cfg.validate().is_err());
        let mut cfg = DaemonConfig::default();
        cfg.turn_watchdog.abort_secs = 86_401;
        assert!(cfg.validate().is_err());

        // When both are armed the abort must outlive the notice.
        let mut cfg = DaemonConfig::default();
        cfg.turn_watchdog.silent_secs = 600;
        cfg.turn_watchdog.abort_secs = 600;
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("abort_secs"), "{err}");
        cfg.turn_watchdog.abort_secs = 601;
        assert!(cfg.validate().is_ok());
    }

    fn role(name: &str) -> RoleSpec {
        RoleSpec {
            name: name.into(),
            ..RoleSpec::default()
        }
    }

    #[test]
    fn feature_spec_grammar_matches_the_engine_vocabulary() {
        for ok in [
            "agents",
            "skills",
            "mcp",
            "hooks",
            "web",
            "lsp",
            "debug",
            "cron",
            "monitor",
            "generate_image",
            "mcp:github",
            "mcp:my_server-2",
            "skill:release-notes",
            "tool:bash",
            "tool:kagent__notes_search",
            "agent:reviewer",
        ] {
            assert!(valid_feature_spec(ok), "{ok}");
        }
        for bad in [
            "",
            "tool:",
            "mcp:",
            "Tool:bash",
            "tool:bash extra",
            "skill:UPPER",
            "agents ",
            "tool:bash:x",
            "bogus",
        ] {
            assert!(!valid_feature_spec(bad), "{bad}");
        }
    }

    #[test]
    fn tools_disable_validates_grammar_and_duplicates() {
        let mut cfg = DaemonConfig::default();
        cfg.tools.disable = vec!["tool:bash".into(), "mcp:github".into()];
        assert!(cfg.validate().is_ok());
        cfg.tools.disable.push("nope".into());
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("tools.disable spec \"nope\""), "{err}");
        cfg.tools.disable = vec!["tool:bash".into(), "tool:bash".into()];
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("listed twice"), "{err}");
    }

    #[test]
    fn recap_idle_minutes_is_off_by_default_and_bounded() {
        let cfg: DaemonConfig = toml::from_str("[recap]\nidle_minutes = 30\n").unwrap();
        assert_eq!(cfg.recap.idle_minutes, 30);
        assert!(cfg.validate().is_ok());
        // Default: the idle task is off.
        assert_eq!(DaemonConfig::default().recap.idle_minutes, 0);
        // The edges the registry publishes.
        let mut cfg = DaemonConfig::default();
        cfg.recap.idle_minutes = 1_440;
        assert!(cfg.validate().is_ok());
        cfg.recap.idle_minutes = 1_441;
        let err = cfg.validate().unwrap_err().to_string();
        assert!(
            err.contains("recap.idle_minutes must be 0 (off) or at most 1440"),
            "{err}"
        );
        // Strict: an unknown key under [recap] is refused.
        let err = toml::from_str::<DaemonConfig>("[recap]\nminutes = 5\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("minutes"), "{err}");
    }

    /// `retention.strands_days`: off by default like its neighbours, and
    /// bounded to the registry's 3650.
    #[test]
    fn retention_strands_days_is_off_by_default_and_bounded() {
        let cfg: DaemonConfig = toml::from_str("[retention]\nstrands_days = 90\n").unwrap();
        assert_eq!(cfg.retention.strands_days, 90);
        assert!(cfg.validate().is_ok());
        assert_eq!(DaemonConfig::default().retention.strands_days, 0);
        let mut cfg = DaemonConfig::default();
        cfg.retention.strands_days = 3650;
        assert!(cfg.validate().is_ok());
        cfg.retention.strands_days = 3651;
        let err = cfg.validate().unwrap_err().to_string();
        assert!(
            err.contains("retention.strands_days must be 0 (keep forever) or at most 3650"),
            "{err}"
        );
    }

    /// Hooks v2: every engine event the engine knows is accepted here,
    /// with a per-hook timeout; an agent event and an engine event never
    /// share a name (the "did you mean" lookup chains both lists).
    #[test]
    fn hooks_v2_engine_events_validate_with_a_timeout() {
        for event in ENGINE_HOOK_EVENTS {
            assert!(
                !AGENT_HOOK_EVENTS.contains(event),
                "engine event {event:?} must not double as an agent event"
            );
        }
        let mut cfg = DaemonConfig::default();
        for event in ["permission_request", "post_compact", "subagent_stop"] {
            cfg.hooks.push(HookSpec {
                on: event.to_string(),
                command: "true".to_string(),
                tool: None,
                timeout_secs: Some(30),
            });
        }
        assert!(cfg.validate().is_ok());
        // The vocabulary is closed: a misspelling is refused, and the
        // nearest real name is named.
        cfg.hooks.push(HookSpec {
            on: "permission_ask".to_string(),
            command: "true".to_string(),
            tool: None,
            timeout_secs: None,
        });
        let err = cfg.validate().unwrap_err().to_string();
        assert!(
            err.contains("unknown hook event \"permission_ask\""),
            "{err}"
        );
    }

    #[test]
    fn role_names_are_checked_and_admin_is_reserved() {
        let mut cfg = DaemonConfig {
            roles: vec![role("guest")],
            ..DaemonConfig::default()
        };
        assert!(cfg.validate().is_ok());

        cfg.roles = vec![role("admin")];
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("reserved role name \"admin\""), "{err}");

        cfg.roles = vec![role("Guest")];
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("role name"), "{err}");

        cfg.roles = vec![role("guest"), role("guest")];
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("used twice"), "{err}");
    }

    #[test]
    fn role_allow_and_disable_are_exclusive_and_mode_is_normalized() {
        let mut cfg = DaemonConfig::default();
        let mut r = role("guest");
        r.allow = vec!["read".into()];
        r.disable = vec!["tool:bash".into()];
        cfg.roles = vec![r];
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("either allow or disable"), "{err}");

        let mut r = role("guest");
        r.mode = "plan".into();
        assert_eq!(r.mode_canonical().as_deref(), Some("readonly"));
        r.allow = vec!["read".into(), "grep".into()];
        cfg.roles = vec![r];
        assert!(cfg.validate().is_ok());

        let mut bad = role("guest");
        bad.mode = "yolo".into();
        cfg.roles = vec![bad];
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("unknown mode \"yolo\""), "{err}");
    }

    #[test]
    fn role_workspaces_stay_disjoint() {
        let mut cfg = DaemonConfig::default();
        let mut a = role("guest");
        a.workspace = Some(PathBuf::from("/srv/roles/guest"));
        let mut b = role("ops");
        b.workspace = Some(PathBuf::from("/srv/roles/ops"));
        cfg.roles = vec![a.clone(), b];
        assert!(cfg.validate().is_ok());

        // One role inside another.
        let mut nested = role("ops");
        nested.workspace = Some(PathBuf::from("/srv/roles/guest/nested"));
        cfg.roles = vec![a.clone(), nested];
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("overlaps role \"guest\""), "{err}");

        // A role workspace inside the profile workspace.
        let mut inside_profile = role("guest");
        inside_profile.workspace = Some(cfg.workspace.clone());
        cfg.roles = vec![inside_profile];
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("profile workspace"), "{err}");

        // Relative paths are refused.
        let mut rel = role("guest");
        rel.workspace = Some(PathBuf::from("relative/dir"));
        cfg.roles = vec![rel];
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("absolute"), "{err}");
    }

    #[test]
    fn role_budget_commands_and_grants_are_validated() {
        let mut cfg = DaemonConfig::default();
        let mut r = role("guest");
        r.budget_daily_usd = Some(0.0);
        cfg.roles = vec![r];
        assert!(cfg.validate().is_err());

        let mut r = role("guest");
        r.commands = vec!["".into()];
        cfg.roles = vec![r];
        assert!(cfg.validate().is_err());

        let mut r = role("guest");
        r.grants.full = true;
        cfg.roles = vec![r];
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("admin-only"), "{err}");

        let mut r = role("guest");
        r.grants.path = vec![PathGrant {
            dir: PathBuf::from("rel"),
            access: Access::Allow,
        }];
        cfg.roles = vec![r];
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("must be absolute"), "{err}");

        let mut r = role("guest");
        r.grants.path = vec![PathGrant {
            dir: PathBuf::from("/srv/reports"),
            access: Access::Allow,
        }];
        cfg.roles = vec![r];
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn web_bind_and_public_url_are_validated() {
        let mut cfg = DaemonConfig::default();
        assert_eq!(cfg.web.bind, "127.0.0.1");
        assert!(cfg.validate().is_ok());
        cfg.web.bind = "0.0.0.0".into();
        assert!(cfg.validate().is_ok());
        cfg.web.bind = "::1".into();
        assert!(cfg.validate().is_ok());
        cfg.web.bind = "localhost".into();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("web.bind"), "{err}");
        cfg.web.bind = "127.0.0.1".into();
        cfg.web.public_url = Some("https://agent.example.com".into());
        assert!(cfg.validate().is_ok());
        cfg.web.public_url = Some("ftp://agent.example.com".into());
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("web.public_url"), "{err}");
        cfg.web.public_url = Some("https://".into());
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn role_tables_parse_and_roundtrip() {
        let p = write_tmp(
            "roles",
            "workspace = \"/tmp/ws\"\n\
             [tools]\ndisable = [\"tool:bash\"]\n\
             [[role]]\nname = \"guest\"\nmode = \"readonly\"\nallow = [\"read\", \"grep\"]\n\
             commands = [\"status\", \"help\"]\nbudget_daily_usd = 2.0\n\
             [[role.grants.path]]\ndir = \"/srv/reports\"\naccess = \"allow\"\n\
             [[role]]\nname = \"ops\"\ndisable = [\"tool:write\"]\n",
        );
        let cfg = DaemonConfig::load(&p).unwrap();
        assert_eq!(cfg.tools.disable, vec!["tool:bash"]);
        assert_eq!(cfg.roles.len(), 2);
        assert_eq!(cfg.roles[0].name, "guest");
        assert_eq!(cfg.roles[0].mode, "readonly");
        assert_eq!(cfg.roles[0].allow, vec!["read", "grep"]);
        assert_eq!(cfg.roles[0].budget_daily_usd, Some(2.0));
        assert_eq!(cfg.roles[0].grants.path.len(), 1);
        assert_eq!(cfg.roles[1].disable, vec!["tool:write"]);
        // The default role workspace lives under the data root.
        let default_ws = cfg.roles[1].workspace_path(std::path::Path::new("/data"));
        assert_eq!(default_ws, PathBuf::from("/data/roles/ops/workspace"));
    }

    #[test]
    fn ka_engine_knobs_are_validated() {
        let mut cfg = DaemonConfig::default();
        assert!(cfg.validate().is_ok());
        for ok in ["standard", "minimal", "local"] {
            cfg.ka.posture = Some(ok.into());
            assert!(cfg.validate().is_ok(), "{ok}");
        }
        cfg.ka.posture = Some("vibes".into());
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("ka.posture"), "{err}");
        cfg.ka.posture = None;

        for ok in ["files", "git"] {
            cfg.ka.snapshots = Some(ok.into());
            assert!(cfg.validate().is_ok(), "{ok}");
        }
        cfg.ka.snapshots = Some("btrfs".into());
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("ka.snapshots"), "{err}");
    }
}

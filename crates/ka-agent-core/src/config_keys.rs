//! The registry of every `config.toml` key (plan 1.5): one table drives
//! `config schema`, unknown-key suggestions and hot reload. Each entry
//! names the TOML path, its type (with bounds), its serialized default,
//! how a change applies to a running daemon, whether the web panel may
//! edit it, and one doc line. Steps that add config keys register them
//! here in the same step.

/// How a change reaches a running daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Apply {
    /// Takes effect immediately (surface behavior, scheduling, budgets).
    Live,
    /// Live, but shapes the engine: an idle worker restarts on the next
    /// turn (a busy one already carries the old config to its turn's end).
    Worker,
    /// Only a daemon restart applies it (channels bind at startup).
    Restart,
}

impl Apply {
    pub fn label(self) -> &'static str {
        match self {
            Apply::Live => "now",
            Apply::Worker => "next turn",
            Apply::Restart => "restart",
        }
    }
}

/// A key's type, as `config schema` renders it and the web form builds it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Bool,
    Int {
        min: i64,
        max: i64,
    },
    Float {
        min: f64,
    },
    Str,
    Enum(&'static [&'static str]),
    List,
    /// An array-of-tables section (`mcp`, `hooks`): managed as a whole.
    Table,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Bool => "bool",
            Kind::Int { .. } => "int",
            Kind::Float { .. } => "float",
            Kind::Str => "string",
            Kind::Enum(_) => "enum",
            Kind::List => "list",
            Kind::Table => "table",
        }
    }
}

/// One registered key.
pub struct KeySpec {
    /// TOML path, e.g. `budgets.daily_usd`.
    pub path: &'static str,
    pub kind: Kind,
    /// The serialized default (absent sections say so).
    pub default: &'static str,
    pub apply: Apply,
    /// Editable from the web settings page.
    pub web: bool,
    pub doc: &'static str,
}

/// Every leaf key of `DaemonConfig` plus the array-of-tables sections.
/// Order is the `config schema` display order.
pub static KEYS: &[KeySpec] = &[
    KeySpec {
        path: "workspace",
        kind: Kind::Str,
        default: "~/.ka-agent/profiles/default/workspace",
        apply: Apply::Restart,
        web: false,
        doc: "the single directory every engine session runs in",
    },
    KeySpec {
        path: "model",
        kind: Kind::Str,
        default: "unset (ka-agent setup)",
        apply: Apply::Worker,
        web: true,
        doc: "default model selector for new sessions (vendor/model[@effort])",
    },
    KeySpec {
        path: "fallback",
        kind: Kind::List,
        default: "[]",
        apply: Apply::Worker,
        web: true,
        doc: "models tried in order when the main one fails (max 2 hops)",
    },
    KeySpec {
        path: "effort",
        kind: Kind::Enum(&["off", "low", "medium", "high", "max"]),
        default: "unset (model default)",
        apply: Apply::Worker,
        web: true,
        doc: "reasoning effort sent to the engine",
    },
    KeySpec {
        path: "background_model",
        kind: Kind::Str,
        default: "unset (main model)",
        apply: Apply::Worker,
        web: true,
        doc: "model for background turns (crons, briefings, --background asks)",
    },
    KeySpec {
        path: "sandbox",
        kind: Kind::Enum(&["auto", "fs", "off"]),
        default: "auto",
        apply: Apply::Worker,
        web: true,
        doc: "OS sandbox for bash: auto (fs when a backend exists) | fs | off",
    },
    KeySpec {
        path: "busy_messages",
        kind: Kind::Enum(&["steer", "queue"]),
        default: "steer",
        apply: Apply::Live,
        web: true,
        doc: "a message that arrives mid-turn: steer into the reply, or queue for the next turn",
    },
    KeySpec {
        path: "interrupts",
        kind: Kind::Enum(&["on", "off"]),
        default: "on",
        apply: Apply::Live,
        web: true,
        doc: "a bare short interrupt word (\"stop\", \"wait\", …) mid-turn: abort the cycle and make it the next turn (off = plain busy_messages behavior)",
    },
    KeySpec {
        path: "mode",
        kind: Kind::Enum(&["ask", "accept_edits", "allow", "readonly"]),
        default: "ask",
        apply: Apply::Worker,
        web: true,
        doc: "permission mode: ask asks, accept_edits auto-applies edits, allow asks nothing, readonly never executes (plan only) — the old names (guarded/free/plan) still work",
    },
    KeySpec {
        path: "approval_ttl_secs",
        kind: Kind::Int {
            min: 1,
            max: 86_400,
        },
        default: "900",
        apply: Apply::Live,
        web: true,
        doc: "approval card lifetime; deny on expiry",
    },
    KeySpec {
        path: "turn_grace_secs",
        kind: Kind::Int { min: 1, max: 600 },
        default: "10",
        apply: Apply::Live,
        web: false,
        doc: "grace after /stop before SIGTERM/SIGKILL escalation",
    },
    KeySpec {
        path: "slack.enabled",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Restart,
        web: true,
        doc: "run the Slack workspace app (Socket Mode: outbound WSS, no public endpoint)",
    },
    KeySpec {
        path: "slack.app_token_secret",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Restart,
        web: false,
        doc: "secret-store name of the app-level token (xapp-…, connections:write)",
    },
    KeySpec {
        path: "slack.bot_token_secret",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Restart,
        web: false,
        doc: "secret-store name of the bot token (xoxb-…)",
    },
    KeySpec {
        path: "slack.teams",
        kind: Kind::List,
        default: "[]",
        apply: Apply::Restart,
        web: true,
        doc: "workspace ids allowed to talk to this daemon (T0123…)",
    },
    KeySpec {
        path: "slack.api_base",
        kind: Kind::Str,
        default: "unset (https://slack.com)",
        apply: Apply::Restart,
        web: false,
        doc: "API base override (tests point it at a local fake)",
    },
    KeySpec {
        path: "slack.auto_provision",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Restart,
        web: true,
        doc: "create a user for an unknown sender in an allowed workspace",
    },
    KeySpec {
        path: "discord.enabled",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Restart,
        web: true,
        doc: "run the Discord bot (gateway WebSocket, no public endpoint)",
    },
    KeySpec {
        path: "discord.bot_token_secret",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Restart,
        web: false,
        doc: "secret-store name of the Discord bot token",
    },
    KeySpec {
        path: "discord.guilds",
        kind: Kind::List,
        default: "[]",
        apply: Apply::Restart,
        web: true,
        doc: "guild ids allowed to talk to this daemon",
    },
    KeySpec {
        path: "discord.api_base",
        kind: Kind::Str,
        default: "unset (https://discord.com)",
        apply: Apply::Restart,
        web: false,
        doc: "API base override (tests point it at a local fake)",
    },
    KeySpec {
        path: "discord.auto_provision",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Restart,
        web: true,
        doc: "create a user for an unknown sender in an allowed guild",
    },
    KeySpec {
        path: "whatsapp.enabled",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Restart,
        web: true,
        doc: "answer WhatsApp through a linked-device wacli (self-chat only; link the device with: ka-agent pair whatsapp)",
    },
    KeySpec {
        path: "whatsapp.binary",
        kind: Kind::Str,
        default: "wacli",
        apply: Apply::Restart,
        web: false,
        doc: "the wacli binary (a name on PATH or an absolute path)",
    },
    KeySpec {
        path: "whatsapp.store",
        kind: Kind::Str,
        default: "unset (<data>/whatsapp)",
        apply: Apply::Restart,
        web: false,
        doc: "wacli store directory (linked-device session, message store, send socket)",
    },
    KeySpec {
        path: "whatsapp.download_media",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Restart,
        web: false,
        doc: "let wacli download inbound media into its store",
    },
    KeySpec {
        path: "channels.shared_channel_role",
        kind: Kind::Str,
        default: "channel",
        apply: Apply::Restart,
        web: true,
        doc: "role a shared-channel turn runs as (never a person's memory or grants)",
    },
    KeySpec {
        path: "channels.default_role",
        kind: Kind::Str,
        default: "member",
        apply: Apply::Restart,
        web: true,
        doc: "role an auto-provisioned workspace user gets",
    },
    KeySpec {
        path: "retention.turns_days",
        kind: Kind::Int { min: 0, max: 3650 },
        default: "0",
        apply: Apply::Live,
        web: true,
        doc: "delete turns (and their search rows) older than this many days; 0 keeps forever",
    },
    KeySpec {
        path: "retention.attachments_days",
        kind: Kind::Int { min: 0, max: 3650 },
        default: "0",
        apply: Apply::Live,
        web: true,
        doc: "delete attachment files older than this many days; 0 keeps forever",
    },
    KeySpec {
        path: "retention.strands_days",
        kind: Kind::Int { min: 0, max: 3650 },
        default: "0",
        apply: Apply::Live,
        web: true,
        doc: "delete session strands older than this many days — never one a live, open or retained session still needs; 0 keeps forever",
    },
    KeySpec {
        path: "git.name",
        kind: Kind::Str,
        default: "unset (ka-agent (<username>))",
        apply: Apply::Worker,
        web: true,
        doc: "git author/committer name for agent commits (per-user default: ka-agent (<username>)); unset keeps today's behavior",
    },
    KeySpec {
        path: "git.email",
        kind: Kind::Str,
        default: "unset (<username>@ka-agent.local)",
        apply: Apply::Worker,
        web: true,
        doc: "git author/committer email for agent commits (per-user default: <username>@ka-agent.local); unset keeps today's behavior",
    },
    KeySpec {
        path: "runtime.max_workers",
        kind: Kind::Int { min: 1, max: 64 },
        default: "8",
        apply: Apply::Restart,
        web: true,
        doc: "live engine workers at once (over the cap an idle worker is evicted; a busy pool queues)",
    },
    KeySpec {
        path: "runtime.sandbox_engine",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Restart,
        web: true,
        doc: "wrap each worker in bubblewrap (mount + PID namespace, shared network); measured 2.7x spawn and +12% memory, so off by default",
    },
    KeySpec {
        path: "runtime.sandbox_members",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Restart,
        web: true,
        doc: "wrap non-admin users' workers in bubblewrap even while runtime.sandbox_engine is off (the team case)",
    },
    KeySpec {
        path: "worker_idle_timeout_secs",
        kind: Kind::Int {
            min: 0,
            max: 604_800,
        },
        default: "900",
        apply: Apply::Live,
        web: true,
        doc: "stop an idle worker after this many seconds (0 = keep forever)",
    },
    KeySpec {
        path: "worker_restart.backoff_start_ms",
        kind: Kind::Int {
            min: 1,
            max: 60_000,
        },
        default: "1000",
        apply: Apply::Live,
        web: false,
        doc: "first backoff before a worker restart attempt",
    },
    KeySpec {
        path: "worker_restart.backoff_max_ms",
        kind: Kind::Int {
            min: 1,
            max: 600_000,
        },
        default: "60000",
        apply: Apply::Live,
        web: false,
        doc: "backoff ceiling between worker restarts",
    },
    KeySpec {
        path: "worker_restart.crash_window_secs",
        kind: Kind::Int {
            min: 10,
            max: 86_400,
        },
        default: "600",
        apply: Apply::Live,
        web: false,
        doc: "crash-loop window",
    },
    KeySpec {
        path: "worker_restart.crash_max",
        kind: Kind::Int { min: 1, max: 100 },
        default: "5",
        apply: Apply::Live,
        web: false,
        doc: "crashes inside the window before the crash-loop breaker trips",
    },
    KeySpec {
        path: "turn_watchdog.silent_secs",
        kind: Kind::Int {
            min: 0,
            max: 86_400,
        },
        default: "180",
        apply: Apply::Live,
        web: true,
        doc: "seconds of engine silence before the once-per-turn \"still working\" notice (0 = off)",
    },
    KeySpec {
        path: "turn_watchdog.abort_secs",
        kind: Kind::Int {
            min: 0,
            max: 86_400,
        },
        default: "900",
        apply: Apply::Live,
        web: true,
        doc: "seconds of engine silence before the turn is aborted (0 = never abort)",
    },
    KeySpec {
        path: "budgets.daily_usd",
        kind: Kind::Float { min: 0.0 },
        default: "unset",
        apply: Apply::Live,
        web: true,
        doc: "daily spend cap (USD); asks once when reached",
    },
    KeySpec {
        path: "budgets.daily_tokens",
        kind: Kind::Int {
            min: 0,
            max: 1_000_000_000,
        },
        default: "unset",
        apply: Apply::Live,
        web: true,
        doc: "daily token cap",
    },
    KeySpec {
        path: "ka.engine_layer",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Worker,
        web: false,
        doc: "path to a ka engine layer (ka.toml) merged under ka-agent's own",
    },
    KeySpec {
        path: "ka.posture",
        kind: Kind::Enum(&["standard", "minimal", "local"]),
        default: "unset (standard)",
        apply: Apply::Worker,
        web: true,
        doc: "engine posture: standard (default), minimal (core hands, meter, context hand, overflow-only compact) or local (six coding hands, compact prompt, serial tools — for small local models)",
    },
    KeySpec {
        path: "ka.model_meter",
        kind: Kind::Bool,
        default: "unset (posture default)",
        apply: Apply::Worker,
        web: true,
        doc: "append wire-only resource meter to model-facing step boundaries",
    },
    KeySpec {
        path: "ka.model_edit",
        kind: Kind::Bool,
        default: "unset (posture default)",
        apply: Apply::Worker,
        web: true,
        doc: "expose the engine's append-only context hand (inspect/drop/replace)",
    },
    KeySpec {
        path: "ka.snapshots",
        kind: Kind::Enum(&["files", "git"]),
        default: "unset (files)",
        apply: Apply::Worker,
        web: true,
        doc: "engine /undo snapshot backend: files (per-file) or git (private whole-tree store)",
    },
    KeySpec {
        path: "telegram.enabled",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Restart,
        web: false,
        doc: "enable the Telegram channel",
    },
    KeySpec {
        path: "telegram.token_secret",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Restart,
        web: false,
        doc: "secret-store name of the bot token",
    },
    KeySpec {
        path: "telegram.allow_user_ids",
        kind: Kind::List,
        default: "[]",
        apply: Apply::Restart,
        web: false,
        doc: "deprecated: paired ids, migrated into identities at startup",
    },
    KeySpec {
        path: "telegram.api_base",
        kind: Kind::Str,
        default: "unset (https://api.telegram.org)",
        apply: Apply::Restart,
        web: false,
        doc: "Bot API base override (tests point it at a fake)",
    },
    KeySpec {
        path: "telegram.stream",
        kind: Kind::Bool,
        default: "true",
        apply: Apply::Restart,
        web: false,
        doc: "stream replies as drafts where the API allows",
    },
    KeySpec {
        path: "matrix.enabled",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Restart,
        web: false,
        doc: "enable the Matrix channel",
    },
    KeySpec {
        path: "matrix.homeserver",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Restart,
        web: false,
        doc: "homeserver base URL",
    },
    KeySpec {
        path: "matrix.user_id",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Restart,
        web: false,
        doc: "full Matrix user id of the bot account",
    },
    KeySpec {
        path: "matrix.token_secret",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Restart,
        web: false,
        doc: "secret-store name of the access token",
    },
    KeySpec {
        path: "timezone",
        kind: Kind::Str,
        default: "system zone",
        apply: Apply::Live,
        web: true,
        doc: "operator IANA timezone (e.g. Europe/Madrid)",
    },
    KeySpec {
        path: "language",
        kind: Kind::Enum(&["en", "es"]),
        default: "en",
        apply: Apply::Live,
        web: true,
        doc: "operator language for assistant replies and channel chrome (en|es)",
    },
    KeySpec {
        path: "web.enabled",
        kind: Kind::Bool,
        default: "true",
        apply: Apply::Restart,
        web: false,
        doc: "serve the web panel on 127.0.0.1",
    },
    KeySpec {
        path: "web.port",
        kind: Kind::Int {
            min: 1,
            max: 65_535,
        },
        default: "8480",
        apply: Apply::Restart,
        web: false,
        doc: "web panel port",
    },
    KeySpec {
        path: "web.bind",
        kind: Kind::Str,
        default: "127.0.0.1",
        apply: Apply::Restart,
        web: false,
        doc: "interface the web UI binds (127.0.0.1 by default; 0.0.0.0 only behind TLS/reverse proxy)",
    },
    KeySpec {
        path: "web.public_url",
        kind: Kind::Str,
        default: "unset (local URL)",
        apply: Apply::Restart,
        web: false,
        doc: "public base URL printed in login/pairing links (https://agent.example.com)",
    },
    KeySpec {
        path: "calendar.digest_time",
        kind: Kind::Str,
        default: "08:00",
        apply: Apply::Live,
        web: true,
        doc: "local clock time of the daily calendar digest (HH:MM); applies live to existing digest crons",
    },
    KeySpec {
        path: "search.provider",
        kind: Kind::Enum(&["tavily", "brave", "bing"]),
        default: "unset (search off)",
        apply: Apply::Worker,
        web: true,
        doc: "web-search provider for the engine (section absent = off)",
    },
    KeySpec {
        path: "search.base_url",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Worker,
        web: false,
        doc: "search API base override",
    },
    KeySpec {
        path: "mcp",
        kind: Kind::Table,
        default: "[]",
        apply: Apply::Worker,
        web: false,
        doc: "operator-declared MCP servers ([[mcp]] array)",
    },
    KeySpec {
        path: "hooks",
        kind: Kind::Table,
        default: "[]",
        // The agent-event hook surface is built once at startup
        // (`host.rs`); a reload cannot rebuild it, so say "restart".
        apply: Apply::Restart,
        web: false,
        doc: "operator hooks ([[hooks]]: on, command, optional tool/timeout_secs)",
    },
    KeySpec {
        path: "voice.provider",
        kind: Kind::Enum(&["openai", "groq", "local"]),
        default: "unset (voice off)",
        apply: Apply::Restart,
        web: false,
        doc: "voice-note transcription provider",
    },
    KeySpec {
        path: "voice.base_url",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Restart,
        web: false,
        doc: "transcription API base (required for local)",
    },
    KeySpec {
        path: "voice.model",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Restart,
        web: false,
        doc: "transcription model",
    },
    KeySpec {
        path: "voice.out",
        kind: Kind::Bool,
        default: "unset (voice off)",
        apply: Apply::Live,
        web: true,
        doc: "also reply as voice notes (/audio/speech on the voice provider) on the channels that can send audio",
    },
    KeySpec {
        path: "voice.out_model",
        kind: Kind::Str,
        default: "unset (per provider: tts-1 | playai-tts)",
        apply: Apply::Live,
        web: false,
        doc: "speech model; required for a local server",
    },
    KeySpec {
        path: "voice.out_voice",
        kind: Kind::Str,
        default: "unset (per provider: alloy | Celeste-PlayAI)",
        apply: Apply::Live,
        web: false,
        doc: "voice the speech model speaks with",
    },
    KeySpec {
        path: "notify.quiet_hours",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Live,
        web: true,
        doc: "hold scheduled prompts inside this local window (22:00-07:00)",
    },
    KeySpec {
        path: "approvals.auto_review",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Worker,
        web: true,
        doc: "a cheap model pre-screens reviewable asks",
    },
    KeySpec {
        path: "grants.install",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Worker,
        web: true,
        doc: "let app installs run without asking (sudo apt, npm -g, pip, cargo, go, nix)",
    },
    KeySpec {
        path: "grants.full",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Worker,
        web: true,
        doc: "full access: sandbox off, installs granted, path denies ignored",
    },
    KeySpec {
        path: "grants.advisory",
        kind: Kind::Bool,
        default: "true",
        apply: Apply::Live,
        web: true,
        doc: "keep the one-line full-access warning in status and doctor",
    },
    KeySpec {
        path: "grants.path",
        kind: Kind::Table,
        default: "[]",
        apply: Apply::Worker,
        web: false,
        doc: "per-directory grants ([[grants.path]]: dir, access allow|ask|deny)",
    },
    KeySpec {
        path: "tools.disable",
        kind: Kind::List,
        default: "[]",
        apply: Apply::Worker,
        web: false,
        doc: "engine feature specs disabled for every worker (subtractive: tool:bash, mcp:github, …)",
    },
    KeySpec {
        path: "role",
        kind: Kind::Table,
        default: "[]",
        apply: Apply::Worker,
        web: false,
        doc: "roles for linked identities ([[role]]: name, mode, allow/disable, workspace, budget, commands, grants)",
    },
    KeySpec {
        path: "memory.extraction_min_turns",
        kind: Kind::Int { min: 0, max: 1000 },
        default: "5",
        apply: Apply::Live,
        web: true,
        doc: "recorded turns a session needs before memory_propose is allowed (warm-up gate; 0 = off)",
    },
    KeySpec {
        path: "memory.max_context_tokens",
        kind: Kind::Int {
            min: 500,
            max: 8000,
        },
        default: "2000",
        apply: Apply::Live,
        web: true,
        doc: "combined per-prompt memory context cap: compiled MEMORY.md estimate plus the recall block",
    },
    KeySpec {
        path: "memory.recall.enabled",
        kind: Kind::Bool,
        default: "true",
        apply: Apply::Live,
        web: true,
        doc: "inject the bounded recalled-memory block into interactive turns",
    },
    KeySpec {
        path: "memory.recall.top_k",
        kind: Kind::Int { min: 1, max: 20 },
        default: "6",
        apply: Apply::Live,
        web: true,
        doc: "maximum items in the recalled-memory block",
    },
    KeySpec {
        path: "memory.recall.budget_tokens",
        kind: Kind::Int {
            min: 100,
            max: 2000,
        },
        default: "600",
        apply: Apply::Live,
        web: true,
        doc: "token budget for the recalled-memory block itself",
    },
    KeySpec {
        path: "memory.embeddings.provider",
        kind: Kind::Enum(&["none", "openai", "ollama", "local"]),
        default: "none",
        apply: Apply::Live,
        web: true,
        doc: "optional embedding backend: none, an OpenAI-compatible endpoint, Ollama, or local fastembed",
    },
    KeySpec {
        path: "memory.embeddings.base_url",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Live,
        web: true,
        doc: "HTTP embeddings base URL (the /v1/embeddings path is appended when absent)",
    },
    KeySpec {
        path: "memory.embeddings.model",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Live,
        web: true,
        doc: "embedding model name (HTTP) or local name: embeddinggemma-300m, embeddinggemma-300m-q4, all-minilm-l6-v2, qwen3-embedding-0.6b",
    },
    KeySpec {
        path: "memory.embeddings.dimensions",
        kind: Kind::Int { min: 0, max: 8192 },
        default: "unset",
        apply: Apply::Live,
        web: true,
        doc: "expected embedding dimension; 0 discovers it from the backend",
    },
    KeySpec {
        path: "memory.embeddings.api_key",
        kind: Kind::Str,
        default: "unset",
        apply: Apply::Live,
        web: false,
        doc: "API key or secret:<name> reference for the embeddings endpoint",
    },
    KeySpec {
        path: "memory.embeddings.timeout_secs",
        kind: Kind::Int { min: 1, max: 300 },
        default: "20",
        apply: Apply::Live,
        web: true,
        doc: "per-request timeout for the HTTP embeddings backend",
    },
    KeySpec {
        path: "memory.embeddings.batch_size",
        kind: Kind::Int { min: 1, max: 128 },
        default: "16",
        apply: Apply::Live,
        web: true,
        doc: "texts per embedding request",
    },
    KeySpec {
        path: "memory.rerank.enabled",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Live,
        web: true,
        doc: "rerank recalled memory with a local cross-encoder (needs a local-embeddings build)",
    },
    KeySpec {
        path: "memory.rerank.model",
        kind: Kind::Str,
        default: "BAAI/bge-reranker-v2-m3",
        apply: Apply::Live,
        web: true,
        doc: "local reranker name; downloaded on first use under <data>/models",
    },
    KeySpec {
        path: "memory.dream.enabled",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Live,
        web: true,
        doc: "allow /memory dream to extract reviewable candidates from an idle session",
    },
    KeySpec {
        path: "memory.dream.auto",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Live,
        web: true,
        doc: "run the dream pass by itself once a session has been idle for memory.dream.idle_hours (needs memory.dream.enabled)",
    },
    KeySpec {
        path: "memory.dream.idle_hours",
        kind: Kind::Int { min: 0, max: 720 },
        default: "3",
        apply: Apply::Live,
        web: true,
        doc: "hours a session must be idle before the dream extractor may read it",
    },
    KeySpec {
        path: "memory.dream.min_turns",
        kind: Kind::Int { min: 0, max: 1000 },
        default: "10",
        apply: Apply::Live,
        web: true,
        doc: "eligible turns a session needs before dream extraction",
    },
    KeySpec {
        path: "memory.dream.max_candidates",
        kind: Kind::Int { min: 1, max: 20 },
        default: "5",
        apply: Apply::Live,
        web: true,
        doc: "maximum memory candidates one dream pass may create",
    },
    KeySpec {
        path: "memory.dream.timeout_secs",
        kind: Kind::Int { min: 10, max: 600 },
        default: "120",
        apply: Apply::Live,
        web: true,
        doc: "deadline for the no-tool dream extraction child",
    },
    KeySpec {
        path: "checkpoint.enabled",
        kind: Kind::Bool,
        default: "true",
        apply: Apply::Live,
        web: true,
        doc: "snapshot the workspace before every approved write (the /rewind safety net)",
    },
    KeySpec {
        path: "checkpoint.keep_days",
        kind: Kind::Int { min: 1, max: 3650 },
        default: "30",
        apply: Apply::Live,
        web: true,
        doc: "how long checkpoint rows and their shadow repos live (destructive pruning)",
    },
    KeySpec {
        path: "scout.enabled",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Worker,
        web: true,
        doc: "offer kagent__scout (a read-only research child) to the model",
    },
    KeySpec {
        path: "scout.max_concurrent",
        kind: Kind::Int { min: 1, max: 8 },
        default: "2",
        apply: Apply::Live,
        web: true,
        doc: "scout children allowed to run at once (the rest queue, then busy)",
    },
    KeySpec {
        path: "scout.timeout_secs",
        kind: Kind::Int { min: 10, max: 119 },
        default: "90",
        apply: Apply::Live,
        web: true,
        doc: "per-child deadline (kept under the __mcp relay's 120 s read timeout)",
    },
    KeySpec {
        path: "scout.max_summary_chars",
        kind: Kind::Int {
            min: 500,
            max: 60000,
        },
        default: "6000",
        apply: Apply::Live,
        web: true,
        doc: "cap on the summary a scout returns to its parent",
    },
    KeySpec {
        path: "delegate.enabled",
        kind: Kind::Bool,
        default: "false",
        apply: Apply::Worker,
        web: true,
        doc: "offer kagent__delegate (a supervised child that may write, inside the session's own posture)",
    },
    KeySpec {
        path: "delegate.max_concurrent",
        kind: Kind::Int { min: 1, max: 8 },
        default: "1",
        apply: Apply::Live,
        web: true,
        doc: "delegate children allowed to run at once (the rest answer busy)",
    },
    KeySpec {
        path: "delegate.timeout_secs",
        kind: Kind::Int { min: 30, max: 3600 },
        default: "900",
        apply: Apply::Live,
        web: true,
        doc: "per-child deadline, approval cards included",
    },
    KeySpec {
        path: "delegate.max_report_chars",
        kind: Kind::Int {
            min: 500,
            max: 60000,
        },
        default: "6000",
        apply: Apply::Live,
        web: true,
        doc: "cap on the report a finished delegate feeds back into the session",
    },
    KeySpec {
        path: "recap.idle_minutes",
        kind: Kind::Int { min: 0, max: 1440 },
        default: "0",
        apply: Apply::Worker,
        web: true,
        doc: "minutes of quiet before the engine recaps where the session stands (needs background_model); 0 turns recaps off",
    },
];

/// Exact key lookup, else the longest registered table prefix.
pub fn lookup(path: &str) -> Option<&'static KeySpec> {
    if let Some(k) = KEYS.iter().find(|k| k.path == path) {
        return Some(k);
    }
    // longest table prefix: `mcp.<i>.<field>` belongs to the `mcp` spec
    KEYS.iter()
        .filter(|k| k.kind == Kind::Table && path.starts_with(&format!("{}.", k.path)))
        .max_by_key(|k| k.path.len())
}

/// True when `path` names a section (a table) that registered keys live
/// under — `search`, `voice`, `budgets`, … `config get`/`unset` accept a
/// whole section; exact keys and [`Kind::Table`] entries (`mcp`, `hooks`)
/// stay [`lookup`]'s business.
pub fn is_section(path: &str) -> bool {
    KEYS.iter().any(|k| {
        k.path
            .strip_prefix(path)
            .is_some_and(|rest| rest.starts_with('.'))
    })
}

/// The closest registered path within edit distance 3, when one exists.
pub fn suggest(path: &str) -> Option<&'static str> {
    fn distance(a: &str, b: &str) -> usize {
        // bounded Levenshtein; anything past 3 counts as 4
        let b: Vec<char> = b.chars().collect();
        let mut prev: Vec<usize> = (0..=b.len()).collect();
        for (i, ca) in a.chars().enumerate() {
            let mut cur = vec![i + 1];
            for (j, cb) in b.iter().enumerate() {
                let cost = usize::from(ca != *cb);
                cur.push((prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1));
            }
            prev = cur;
            if prev.iter().min().unwrap_or(&4) > &3 {
                return 4;
            }
        }
        *prev.last().unwrap_or(&4)
    }
    let mut best: Option<(usize, &'static str)> = None;
    for k in KEYS {
        let d = distance(path, k.path);
        if d <= 3 && best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, k.path));
        }
    }
    best.map(|(_, p)| p)
}

fn value_at<'v>(root: &'v toml::Value, path: &str) -> Option<&'v toml::Value> {
    let mut cur = root;
    for part in path.split('.') {
        cur = cur.get(part)?;
    }
    Some(cur)
}

/// Which registered keys differ between two configs (serialization diff,
pub fn changed(
    old: &crate::config::DaemonConfig,
    new: &crate::config::DaemonConfig,
) -> Vec<&'static KeySpec> {
    let (Ok(old), Ok(new)) = (toml::Value::try_from(old), toml::Value::try_from(new)) else {
        return KEYS.iter().collect();
    };
    KEYS.iter()
        .filter(|k| value_at(&old, k.path) != value_at(&new, k.path))
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::config::DaemonConfig;

    /// Walk every leaf of a toml value as `a.b.c` paths.
    fn leaf_paths(v: &toml::Value, prefix: &str, out: &mut Vec<String>) {
        match v {
            toml::Value::Table(t) => {
                for (k, val) in t {
                    leaf_paths(val, &format!("{prefix}{k}."), out);
                }
            }
            toml::Value::Array(a) => {
                if !a.is_empty() {
                    out.push(prefix.trim_end_matches('.').to_string());
                }
            }
            _ => out.push(prefix.trim_end_matches('.').to_string()),
        }
    }

    #[test]
    fn every_leaf_of_default_and_full_fixture_is_registered() {
        let mut paths = Vec::new();
        leaf_paths(
            &toml::Value::try_from(DaemonConfig::default()).unwrap(),
            "",
            &mut paths,
        );
        let fixture = toml::from_str::<DaemonConfig>(
            "workspace = \"/tmp/ws\"\nmodel = \"zai/glm-5.3\"\nfallback = [\"x\"]\nmode = \"free\"\ntimezone = \"Europe/Madrid\"\n\
             [budgets]\ndaily_usd = 5.0\ndaily_tokens = 100000\n\
             [ka]\nengine_layer = \"/tmp/ka.toml\"\nposture = \"minimal\"\nmodel_meter = true\nmodel_edit = false\nsnapshots = \"git\"\n\
             [telegram]\nenabled = true\ntoken_secret = \"tg\"\nallow_user_ids = [1]\napi_base = \"http://x\"\nstream = false\n\
             [matrix]\nenabled = true\nhomeserver = \"http://h\"\nuser_id = \"@a:b\"\ntoken_secret = \"mx\"\n\
             [web]\nenabled = true\nport = 9000\n\
             [calendar]\ndigest_time = \"07:30\"\n\
             [search]\nprovider = \"brave\"\nbase_url = \"http://s\"\n\
             [[mcp]]\nname = \"demo\"\nurl = \"http://m\"\n\
             [voice]\nprovider = \"local\"\nbase_url = \"http://v\"\nmodel = \"whisper\"\n\
             [notify]\nquiet_hours = \"22:00-07:00\"\n\
             [approvals]\nauto_review = true\n",
        )
        .unwrap();
        leaf_paths(&toml::Value::try_from(fixture).unwrap(), "", &mut paths);
        for p in paths {
            assert!(lookup(&p).is_some(), "unregistered config key: {p}");
        }
    }

    #[test]
    fn scalar_defaults_match_the_serialized_default() {
        let def = toml::Value::try_from(DaemonConfig::default()).unwrap();
        for k in KEYS.iter().filter(|k| k.kind != Kind::Table) {
            let actual = value_at(&def, k.path);
            match actual {
                None => assert!(
                    k.default.contains("unset")
                        || k.default.contains("system")
                        || k.default.contains("search off")
                        || k.default.contains("voice off"),
                    "{}: default is absent but spec says {:?}",
                    k.path,
                    k.default
                ),
                Some(v) => {
                    let rendered = match v {
                        toml::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    // numeric equality, not textual (1.0 vs 1); strings
                    // compare exactly except the documented "unset (…)"
                    // placeholders
                    if let (Ok(a), Ok(b)) = (rendered.parse::<f64>(), k.default.parse::<f64>()) {
                        assert_eq!(a, b, "{}: default {:?}", k.path, k.default);
                    } else if k.default != "unset" && !k.default.contains('(') {
                        assert_eq!(rendered, k.default, "{}: default {:?}", k.path, k.default);
                    }
                }
            }
        }
    }

    #[test]
    fn lookup_resolves_prefixes_and_suggests_near_misses() {
        assert!(lookup("mcp").is_some());
        assert_eq!(lookup("mcp.0.name").unwrap().path, "mcp");
        assert!(lookup("nope").is_none());
        assert_eq!(suggest("budget.daily_usd"), Some("budgets.daily_usd"));
        assert_eq!(suggest("timezone2"), Some("timezone"));
        assert_eq!(suggest("aaaaaaaaaaaaaaaa"), None);
    }

    #[test]
    fn sections_resolve_whole_tables_but_leaves_stay_leaves() {
        assert!(is_section("search"));
        assert!(is_section("voice"));
        assert!(is_section("budgets"));
        assert!(!is_section("search.provider"));
        assert!(!is_section("mcp"));
        assert!(!is_section("nope"));
        assert!(!is_section(""));
    }

    /// `hooks` shapes the agent-event surface `host.rs` builds once at
    /// startup, so the reload report must say "restart", never "applied".
    #[test]
    fn hooks_change_requires_a_restart() {
        let old = DaemonConfig::default();
        let mut new = old.clone();
        new.hooks.push(crate::config::HookSpec {
            on: "turn_finished".into(),
            command: "true".into(),
            tool: None,
            timeout_secs: None,
        });
        let changed = changed(&old, &new);
        let paths: Vec<_> = changed.iter().map(|k| k.path).collect();
        assert_eq!(paths, vec!["hooks"]);
        // runtime::reload_config partitions exactly on this: a Restart
        // key lands in `restart_required`, never in `applied`.
        assert_eq!(changed[0].apply, Apply::Restart);
    }

    #[test]
    fn changed_reports_only_differing_keys() {
        let old = DaemonConfig::default();
        let mut new = old.clone();
        new.mode = "allow".to_string();
        new.web.port = 9999;
        let changed = changed(&old, &new);
        let paths: Vec<_> = changed.iter().map(|k| k.path).collect();
        assert_eq!(paths, vec!["mode", "web.port"]);
        assert!(changed[0].apply == Apply::Worker);
        assert!(changed[1].apply == Apply::Restart);
    }

    /// D2: the registry is the schema's one source of truth (`config
    /// schema`, the web form) — its int bounds must equal the edges
    /// `DaemonConfig::validate` accepts, or the file/CLI and the schema
    /// disagree.
    #[test]
    fn registry_int_bounds_match_validate_edges() {
        let approval = lookup("approval_ttl_secs").unwrap();
        assert!(matches!(
            approval.kind,
            Kind::Int {
                min: 1,
                max: 86_400
            }
        ));
        let mut cfg = DaemonConfig {
            approval_ttl_secs: 1,
            ..DaemonConfig::default()
        };
        assert!(cfg.validate().is_ok());
        cfg.approval_ttl_secs = 0;
        assert!(cfg.validate().is_err());

        let idle = lookup("worker_idle_timeout_secs").unwrap();
        assert!(matches!(
            idle.kind,
            Kind::Int {
                min: 0,
                max: 604_800
            }
        ));
        cfg.approval_ttl_secs = 900;
        cfg.worker_idle_timeout_secs = 604_800;
        assert!(cfg.validate().is_ok());
        cfg.worker_idle_timeout_secs = 604_801;
        assert!(cfg.validate().is_err());

        let recap = lookup("recap.idle_minutes").unwrap();
        assert!(matches!(recap.kind, Kind::Int { min: 0, max: 1_440 }));
        assert_eq!(recap.apply, Apply::Worker);
        cfg.worker_idle_timeout_secs = 900;
        cfg.recap.idle_minutes = 1_440;
        assert!(cfg.validate().is_ok());
        cfg.recap.idle_minutes = 1_441;
        assert!(cfg.validate().is_err());
    }
}

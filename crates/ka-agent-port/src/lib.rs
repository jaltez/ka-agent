//! The stable Ka boundary (SEED.md §3.4, `docs/contract/ka-port.md`).
//!
//! This is the only crate that knows ka types. Above it, everything is
//! written against [`KaPort`] / [`PortEvent`]; below it, [`worker`] is
//! the code that runs inside a worker process (`ka-agent __worker`),
//! linking the pinned Ka crates and hosting one engine per session over
//! the NDJSON envelope in [`proto`] (`docs/contract/worker-protocol.md`).
//!
//! - [`port`] — the boundary trait and the subprocess-worker client.
//! - [`proto`] — the daemon ↔ worker wire envelope.
//! - [`images`] — the image inputs a turn's `@path` references name.
//! - [`worker`] — the worker-side engine host.
//! - [`scenario`] — the scripted speaker for deterministic, network-free
//!   tests and e2e runs.
//! - [`strand`] — strand files read from the daemon side (the HTML
//!   export, the retention sweep), over `ka_strand` without an engine.

pub mod catalog;
pub mod engine_layer;
pub mod images;
pub mod port;
pub mod proto;
pub mod registry;
pub mod scenario;
pub mod strand;
pub mod token_lock;
pub mod worker;

pub use port::{
    BoxFut, GuardGrants, KaPort, OpenRequest, PortError, PortEvent, PortSession,
    SIDE_ANSWER_UNAVAILABLE, StrandSelector, WorkerEnv, WorkerPort, kill_process_tree,
};
pub use proto::{ImagePayload, StrandSel, WorkerCommand, WorkerEvent};
pub use scenario::{Scenario, ScenarioSpeaker, Step};
pub use strand::{StrandGc, export_html, gc_strands};
pub use worker::{WorkerRun, run_worker, spill_path};

/// The ka-harness content this build is pinned to (`Cargo.toml`):
/// `v0.14.1` rev `99cd108` — everything of v0.13.0 (`posture = "minimal"`,
/// the append-only `context` hand, model meter, private-repo git
/// snapshots, refusal detection, history repair) plus the two-phase
/// tool-intent WAL (a crashed turn names its interrupted tool on
/// reopen), per-model tool dialects with edit-repair telemetry,
/// hash-anchored line edits, the prompt-cache firewall, bash output
/// compaction, MCP 2026-07-28 stateless transport, `.git` internals
/// protection, and hardened sensitive reads, patch parsing and secret
/// redaction. What Ka Agent does with the rest is recorded in
/// `docs/design/harness-0.12-integration.md`.
/// `doctor` reports it and backups record it;
/// `scripts/check-ka-deps.sh` verifies it matches the manifest.
pub const KA_PIN: &str = "99cd108";

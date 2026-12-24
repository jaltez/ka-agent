//! Worker environment pinning and the open request. Split from port.rs
//! (moves only).

use std::path::PathBuf;

use tokio::process::Command;

/// Which strand an open attaches to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StrandSelector {
    /// Create a fresh strand.
    New,
    /// Resume the strand at this file path.
    Path(PathBuf),
}

/// The worker's pinned environment (SEED §3.1.5 / §6.4, validation §7):
/// the worker must never inherit the operator's interactive Ka state or
/// ambient credentials, or it silently uses the operator's model, mode
/// and keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkerEnv {
    /// `HOME` for the worker (compiled `MEMORY.md`, skills).
    pub home: PathBuf,
    /// `KA_DATA_DIR` (strands, waypoints).
    pub data_dir: PathBuf,
    /// `XDG_STATE_HOME` (spills, trust store, jobs).
    pub state_dir: PathBuf,
    /// `XDG_CACHE_HOME` (feeds the sandbox allowlist).
    pub cache_dir: PathBuf,
    /// `KA_AGENT_DATA_DIR` for the worker and its spawned MCP bridge.
    pub agent_data_root: PathBuf,
    /// Paths the engine's file tools may never write (`__guard` list).
    pub guard_write: Vec<PathBuf>,
    /// Paths the engine's file tools may never read (`__guard` list).
    pub guard_read: Vec<PathBuf>,
    /// The acting user's name, pinned into the MCP bridge's env so its relay
    /// attributes every tool call (per-user context under concurrency).
    pub tool_context: Option<String>,
    /// Grant decisions the `__guard` hook enforces or pre-approves.
    pub guard_grants: GuardGrants,
    /// Git author/committer identity (name, email) pinned into the
    /// worker's env so any git the engine's shell tool runs commits under
    /// the agent's, not the operator's, identity. `None` pins nothing
    /// (today's behavior).
    pub git: Option<(String, String)>,
    /// Open without the `kagent` bridge (`KA_AGENT_NO_BRIDGE`): a
    /// daemon-run child — scout, dream, preflight, delegate — never holds
    /// a bridge tool, and the bridge's handshake would queue behind the
    /// tool call that started the child.
    pub no_bridge: bool,
}

/// What the `__guard` hook may pre-approve or deny beyond the protected
/// lists, serialized as `KA_AGENT_GUARD_GRANTS`. Absent env = all-false:
/// the hook's grant logic stays off and behavior is unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuardGrants {
    /// `grants.install` (implicitly true under `full`): install-class
    /// commands are pre-approved instead of denied.
    pub install: bool,
    /// `grants.full`: deny dirs and the install gate are skipped,
    /// bash and file writes are pre-approved. Self-protection stays.
    pub full: bool,
    /// `[[grants.path]]` deny dirs: blocked for bash and file tools.
    pub deny: Vec<PathBuf>,
    /// `[[grants.path]]` allow dirs: `write`/`edit` inside them are
    /// pre-approved (N dirs behave identically — no first-rule quirk).
    pub allow: Vec<PathBuf>,
    /// No operator gate remains for bash (`mode = "allow"` or `full`),
    /// so the whole data root is protected, not just the file list.
    pub hard: bool,
    /// The daemon's home (the operator's `~`): the built-in sensitive list
    /// expands its `~/.ssh`-style entries against it, beside the hook's
    /// own HOME.
    pub home: Option<PathBuf>,
}

impl GuardGrants {
    /// The JSON the hook reads. Keep in sync with `__guard`'s parser.
    fn to_env_json(&self) -> String {
        serde_json::json!({
            "install": self.install,
            "full": self.full,
            "hard": self.hard,
            "deny": self.deny.iter().map(|d| d.to_string_lossy()).collect::<Vec<_>>(),
            "allow": self.allow.iter().map(|d| d.to_string_lossy()).collect::<Vec<_>>(),
            "home": self.home.as_ref().map(|h| h.to_string_lossy().into_owned()),
        })
        .to_string()
    }
}

/// Env-var name markers whose values are ambient operator credentials —
/// never allowed into a worker. Provider secrets are injected per
/// session by the runtime, not inherited.
const SECRET_MARKERS: &[&str] = &["KEY", "TOKEN", "SECRET", "PASSWORD", "AUTH"];

fn is_secret_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_MARKERS.iter().any(|m| upper.contains(m))
}

/// Whether an ambient variable may reach a worker: nothing under the
/// engine's own `KA_` namespace, nothing credential-shaped. ka-engine
/// reads `KA_SAFEMODE`, `KA_TTY` and `KA_DEBUG_SETTLE` in-process — and
/// safe mode also strips the guard hooks — so an inherited `KA_*` would
/// move the worker's posture behind the daemon's back. Every `KA_*`
/// variable a worker does see is one the daemon pins below (`KA_DATA_DIR`
/// and the `KA_AGENT_*` guard and tool-context variables).
fn is_inherited(name: &str) -> bool {
    !name.starts_with("KA_") && !is_secret_name(name)
}

impl WorkerEnv {
    /// Prepare a worker [`Command`]'s environment: keep the ambient
    /// variables except credential-shaped ones (matched
    /// case-insensitively on the name) and the engine's own `KA_*`
    /// controls, then pin the five isolation-critical variables.
    /// `XDG_CONFIG_HOME` is pinned because ka's user config layer
    /// resolves through it, bypassing `HOME` (validation finding F-2).
    pub fn sanitize(&self, cmd: &mut Command) {
        let keep: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
            .filter(|(name, _)| name.to_str().is_some_and(is_inherited))
            .collect();
        cmd.env_clear().envs(keep);
        cmd.env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_STATE_HOME", &self.state_dir)
            .env("XDG_CACHE_HOME", &self.cache_dir)
            .env("KA_DATA_DIR", &self.data_dir)
            .env("KA_AGENT_DATA_DIR", &self.agent_data_root);
        if !self.guard_write.is_empty()
            && let Ok(joined) = std::env::join_paths(&self.guard_write)
        {
            cmd.env("KA_AGENT_GUARD_WRITE", joined);
        }
        if !self.guard_read.is_empty()
            && let Ok(joined) = std::env::join_paths(&self.guard_read)
        {
            cmd.env("KA_AGENT_GUARD_READ", joined);
        }
        if let Some(user) = &self.tool_context {
            cmd.env("KA_AGENT_TOOLCTX", user);
        }
        if let Some((name, email)) = &self.git {
            cmd.env("GIT_AUTHOR_NAME", name)
                .env("GIT_AUTHOR_EMAIL", email)
                .env("GIT_COMMITTER_NAME", name)
                .env("GIT_COMMITTER_EMAIL", email);
        }
        // Always sent (all-false by default): the hook's parser treats
        // absence as all-false, so older daemons stay compatible.
        cmd.env("KA_AGENT_GUARD_GRANTS", self.guard_grants.to_env_json());
        if self.no_bridge {
            cmd.env("KA_AGENT_NO_BRIDGE", "1");
        }
    }
}

/// Everything one open needs.
#[derive(Debug, Clone)]
pub struct OpenRequest {
    /// Working directory (also the strand-storage key).
    pub workspace: PathBuf,
    /// Fresh strand or resume-by-path.
    pub strand: StrandSelector,
    /// Model selector re-asserted after attach.
    pub model: Option<String>,
    /// Permission mode re-asserted after attach (`ask` default).
    pub mode: Option<String>,
    /// Ka engine layer TOML applied below the worker's security overlay.
    pub engine_layer_toml: Option<String>,
    /// Isolation environment for the worker process.
    pub env: WorkerEnv,
    /// Worker binary to spawn.
    pub binary: PathBuf,
    /// Extra argv before the worker protocol flags, e.g. `["__worker"]`
    /// when the binary is a multi-command app.
    pub worker_args: Vec<String>,
    /// Scripted-speaker scenario (tests / e2e; `None` in production).
    pub scenario: Option<PathBuf>,
    /// Exact tool names the approval profile never asks about.
    pub auto_allow: Vec<String>,
}

impl Default for OpenRequest {
    fn default() -> Self {
        Self {
            workspace: PathBuf::new(),
            strand: StrandSelector::New,
            model: None,
            mode: None,
            engine_layer_toml: None,
            env: WorkerEnv::default(),
            binary: PathBuf::new(),
            worker_args: Vec::new(),
            scenario: None,
            auto_allow: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn secret_name_filter_matches_markers_case_insensitively() {
        for name in [
            "ANTHROPIC_API_KEY",
            "Zai_Api_Key",
            "GITHUB_TOKEN",
            "SECRET_CODE",
            "MY_PASSWORD",
            "SSH_AUTH_SOCK",
            "AUTHORIZATION",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in ["PATH", "HOME", "LANG", "TERM", "KA_DATA_DIR", "MODELS"] {
            assert!(!is_secret_name(name), "{name}");
        }
    }

    #[test]
    fn the_engine_ka_namespace_is_never_inherited() {
        // Read in-process by ka-engine; safe mode even strips the guard
        // hooks. A worker gets only the KA_* the daemon pins itself.
        for name in [
            "KA_SAFEMODE",
            "KA_TTY",
            "KA_DEBUG_SETTLE",
            "KA_MODEL",
            "KA_MODE",
            "KA_SESSION_PROFILE",
            "KA_DATA_DIR",
            "KA_AGENT_GUARD_GRANTS",
        ] {
            assert!(!is_inherited(name), "{name}");
        }
        for name in [
            "PATH",
            "HOME",
            "LANG",
            "TERM",
            "CARGO_HOME",
            "XDG_RUNTIME_DIR",
        ] {
            assert!(is_inherited(name), "{name}");
        }
        // `GIT_AUTHOR_NAME` carries the AUTH marker, so it was never
        // inherited — the daemon pins the agent's git identity itself.
        assert!(!is_inherited("GIT_AUTHOR_NAME"));
        assert!(!is_inherited("ANTHROPIC_API_KEY"));
    }

    #[tokio::test]
    async fn sanitize_pins_isolation_and_strips_credentials() {
        let root = std::env::temp_dir().join(format!("ka-port-sanitize-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        let env = WorkerEnv {
            tool_context: None,
            home: root.join("home"),
            data_dir: root.join("ka"),
            state_dir: root.join("state"),
            cache_dir: root.join("cache"),
            agent_data_root: root.clone(),
            guard_write: Vec::new(),
            guard_read: Vec::new(),
            guard_grants: GuardGrants::default(),
            git: None,
            no_bridge: false,
        };
        let mut cmd = Command::new("env");
        env.sanitize(&mut cmd);
        // ambient credentials visible to the test process must not survive
        let output = cmd.output().await.unwrap().stdout;
        let text = String::from_utf8_lossy(&output);
        assert!(
            text.contains(&format!("HOME={}\n", root.join("home").display())),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "XDG_CONFIG_HOME={}\n",
                root.join("home/.config").display()
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "XDG_STATE_HOME={}\n",
                root.join("state").display()
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "XDG_CACHE_HOME={}\n",
                root.join("cache").display()
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!("KA_DATA_DIR={}\n", root.join("ka").display())),
            "{text}"
        );
        assert!(!text.contains("ANTHROPIC_API_KEY"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn sanitize_carries_guard_grants_json() {
        let root = std::env::temp_dir().join(format!("ka-port-grants-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        let env = WorkerEnv {
            tool_context: None,
            home: root.join("home"),
            guard_grants: GuardGrants {
                install: true,
                full: false,
                deny: vec![PathBuf::from("/srv/nope")],
                allow: vec![PathBuf::from("/srv/ok")],
                hard: true,
                home: Some(PathBuf::from("/home/op")),
            },
            ..WorkerEnv::default()
        };
        let mut cmd = Command::new("env");
        env.sanitize(&mut cmd);
        let output = cmd.output().await.unwrap().stdout;
        let text = String::from_utf8_lossy(&output);
        let line = text
            .lines()
            .find(|l| l.starts_with("KA_AGENT_GUARD_GRANTS="))
            .unwrap_or_else(|| panic!("no grants env in: {text}"));
        let v: serde_json::Value =
            serde_json::from_str(line.trim_start_matches("KA_AGENT_GUARD_GRANTS=")).unwrap();
        assert_eq!(v["install"], serde_json::json!(true));
        assert_eq!(v["full"], serde_json::json!(false));
        assert_eq!(v["hard"], serde_json::json!(true));
        assert_eq!(v["deny"], serde_json::json!(["/srv/nope"]));
        assert_eq!(v["allow"], serde_json::json!(["/srv/ok"]));
        assert_eq!(v["home"], serde_json::json!("/home/op"));
        let _ = std::fs::remove_dir_all(&root);
    }
    async fn git_env_output(git: Option<(String, String)>) -> String {
        let env = WorkerEnv {
            git,
            ..WorkerEnv::default()
        };
        let mut cmd = Command::new("env");
        env.sanitize(&mut cmd);
        String::from_utf8_lossy(&cmd.output().await.unwrap().stdout).to_string()
    }

    #[tokio::test]
    async fn sanitize_pins_git_identity_when_configured() {
        let text = git_env_output(Some((
            "ka-agent (alice)".to_string(),
            "alice@ka-agent.local".to_string(),
        )))
        .await;
        assert!(
            text.contains("GIT_AUTHOR_NAME=ka-agent (alice)\n")
                && text.contains("GIT_AUTHOR_EMAIL=alice@ka-agent.local\n")
                && text.contains("GIT_COMMITTER_NAME=ka-agent (alice)\n")
                && text.contains("GIT_COMMITTER_EMAIL=alice@ka-agent.local\n"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn sanitize_leaves_git_env_unchanged_when_unset() {
        let text = git_env_output(None).await;
        assert!(
            !text.contains("GIT_AUTHOR_NAME=")
                && !text.contains("GIT_AUTHOR_EMAIL=")
                && !text.contains("GIT_COMMITTER_NAME=")
                && !text.contains("GIT_COMMITTER_EMAIL="),
            "{text}"
        );
    }
}

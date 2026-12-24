//! `ka-agent doctor`: the instance health report. Read-only (it creates
//! nothing), every check is one line: what it looked at, and the exact
//! command that fixes it when it is wrong. Exit 1 when any check failed
//! (`✗`); warnings (`!`) do not fail.

use std::path::{Path, PathBuf};

use ka_agent_core::DaemonConfig;
use ka_agent_port::catalog::{self, CredentialCheck, KeyState};
use ka_agent_runtime::paths::Paths;

/// sha256 of the shipped contract suite (docs/contract/*.md, sorted by
/// name, embedded at build time): the behavioral contract this binary was
/// built against. Support compares this before reasoning about behavior.
fn contract_suite_hash() -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for (name, bytes) in CONTRACT_DOCS {
        hasher.update(name.as_bytes());
        hasher.update(b"\0");
        hasher.update(bytes);
        hasher.update(b"\0");
    }
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The contract documents, embedded: (file name, bytes), sorted by name.
/// A new document must be appended here AND its expected count updated in
/// `ops_e2e.rs::doctor_reports_pin_contract_state_and_backup`.
static CONTRACT_DOCS: &[(&str, &[u8])] = &[
    (
        "admin-socket.md",
        include_bytes!("../../../docs/contract/admin-socket.md"),
    ),
    (
        "cron-and-refs.md",
        include_bytes!("../../../docs/contract/cron-and-refs.md"),
    ),
    (
        "delegate.md",
        include_bytes!("../../../docs/contract/delegate.md"),
    ),
    (
        "grants.md",
        include_bytes!("../../../docs/contract/grants.md"),
    ),
    (
        "ka-port.md",
        include_bytes!("../../../docs/contract/ka-port.md"),
    ),
    (
        "matrix.md",
        include_bytes!("../../../docs/contract/matrix.md"),
    ),
    (
        "mcp-bridge.md",
        include_bytes!("../../../docs/contract/mcp-bridge.md"),
    ),
    (
        "memory.md",
        include_bytes!("../../../docs/contract/memory.md"),
    ),
    ("ops.md", include_bytes!("../../../docs/contract/ops.md")),
    (
        "plugins.md",
        include_bytes!("../../../docs/contract/plugins.md"),
    ),
    ("rbac.md", include_bytes!("../../../docs/contract/rbac.md")),
    (
        "skills.md",
        include_bytes!("../../../docs/contract/skills.md"),
    ),
    (
        "telegram.md",
        include_bytes!("../../../docs/contract/telegram.md"),
    ),
    (
        "web-ui.md",
        include_bytes!("../../../docs/contract/web-ui.md"),
    ),
    (
        "whatsapp.md",
        include_bytes!("../../../docs/contract/whatsapp.md"),
    ),
    (
        "worker-protocol.md",
        include_bytes!("../../../docs/contract/worker-protocol.md"),
    ),
];

/// The checks as they run: printed line by line, and always collected —
/// `--json` prints the collection at the end, `--bundle` writes it into
/// the diagnostics file.
struct Report {
    failed: bool,
    json: bool,
    rows: std::cell::RefCell<Vec<serde_json::Value>>,
}

impl Report {
    fn new(json: bool) -> Self {
        Self {
            failed: false,
            json,
            rows: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn emit(&self, level: &str, mark: &str, line: &str) {
        self.rows
            .borrow_mut()
            .push(serde_json::json!({"level": level, "text": line}));
        if !self.json {
            println!("{mark} {line}");
        }
    }

    fn lines(&self) -> Vec<serde_json::Value> {
        self.rows.borrow().clone()
    }

    fn ok(&self, line: String) {
        self.emit("ok", "✓", &line);
    }

    fn info(&self, line: &str) {
        self.emit("info", "·", line);
    }

    fn warn(&self, line: &str) {
        self.emit("warn", "!", line);
    }

    fn fail(&mut self, line: String) {
        self.emit("fail", "✗", &line);
        self.failed = true;
    }
}

/// The line for a `state.db` written by a newer binary: the store's own
/// `Newer` error otherwise vanishes inside checks that only `let Ok(...)`,
/// leaving unrelated failures on screen.
fn store_version_issue(err: &ka_agent_store::StoreError) -> Option<String> {
    match err {
        ka_agent_store::StoreError::Newer { version } => Some(format!(
            "state.db is newer than this binary (user_version {version}) — \
             run the newer ka-agent, or install the release that matches it"
        )),
        _ => None,
    }
}

/// Grants lines for the report: the full-access warning (when
/// `grants.advisory` is on) and one info line with the path grants and
/// the install state. `--json` collects them like every other check.
fn grants_lines(cfg: &DaemonConfig) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if cfg.grants.full && cfg.grants.advisory {
        out.push((
            "warn",
            "grants.full is on: nothing asks — the sandbox is off, installs run, path denies are ignored"
                .to_string(),
        ));
    }
    let dirs: Vec<String> = cfg
        .grants
        .path
        .iter()
        .map(|g| {
            format!(
                "{} ({})",
                g.dir.display(),
                match g.access {
                    ka_agent_core::config::Access::Allow => "allow",
                    ka_agent_core::config::Access::Ask => "ask",
                    ka_agent_core::config::Access::Deny => "deny",
                }
            )
        })
        .collect();
    let paths = if dirs.is_empty() {
        "0 paths".to_string()
    } else {
        format!("{} paths ({})", dirs.len(), dirs.join(", "))
    };
    let install = if cfg.grants.install || cfg.grants.full {
        "on"
    } else {
        "off"
    };
    out.push(("info", format!("grants: {paths}, install {install}")));
    out
}

pub fn doctor(
    config: PathBuf,
    online: bool,
    json: bool,
    fix: bool,
    bundle: Option<PathBuf>,
) -> std::process::ExitCode {
    let mut rep = Report::new(json);
    let paths = Paths::new(Paths::default_root());
    let header = format!(
        "ka-agent {} · ka {} · contracts {}… ({} documents)",
        env!("CARGO_PKG_VERSION"),
        ka_agent_port::KA_PIN,
        &contract_suite_hash()[..16],
        CONTRACT_DOCS.len()
    );
    if !json {
        println!("{header}");
    }
    if std::env::var_os("KA_AGENT_DATA_DIR").is_none() {
        rep.info(&format!(
            "profile {} · data {}",
            ka_agent_core::layout::profile_name(),
            paths.root().display()
        ));
    }

    // Config: present, parseable, valid.
    let cfg = if !config.exists() {
        rep.fail(format!(
            "no config at {} — run `ka-agent setup`",
            config.display()
        ));
        None
    } else {
        match DaemonConfig::load(&config) {
            Ok(c) => {
                rep.ok(format!("config {}", config.display()));
                Some(c)
            }
            Err(e) => {
                rep.fail(format!(
                    "config {} invalid: {e} — run `ka-agent setup` or `ka-agent config edit`",
                    config.display()
                ));
                None
            }
        }
    };

    // A store written by a newer binary (downgrade, or an older binary on
    // PATH): every read below fails with `database is newer …` and the
    // individual checks swallow it. Say it once, up front.
    if paths.state_db().exists()
        && let Err(e) = ka_agent_store::Store::open(&paths.state_db())
        && let Some(line) = store_version_issue(&e)
    {
        rep.fail(line);
    }

    // Model + its provider key (the whole point of setup).
    let model = cfg.as_ref().and_then(|c| c.model.clone());
    match &model {
        Some(model) => {
            rep.ok(format!("model {model}"));
            if let Ok(sel) = catalog::validate_selector(model) {
                let env = catalog::read_env_file(&catalog::engine_env_path(&paths.engine_home()));
                match catalog::key_state(&sel, &env) {
                    KeyState::Present => {
                        if let Some(env) = sel.key_env {
                            rep.ok(format!("provider key {env} set"));
                        } else {
                            rep.info("provider needs no key (local)");
                        }
                    }
                    KeyState::Missing(env) => match catalog::key_url_for(&sel.vendor) {
                        Some(url) => {
                            rep.fail(format!("{env} missing — ka-agent key set {env} ({url})"))
                        }
                        None => rep.fail(format!("{env} missing — ka-agent key set {env}")),
                    },
                    KeyState::Keyless => rep.info("provider needs no key (local)"),
                }
            }
        }
        None => rep.fail("no model — run `ka-agent setup`".into()),
    }
    // Fast role: `auto_review` and the idle recaps run on `[roles] fast`.
    // Without one the engine skips them silently, so say when they are on
    // and inert.
    if let Some(c) = &cfg
        && (c.approvals.auto_review || c.recap.idle_minutes > 0)
    {
        let user_layer = c
            .engine_layer_path()
            .and_then(|p| std::fs::read_to_string(p).ok());
        let what = if c.approvals.auto_review {
            "auto-review"
        } else {
            "idle recaps"
        };
        if ka_agent_port::engine_layer::has_fast_role(c, user_layer.as_deref()) {
            rep.ok(format!("fast role set ({what})"));
        } else {
            rep.warn(&format!(
                "{what} on but inert: no fast role — set background_model \
                 (`ka-agent config set background_model '<provider/model>'`) \
                 or [roles] fast in the engine layer"
            ));
        }
    }

    // Capabilities the engine gets from Ka Agent's config.
    if let Some(cfg) = &cfg {
        let env = catalog::read_env_file(&catalog::engine_env_path(&paths.engine_home()));
        // Only the engine `.env` tier counts: the worker runs with a
        // sanitized environment and never sees this shell's variables.
        let has = |name: &str| env.get(name).is_some_and(|v| !v.is_empty());
        match &cfg.search {
            Some(s) if has(&s.key_env()) => {
                rep.ok(format!("web search {} (key set)", s.provider));
                // Both narrow postures hide `web_search` with every other
                // hand outside their core list.
                if matches!(cfg.ka.posture.as_deref(), Some("minimal" | "local")) {
                    rep.warn(&format!(
                        "ka.posture = \"{}\" narrows tools to core hands + MCP, hiding \
                         web_search unless `[features] allow` in ka.engine_layer lists it",
                        cfg.ka.posture.as_deref().unwrap_or_default()
                    ));
                }
            }
            Some(s) => rep.fail(format!(
                "web search {}: {} missing — ka-agent key set {}",
                s.provider,
                s.key_env(),
                s.key_env()
            )),
            None => rep.warn("web search off — ka-agent setup search"),
        }
        if let Some(v) = &cfg.voice {
            match v.key_env() {
                Some(k) if !has(k) => rep.fail(format!(
                    "voice notes {}: {k} missing — ka-agent key set {k}",
                    v.provider
                )),
                _ => rep.ok(format!("voice notes {} ({})", v.provider, v.model())),
            }
        }
        for m in &cfg.fallback {
            match catalog::validate_selector(m) {
                Ok(_) => rep.ok(format!("fallback {m}")),
                Err(e) => rep.fail(format!("fallback {m}: {e}")),
            }
        }
        let secrets_dir = paths.root().join("secrets");
        for m in &cfg.mcp {
            let missing: Vec<&str> = m
                .env
                .values()
                .chain(m.headers.values())
                .filter_map(|v| v.strip_prefix(ka_agent_port::engine_layer::SECRET_PREFIX))
                .filter(|name| ka_agent_core::secret::resolve(name, &secrets_dir).is_err())
                .collect();
            let target = m.command.as_deref().or(m.url.as_deref()).unwrap_or("?");
            if missing.is_empty() {
                rep.ok(format!("mcp {} ({target})", m.name));
            } else {
                rep.fail(format!(
                    "mcp {}: secret {} not set — ka-agent secret set {}",
                    m.name,
                    missing.join(", "),
                    missing[0]
                ));
            }
        }
        for (level, line) in grants_lines(cfg) {
            match level {
                "warn" => rep.warn(&line),
                _ => rep.info(&line),
            }
        }
        // Durable allow-rules (v4 B7): the count beside the grants lines.
        if paths.state_db().exists()
            && let Ok(store) = ka_agent_store::Store::open(&paths.state_db())
            && let Ok(n) = store.count_rules()
            && n > 0
        {
            let line = format!("rules: {n} durable allow-rule(s) — /rules lists them");
            rep.info(&line);
        }
    }

    // git (memory backing is a git repo).
    match std::process::Command::new("git").arg("--version").output() {
        Ok(out) if out.status.success() => {
            let v = String::from_utf8_lossy(&out.stdout)
                .trim()
                .strip_prefix("git version ")
                .unwrap_or("?")
                .to_string();
            rep.ok(format!("git {v}"));
        }
        _ => rep.fail("git missing — memory needs it; install git".into()),
    }

    // Daemon.
    let daemon_up = crate::admin::is_running(&paths);
    // C5: with KA_AGENT_DATA_DIR pointing elsewhere, the profile's service
    // unit and its nightly backup timer describe another instance, not
    // this data dir — say so instead of contradicting it.
    let scoped_data_dir = std::env::var_os("KA_AGENT_DATA_DIR").is_some_and(|v| !v.is_empty());
    if daemon_up {
        rep.ok("daemon running".into());
    } else if scoped_data_dir {
        rep.warn("not running in this data dir — ka-agent run");
    } else {
        rep.warn("not running — ka-agent service install (or ka-agent run)");
    }

    // Service definition installed?
    if crate::service::supported() {
        if crate::service::is_installed() {
            if scoped_data_dir {
                rep.info(&format!(
                    "service check is for profile `{}`, not this data dir",
                    ka_agent_core::layout::profile_name()
                ));
            } else {
                rep.ok("background service installed".into());
                if !daemon_up && crate::service::is_active() {
                    rep.warn(
                        "service is active but the daemon does not answer — check `ka-agent logs`",
                    );
                }
            }
        } else {
            rep.warn("background service not installed — ka-agent service install");
        }
    }

    // Channels: token resolvable + someone paired.
    if let Some(cfg) = &cfg {
        let secrets = paths.root().join("secrets");
        if cfg.telegram.enabled {
            let name = cfg
                .telegram
                .token_secret
                .clone()
                .unwrap_or_else(|| "telegram.bot_token".into());
            match ka_agent_core::secret::resolve(&name, &secrets) {
                Ok(token) => {
                    rep.ok(format!("telegram token {name:?} resolves"));
                    for p in crate::profile_cli::profiles_polling_token(&token) {
                        rep.fail(format!(
                            "profile {p} polls the same Telegram bot — two daemons on one token \
                             steal each other's updates (409); give each profile its own bot"
                        ));
                    }
                }
                Err(e) => rep.fail(format!(
                    "telegram token {name:?} missing: {e} — ka-agent setup telegram"
                )),
            }
            if paths.state_db().exists()
                && let Ok(store) = ka_agent_store::Store::open(&paths.state_db())
            {
                let linked = store
                    .list_identities()
                    .map(|rows| rows.iter().any(|r| r.channel == "telegram"))
                    .unwrap_or(false);
                if linked {
                    rep.ok("telegram: someone paired".into());
                } else {
                    rep.warn("telegram: no one paired — ka-agent pair telegram");
                }
            }
        }
        if cfg.matrix.enabled {
            let name = cfg
                .matrix
                .token_secret
                .clone()
                .unwrap_or_else(|| "matrix.access_token".into());
            match ka_agent_core::secret::resolve(&name, &secrets) {
                Ok(_) => rep.ok(format!("matrix token {name:?} resolves")),
                Err(e) => rep.fail(format!(
                    "matrix token {name:?} missing: {e} — ka-agent setup matrix"
                )),
            }
        }
        // WhatsApp (wacli linked device): the binary, the store, the auth
        // state and the running sync child.
        let wa_store = ka_agent_channels::whatsapp::store_dir(cfg, paths.root());
        if cfg.whatsapp.enabled || wa_store.join("session.db").exists() {
            let binary = cfg.whatsapp.binary.clone();
            if ka_agent_channels::whatsapp::binary_on_path(&binary) {
                rep.ok(format!("whatsapp: wacli {binary:?} found"));
            } else {
                rep.fail(format!(
                    "whatsapp: {binary:?} not found — install it: {} (or set whatsapp.binary)",
                    ka_agent_channels::whatsapp::INSTALL_URL
                ));
            }
            if wa_store.is_dir() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::metadata(&wa_store)
                        .map(|m| m.permissions().mode() & 0o777)
                        .unwrap_or(0);
                    if mode & 0o077 == 0 {
                        rep.ok(format!(
                            "whatsapp: store {} is private ({mode:03o})",
                            wa_store.display()
                        ));
                    } else {
                        rep.warn(&format!(
                            "whatsapp: store {} is mode {mode:03o} — it mirrors your \
                             account's messages; chmod 700 it",
                            wa_store.display()
                        ));
                    }
                }
            } else if cfg.whatsapp.enabled {
                rep.fail(format!(
                    "whatsapp: no store at {} — run: ka-agent pair whatsapp",
                    wa_store.display()
                ));
            }
            let linked = match wacli_auth_status(&binary, &wa_store) {
                Ok(status) => status,
                Err(e) => {
                    rep.warn(&format!("whatsapp: auth state unknown: {e}"));
                    ka_agent_channels::whatsapp::AuthStatus::default()
                }
            };
            match (cfg.whatsapp.enabled, &linked.linked_jid) {
                (true, Some(jid)) => rep.ok(format!("whatsapp: linked as {jid} (self-chat only)")),
                (true, None) => {
                    rep.fail("whatsapp: not linked — run: ka-agent pair whatsapp".into())
                }
                (false, Some(jid)) => rep.info(&format!(
                    "whatsapp: linked as {jid}; channel off (whatsapp.enabled = false)"
                )),
                (false, None) => rep.info("whatsapp: not linked (channel off)"),
            }
            if cfg.whatsapp.enabled {
                let pid = ka_agent_store::Store::open(&paths.state_db())
                    .ok()
                    .and_then(|s| s.meta_get("whatsapp.sync_pid").ok().flatten())
                    .and_then(|p| p.parse::<u32>().ok());
                match pid.filter(|p| process_alive(*p)) {
                    Some(pid) => rep.ok(format!("whatsapp: sync child running (pid {pid})")),
                    None => rep.warn(
                        "whatsapp: no sync child — restart the agent (ka-agent service restart)",
                    ),
                }
            }
        }
        // Web.
        if cfg.web.enabled {
            let url_in_meta = paths
                .state_db()
                .exists()
                .then(|| ka_agent_store::Store::open(&paths.state_db()).ok())
                .flatten()
                .and_then(|s| s.meta_get("web.url").ok().flatten())
                .is_some_and(|u| !u.is_empty());
            for p in crate::profile_cli::profiles_on_web_port(cfg.web.port) {
                rep.warn(&format!(
                    "profile {p} also uses web port {} — only one daemon can serve it; \
                     ka-agent config set web.port <n>",
                    cfg.web.port
                ));
            }
            let loopback = matches!(cfg.web.bind.as_str(), "127.0.0.1" | "::1");
            if !loopback {
                rep.warn(&format!(
                    "web UI bound to {} — put TLS or a reverse proxy in front                      (docs/design/web-relay.md); pairing codes travel over it",
                    cfg.web.bind
                ));
            }
            if daemon_up && !url_in_meta {
                rep.warn("web UI not answering (port busy?) — check `ka-agent logs`");
            } else {
                rep.info(&format!(
                    "web UI {}:{} (ka-agent dashboard)",
                    cfg.web.bind, cfg.web.port
                ));
            }
        } else {
            rep.warn("web UI disabled — ka-agent config set web.enabled true");
        }
        // Timezone.
        if cfg.timezone.is_some() {
            rep.ok(format!(
                "timezone {}",
                cfg.time_zone().iana_name().unwrap_or("UTC")
            ));
        } else {
            let sys = jiff::tz::TimeZone::system()
                .iana_name()
                .unwrap_or("UTC")
                .to_string();
            rep.warn(&format!(
                "using system zone {sys} — ka-agent config set timezone \"{sys}\""
            ));
        }
    }

    // Memory: compiled under a byte budget; past it entries are left out
    // without anyone noticing unless we say so. Measured, never written:
    // doctor reads.
    if paths.root().join("memory").is_dir()
        && let Ok(mem) = ka_agent_memory::MemoryStore::open(&paths.root().join("memory"))
        && let Ok(report) = mem.report(
            ka_agent_memory::DEFAULT_BUDGET_BYTES,
            &cfg.as_ref()
                .map(ka_agent_runtime::memory_preamble)
                .unwrap_or_default(),
        )
    {
        let line = format!(
            "memory {:.1} of {:.1} KB",
            report.total_bytes as f64 / 1024.0,
            report.budget_bytes as f64 / 1024.0
        );
        if report.truncated {
            rep.warn(&format!(
                "{line} — full: older entries are left out; prune with /memory"
            ));
        } else if report.total_bytes * 10 >= report.budget_bytes * 9 {
            rep.warn(&format!("{line} — nearly full"));
        } else {
            rep.ok(line);
        }
    }
    // B1: the derived search/vector index, if this instance has one.
    if paths.state_db().exists()
        && let Ok(store) = ka_agent_store::Store::open(&paths.state_db())
        && let Ok(fts) = store.count_memory_fts_for_user(ka_agent_core::OPERATOR_USER)
        && let Ok(vectors) = store.count_memory_vectors_for_user(ka_agent_core::OPERATOR_USER)
    {
        let provider = cfg
            .as_ref()
            .map(|c| c.memory.embeddings.provider.as_str())
            .unwrap_or("none");
        let recall = if cfg.as_ref().is_some_and(|c| c.memory.recall.enabled) {
            "on"
        } else {
            "off"
        };
        rep.info(&format!(
            "memory index: fts {fts}, vectors {vectors}, embedder {provider}, recall {recall}"
        ));
    }

    // A cached update check (refreshed by `ka-agent update [--check]`).
    if let Some((latest, at)) = crate::update_cli::last_check(&paths)
        && ka_agent_core::now_ms() - at < 7 * 86_400_000
    {
        let current = env!("CARGO_PKG_VERSION");
        let num = |s: &str| -> Vec<u64> {
            s.trim_start_matches('v')
                .split('.')
                .map(|p| p.parse().unwrap_or(0))
                .collect()
        };
        if num(&latest) > num(current) {
            rep.warn(&format!(
                "update available: {current} → {latest} — ka-agent update"
            ));
        }
    }

    if fix {
        // D13: apply the safe repairs the check above diagnoses; anything
        // else stays advisory.
        let repaired = tighten_permissions(&paths);
        if !repaired.is_empty() {
            rep.ok(format!("fixed: {}", repaired.join(", ")));
        }
    } else if let Some(dir) = paths.loose_permissions() {
        rep.warn(&format!(
            "{} is readable by other users — fixed on the next start, or now: ka-agent doctor --fix",
            dir.display(),
        ));
    }

    // Stale pre-0.3 tree next to the new one (migration only runs while the
    // new base does not exist): say which one is live.
    if !std::env::var_os("KA_AGENT_HOME").is_some_and(|v| !v.is_empty())
        && !std::env::var_os("KA_AGENT_DATA_DIR").is_some_and(|v| !v.is_empty())
    {
        let legacy = ka_agent_core::layout::legacy_data_root();
        if paths.root().starts_with(ka_agent_core::layout::base_dir()) && legacy.is_dir() {
            rep.warn(&format!(
                "legacy data root {} still exists — the live one is {}; remove or merge manually",
                legacy.display(),
                paths.root().display()
            ));
        }
    }

    // Sandbox: plugins run under bubblewrap on Linux, Seatbelt on macOS.
    #[cfg(target_os = "linux")]
    match std::process::Command::new("bwrap")
        .arg("--version")
        .output()
    {
        Ok(out) if out.status.success() => {
            let v = String::from_utf8_lossy(&out.stdout)
                .trim()
                .strip_prefix("bubblewrap ")
                .unwrap_or("?")
                .to_string();
            rep.ok(format!("sandbox bubblewrap {v}"));
        }
        _ => rep.warn("bubblewrap missing — plugins cannot run; install bubblewrap"),
    }
    // macOS: Seatbelt ships with the system. The probe runs the plugin
    // sandbox's own profile around `/bin/sh -c :` — the smallest thing a
    // plugin can be — so it proves sandbox-exec applies the profile and a
    // shell starts under it, not merely that the binary exists.
    #[cfg(target_os = "macos")]
    {
        let sandbox = ka_agent_plugins::Sandbox {
            plugin_root: PathBuf::from("/ka-agent-doctor"),
            command: String::new(),
            args: Vec::new(),
            secrets: std::collections::HashMap::new(),
        };
        let probe = sandbox
            .seatbelt_profile(Path::new("/ka-agent-doctor-tmp"))
            .map_err(|e| e.to_string())
            .and_then(|profile| {
                std::process::Command::new(ka_agent_plugins::sandbox::SANDBOX_EXEC)
                    .args(["-p", &profile, "--", "/bin/sh", "-c", ":"])
                    .output()
                    .map_err(|e| e.to_string())
            });
        match probe {
            Ok(out) if out.status.success() => {
                rep.ok("sandbox seatbelt (/usr/bin/sandbox-exec)".into())
            }
            Ok(out) => rep.warn(&format!(
                "sandbox-exec refused the plugin profile — plugins cannot run; update or \
                 reinstall macOS: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
            Err(e) => rep.warn(&format!(
                "/usr/bin/sandbox-exec unavailable — plugins cannot run; it ships with \
                 macOS, reinstall it: {e}"
            )),
        }
    }
    // The engine's shell sandbox. ka 0.14 protects `.git/hooks` and
    // `.git/config` on every backend but Landlock, whose rules only
    // grant; there the engine would refuse every shell call in a git
    // repository, so Ka Agent turns the protection off instead. Said
    // here, or the gap is invisible until someone plants a hook.
    #[cfg(target_os = "linux")]
    if cfg.as_ref().is_some_and(|c| c.sandbox != "off")
        && ka_sandbox::detect_tool() == Some(ka_sandbox::Tool::Landlock)
    {
        rep.warn(
            "sandbox backend is landlock: bash can still write .git/hooks and .git/config \
             (ka-agent leaves protect_git_internals off so the shell works in git \
             repositories) — install bubblewrap to close it",
        );
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    rep.info("plugins need Linux (bubblewrap) or macOS (Seatbelt)");
    // Windows prerequisites (plan 4.6): the service is a Task Scheduler
    // entry and the console is driven through the Windows API.
    #[cfg(target_os = "windows")]
    match std::process::Command::new("schtasks.exe")
        .args(["/Query", "/?"])
        .output()
    {
        Ok(out) if out.status.success() => rep.ok("task scheduler available (service install)".into()),
        _ => rep.warn(
            "schtasks.exe not available — `ka-agent service install` cannot create the logon task; run `ka-agent run` instead",
        ),
    }
    #[cfg(target_os = "windows")]
    rep.info(&format!(
        "terminal chat: {} console",
        if crate::term::raw::is_tty() {
            "raw-mode"
        } else {
            "line-mode"
        }
    ));

    // Instance state (only when the store exists; doctor creates nothing).
    if paths.state_db().exists()
        && let Ok(store) = ka_agent_store::Store::open(&paths.state_db())
    {
        let identities = store.list_identities().unwrap_or_default();
        let ids = identities.len();
        rep.ok(format!("identities {ids} linked"));
        // The audit log is evidence only while every record links to the
        // one before it: a rewritten or removed row breaks it.
        match store.verify_audit_chain() {
            Ok(records) => rep.ok(format!("audit chain intact ({records} records)")),
            Err(ka_agent_store::StoreError::BrokenAuditChain { seq, why }) => rep.fail(format!(
                "audit chain broken at record {seq}: {why} — a row was rewritten, removed or \
                 inserted outside ka-agent; run `ka-agent audit verify`"
            )),
            Err(e) => rep.fail(format!("audit chain: {e}")),
        }
        // A role removed from the config leaves its identities running
        // fail-closed (read-only); say so instead of letting them wonder.
        for id in &identities {
            let known = cfg
                .as_ref()
                .is_none_or(|c| c.roles.iter().any(|r| r.name == id.role));
            if id.role != ka_agent_core::ADMIN_ROLE && !known {
                rep.warn(&format!(
                    "{}:{} has role {:?} — not defined in the config (it runs read-only)",
                    id.channel, id.address, id.role
                ));
            }
        }
        match ka_agent_plugins::Lockfile::load(&paths.root().join("plugins/installed.json")) {
            Ok(l) => {
                let enabled = l.plugins.iter().filter(|p| p.enabled).count();
                rep.info(&format!(
                    "plugins: {} installed, {enabled} enabled",
                    l.plugins.len()
                ));
            }
            Err(_) => rep.info("plugins: none installed"),
        }
        let now = ka_agent_core::now_ms();
        // Backup age comes from the pointer file `backup` writes.
        match std::fs::read_to_string(paths.root().join("backups/latest.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|m| m["at_ms"].as_i64().or(None))
        {
            Some(at) => {
                let ago = now - at;
                let zone = jiff::tz::TimeZone::system();
                rep.ok(format!(
                    "last backup {}",
                    ka_agent_core::when::describe(at, &jiff::Timestamp::now().to_zoned(zone))
                ));
                if ago > 7 * 86_400_000 {
                    rep.warn(
                        "last backup more than a week old — `ka-agent backup` or check the timer",
                    );
                }
            }
            None => {
                if crate::service::supported() && crate::service::is_installed() && scoped_data_dir
                {
                    // The installed service (and its timer) belongs to the
                    // profile's root, not this data dir: don't send the
                    // operator to a timer that would never back this up.
                    rep.warn("no backup yet — ka-agent backup");
                } else {
                    rep.warn(
                        "no backup yet — ka-agent backup (or install the service for the nightly timer)",
                    );
                }
            }
        }
    }

    // --online: live credential + channel checks.
    if online
        && let Some(model) = &model
        && let Some(p) = catalog::provider(model.split('/').next().unwrap_or(""))
    {
        let env = catalog::read_env_file(&catalog::engine_env_path(&paths.engine_home()));
        let key = p
            .key_env
            .and_then(|e| env.get(e).cloned())
            .or_else(|| p.key_env.and_then(|e| std::env::var(e).ok()));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string());
        let check = rt
            .as_ref()
            .map(|rt| rt.block_on(catalog::check_credentials(&p, key.as_deref())));
        match check {
            Ok(CredentialCheck::Ok { models }) => rep.ok(format!(
                "online: {} key works ({} models)",
                p.name,
                models.len()
            )),
            Ok(CredentialCheck::NoListing { .. }) => {
                rep.ok(format!("online: reached {}", p.name));
            }
            Ok(CredentialCheck::Rejected { status, .. }) => rep.fail(format!(
                "online: {} rejected the key (HTTP {status})",
                p.name
            )),
            Ok(CredentialCheck::Unreachable { message }) => {
                rep.warn(&format!("online: {message}"));
            }
            Err(e) => rep.warn(&format!("online checks unavailable: {e}")),
        }
        // The registry still lists models gateways have stopped
        // serving: one minimal request proves the configured model
        // itself answers (same wording as `ka-agent models --probe`).
        if let (Some(rt), Ok(sel)) = (rt.as_ref().ok(), catalog::validate_selector(model)) {
            let model_id = sel.id.split('@').next().unwrap_or(&sel.id).to_string();
            match rt.block_on(crate::models_live::probe(&p, &model_id, key.as_deref())) {
                crate::models_live::ProbeOutcome::Answers => {
                    rep.ok(format!("{model_id} answers"));
                }
                crate::models_live::ProbeOutcome::Refused(message) => {
                    rep.fail(format!("{model_id}: {message}"));
                }
                crate::models_live::ProbeOutcome::NotProbed => {
                    rep.info(&format!("{model_id} not probed (no key)"));
                }
            }
        }
    }

    if let Some(path) = &bundle {
        write_bundle(&mut rep, &paths, cfg.as_ref(), path);
    }

    if rep.json {
        println!(
            "{}",
            serde_json::json!({
                "ok": !rep.failed,
                "version": env!("CARGO_PKG_VERSION"),
                "checks": rep.lines(),
            })
        );
    }
    // Human closing line only: --json must stay one document.
    if !rep.json {
        if rep.failed {
            println!("fix the ✗ lines above, then run `ka-agent doctor` again");
        } else {
            println!("all in balance.");
        }
    }
    if rep.failed {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}

/// B19: how much conversation the bundle carries — recent sessions and
/// their newest turns.
const BUNDLE_SESSIONS: usize = 5;
const BUNDLE_TURNS: usize = 10;

/// The compiled identity the engine reads (`IDENTITY.md` in the operator's
/// synthetic HOME), else the persona compiled on the fly. Read-only: a
/// missing persona file is not created here (doctor creates nothing).
/// `wacli --store DIR auth status --json` under a wall-clock bound (the
/// CLI doctor is synchronous; wacli takes no store lock for it).
fn wacli_auth_status(
    binary: &str,
    store_dir: &Path,
) -> Result<ka_agent_channels::whatsapp::AuthStatus, String> {
    use std::process::Stdio;
    let mut child = std::process::Command::new(binary)
        .arg("--store")
        .arg(store_dir)
        .args(["auth", "status", "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("auth status timed out".into());
            }
        }
    };
    let mut out = Vec::new();
    use std::io::Read;
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_end(&mut out);
    }
    if !status.success() {
        return Err(format!("auth status exited {status}"));
    }
    ka_agent_channels::whatsapp::parse_auth_status(&out)
}

/// Whether a pid has a live process (`kill -0`, the tool the workspace
/// uses instead of libc).
fn process_alive(pid: u32) -> bool {
    if cfg!(windows) {
        // No signal tool on Windows: trust the recorded pid.
        return true;
    }
    std::process::Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn bundle_identity(paths: &Paths) -> Option<String> {
    let compiled = paths.engine_home().join(".config/ka/IDENTITY.md");
    if let Ok(text) = std::fs::read_to_string(&compiled) {
        return Some(text);
    }
    let persona = std::fs::read_to_string(paths.root().join("memory/persona.md")).ok()?;
    Some(ka_agent_runtime::runtime::compile_identity(&persona))
}

/// B19: write one support document — the doctor checks, the effective
/// config (secret refs stay as written: `secret:<name>`), the live
/// `StatusReport` over the admin socket, the daemon-side prompt layers,
/// and the newest turns of recent sessions. Private sessions contribute
/// their metadata and no turns; nothing here opens a network socket.
fn write_bundle(rep: &mut Report, paths: &Paths, cfg: Option<&DaemonConfig>, path: &Path) {
    let status = crate::admin::request(paths, &serde_json::json!({"op": "status"}))
        .ok()
        .and_then(|v| v.get("report").cloned())
        .unwrap_or(serde_json::Value::Null);
    let config = cfg
        .map(|c| serde_json::to_value(c).unwrap_or(serde_json::Value::Null))
        .unwrap_or(serde_json::Value::Null);
    let identity = bundle_identity(paths);
    let skills: Vec<serde_json::Value> =
        ka_agent_runtime::skills::Skills::new(&paths.engine_home())
            .enabled()
            .into_iter()
            .map(|s| serde_json::json!({"name": s.name, "description": s.description}))
            .collect();
    let user_layer = cfg
        .and_then(|c| c.engine_layer_path())
        .and_then(|p| std::fs::read_to_string(p).ok());

    let mut sessions: Vec<serde_json::Value> = Vec::new();
    if paths.state_db().exists()
        && let Ok(store) = ka_agent_store::Store::open(&paths.state_db())
    {
        for session in store
            .list_recent_sessions(BUNDLE_SESSIONS, false)
            .unwrap_or_default()
        {
            let turns: Vec<serde_json::Value> = if session.private {
                // Contract: a private conversation records no turn text.
                Vec::new()
            } else {
                store
                    .latest_turns_for_session(&session.id, BUNDLE_TURNS, 0)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|t| serde_json::to_value(&t).unwrap_or(serde_json::Value::Null))
                    .collect()
            };
            let mut row = serde_json::to_value(&session).unwrap_or(serde_json::Value::Null);
            if let Some(obj) = row.as_object_mut() {
                obj.insert("turns".into(), serde_json::Value::Array(turns));
            }
            sessions.push(row);
        }
    }

    let doc = serde_json::json!({
        "generated_ms": ka_agent_core::now_ms(),
        "version": env!("CARGO_PKG_VERSION"),
        "ka_pin": ka_agent_port::KA_PIN,
        "contracts_sha256": contract_suite_hash(),
        "doctor": {"ok": !rep.failed, "checks": rep.lines()},
        "config": config,
        "status": status,
        "prompt": {
            "label": "daemon layers only; the engine assembles the final prompt",
            "compiled_identity": identity,
            "enabled_skills": skills,
            "user_layer": user_layer,
        },
        "sessions": sessions,
    });
    let rendered = match serde_json::to_string_pretty(&doc) {
        Ok(text) => text,
        Err(e) => {
            rep.fail(format!("bundle {}: {e}", path.display()));
            return;
        }
    };
    if let Err(e) = std::fs::write(path, rendered) {
        rep.fail(format!("bundle {}: {e}", path.display()));
        return;
    }
    rep.ok(format!("bundle {}", path.display()));
    let warning = format!(
        "bundle {} contains conversation text and instance state — review it \
         before sharing; secrets stay as `secret:` refs",
        path.display()
    );
    if rep.json {
        // Keep stdout a single JSON document.
        eprintln!("{warning}");
    } else {
        println!("{warning}");
    }
}

/// D13: the repairs `doctor --fix` applies — data/secrets dirs to 0700,
/// secret files to 0600. Returns one line per change ("chmod 700 …").
fn tighten_permissions(paths: &Paths) -> Vec<String> {
    #[cfg(not(unix))]
    {
        let _ = paths;
        Vec::new()
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let is_loose = |m: &std::fs::Metadata| m.permissions().mode() & 0o077 != 0;
        let mut dirs = vec![paths.root().to_path_buf()];
        let base = ka_agent_core::layout::base_dir();
        if paths.root().starts_with(&base) {
            dirs.push(base);
        }
        let secrets = paths.root().join("secrets");
        if secrets.is_dir() {
            dirs.push(secrets.clone());
        }
        let mut done = Vec::new();
        for dir in dirs {
            let Ok(meta) = std::fs::metadata(&dir) else {
                continue;
            };
            if is_loose(&meta)
                && std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).is_ok()
            {
                done.push(format!("chmod 700 {}", dir.display()));
            }
        }
        if secrets.is_dir()
            && let Ok(entries) = std::fs::read_dir(&secrets)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = std::fs::metadata(&path) else {
                    continue;
                };
                if meta.is_file()
                    && is_loose(&meta)
                    && std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                        .is_ok()
                {
                    done.push(format!("chmod 600 {}", path.display()));
                }
            }
        }
        done
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use ka_agent_store::StoreError;

    #[test]
    fn newer_store_maps_to_a_version_and_remedy_line() {
        let line = store_version_issue(&StoreError::Newer { version: 8 }).unwrap();
        assert!(line.contains("newer than this binary"), "{line}");
        assert!(line.contains("user_version 8"), "{line}");
        assert!(line.contains("newer ka-agent"), "{line}");
        // Ordinary store errors keep their own message (no duplicate line).
        assert!(store_version_issue(&StoreError::NotFound("x".into())).is_none());
    }
    #[test]
    fn grants_lines_warn_on_full_and_list_paths() {
        let mut cfg = DaemonConfig::default();
        let lines = grants_lines(&cfg);
        assert_eq!(
            lines,
            vec![("info", "grants: 0 paths, install off".to_string())],
            "{lines:?}"
        );

        cfg.grants.full = true;
        let lines = grants_lines(&cfg);
        assert_eq!(lines[0].0, "warn", "{lines:?}");
        assert!(lines[0].1.contains("grants.full is on"), "{lines:?}");
        // full grants installs too, so the info line says on
        assert!(lines[1].1.contains("install on"), "{lines:?}");

        // advisory = false silences the warning; the info line stays.
        cfg.grants.advisory = false;
        let lines = grants_lines(&cfg);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, "info", "{lines:?}");

        cfg.grants.advisory = true;
        cfg.grants.install = true;
        cfg.grants.path = vec![
            ka_agent_core::config::PathGrant {
                dir: PathBuf::from("/srv/ok"),
                access: ka_agent_core::config::Access::Allow,
            },
            ka_agent_core::config::PathGrant {
                dir: PathBuf::from("/srv/no"),
                access: ka_agent_core::config::Access::Deny,
            },
        ];
        let text = grants_lines(&cfg)[1].1.clone();
        assert_eq!(
            text,
            "grants: 2 paths (/srv/ok (allow), /srv/no (deny)), install on"
        );
    }
}

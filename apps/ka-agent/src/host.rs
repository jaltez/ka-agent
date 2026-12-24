//! The runtime host: one composition root shared by the daemon
//! (`ka-agent run`, channels + web + admin socket) and the local chat
//! (`ka-agent chat` when no daemon runs — same runtime, same admin socket,
//! no phone channels, no web).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ka_agent_core::DaemonConfig;
use ka_agent_runtime::{
    AgentEvent, Envelope, EventBus, InstanceLock, LockError, Runtime, Surface, paths::Paths,
};
use ka_agent_store::Store;
use tokio::sync::broadcast;

use crate::daemon::LogSurface;
use crate::identity::migrate_config_identities;
use crate::ipc;

/// What a host runs: phone channels and web (the daemon), or neither (the
/// local chat — it serves the IPC admin endpoint either way).
#[derive(Default)]
pub struct HostOptions {
    /// Telegram/Matrix pollers, their tokens and the voice transcriber.
    pub channels: bool,
    /// Web UI port override (`[web]` config still applies when `Some`).
    pub web_port: Option<u16>,
    /// Scripted engine turns (e2e).
    pub scenario: Option<PathBuf>,
}

/// A running composition: runtime, store, bus, spawned tasks and the
/// instance lock that proves ownership of the data root.
pub struct Host {
    pub runtime: Runtime,
    pub store: Arc<Store>,
    pub bus: Arc<EventBus>,
    shutdown: tokio::sync::watch::Sender<bool>,
    /// Set when a channel stops for good (a refused token): the daemon
    /// exits on it, non-zero, instead of staying up without the channel.
    fatal: tokio::sync::watch::Sender<Option<String>>,
    _lock: InstanceLock,
    /// The credential locks, held as long as their channels run.
    _token_locks: Vec<ka_agent_port::token_lock::TokenLock>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    sock_path: PathBuf,
    /// Subscribed before the runtime existed (its recovery notices count);
    /// the local chat takes it, the daemon never does.
    early_rx: Option<broadcast::Receiver<std::sync::Arc<Envelope>>>,
}

impl Host {
    /// The operator protocol's view of this host (`ka_agent_channels::ops`):
    /// what the admin endpoint and the local chat's own stream run their
    /// operations on.
    pub fn op_ctx(&self) -> ka_agent_channels::ops::OpCtx {
        ka_agent_channels::ops::OpCtx::new(
            self.runtime.clone(),
            Arc::clone(&self.store),
            Arc::clone(&self.bus),
        )
    }

    /// A receiver for the host's shutdown signal (the admin `shutdown` op
    /// fires it; the daemon waits on it next to SIGINT/SIGTERM).
    pub fn shutdown_rx(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// A receiver for a channel that stopped for good: `changed()` once
    /// the value is `Some(reason)`.
    pub fn fatal_rx(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.fatal.subscribe()
    }

    /// The bus receiver subscribed before the runtime existed. Taken once,
    pub fn take_early_rx(&mut self) -> Option<broadcast::Receiver<std::sync::Arc<Envelope>>> {
        self.early_rx.take()
    }

    /// Bring up everything a host runs. Every failure prints exactly what
    /// the daemon printed at that point and returns it as the error.
    pub fn start(config: &Path, opts: HostOptions) -> Result<Host, String> {
        // Strict, like every long-running path: a host with a broken config
        // must not silently run with defaults.
        let cfg = DaemonConfig::load(config).map_err(|e| crate::config_problem(config, &e))?;
        let paths = Paths::new(Paths::default_root());
        paths
            .ensure_dirs()
            .map_err(|e| format!("ka-agent: cannot create {}: {e}", paths.root().display()))?;
        // One runtime per data root: held for the whole host. Only after
        // acquiring it is a leftover admin socket provably stale.
        let lock = match InstanceLock::acquire(&paths) {
            Ok(l) => l,
            Err(LockError::Held(root)) => {
                return Err(crate::daemon::lock_held_text(&root));
            }
            Err(LockError::Io(e)) => {
                return Err(format!(
                    "ka-agent: cannot lock {}: {e}",
                    paths.instance_lock().display()
                ));
            }
        };
        let store = Store::open(&paths.state_db())
            .map(Arc::new)
            .map_err(|e| format!("ka-agent: cannot open {}: {e}", paths.state_db().display()))?;
        // The deprecated config allowlist migrates into the identities table
        // (§8.1): pairing is CLI-only now.
        let migrated = migrate_config_identities(&store, &cfg);
        if migrated > 0 {
            println!(
                "migrated {migrated} telegram.allow_user_ids entr(ies) into identities \
                 — remove the key from ka-agent.toml; manage links with `ka-agent identity`"
            );
        }

        let mut tasks = Vec::new();

        // Telegram token, resolved once (surface and channel share it).
        let token = if opts.channels && cfg.telegram.enabled {
            let secret_name = cfg
                .telegram
                .token_secret
                .clone()
                .unwrap_or_else(|| "telegram.bot_token".to_string());
            match ka_agent_core::secret::resolve(&secret_name, &paths.root().join("secrets")) {
                Ok(t) => Some(t),
                Err(e) => {
                    return Err(format!(
                        "ka-agent: cannot resolve telegram token {secret_name:?}: {e}\n\
                         set KA_AGENT_SECRET_TELEGRAM_BOT_TOKEN or run: \
                         ka-agent secret set {secret_name}"
                    ));
                }
            }
        } else {
            None
        };
        // Matrix token (resolved once; the surface and channel share it).
        let matrix_token = if opts.channels && cfg.matrix.enabled {
            let secret_name = cfg
                .matrix
                .token_secret
                .clone()
                .unwrap_or_else(|| "matrix.access_token".to_string());
            match ka_agent_core::secret::resolve(&secret_name, &paths.root().join("secrets")) {
                Ok(t) => Some(t),
                Err(e) => {
                    return Err(format!(
                        "ka-agent: cannot resolve matrix token {secret_name:?}: {e}\n\
                         set KA_AGENT_SECRET_MATRIX_ACCESS_TOKEN or run: \
                         ka-agent secret set {secret_name}"
                    ));
                }
            }
        } else {
            None
        };
        // Slack (workspace app): resolved before the runtime so its surface
        // joins the fan-out; the connector itself starts after the runtime
        // exists.
        let slack_parts = if opts.channels && cfg.slack.enabled {
            let secrets = paths.root().join("secrets");
            let Some(scfg) = ka_agent_channels::slack::SlackConfig::from_config(&cfg, &secrets)
                .map_err(|e| format!("ka-agent: {e}"))?
            else {
                return Err(
                    "ka-agent: slack.enabled is set but the Slack config could not be resolved"
                        .into(),
                );
            };
            let parts = ka_agent_channels::slack::SlackParts::new(&scfg);
            Some((scfg, parts))
        } else {
            None
        };
        // Discord: same shape (surface first, connector after the runtime).
        let discord_parts = if opts.channels && cfg.discord.enabled {
            let secrets = paths.root().join("secrets");
            let Some(dcfg) = ka_agent_channels::discord::DiscordConfig::from_config(&cfg, &secrets)
                .map_err(|e| format!("ka-agent: {e}"))?
            else {
                return Err(
                    "ka-agent: discord.enabled is set but the Discord config could not be resolved"
                        .into(),
                );
            };
            let parts = ka_agent_channels::discord::DiscordParts::new(&dcfg);
            Some((dcfg, parts))
        } else {
            None
        };
        // WhatsApp (a linked-device wacli child): the surface joins the
        // fan-out now; its loopback webhook ingress goes to the web server
        // and the supervised sync child starts after the runtime exists.
        let whatsapp = (opts.channels && cfg.whatsapp.enabled).then(|| {
            let ingress = ka_agent_channels::whatsapp::WacliIngress::new();
            let store_dir = ka_agent_channels::whatsapp::store_dir(&cfg, paths.root());
            let surface = Arc::new(ka_agent_channels::WhatsappSurface::new(
                &cfg.whatsapp.binary,
                &store_dir,
                Arc::clone(&ingress),
            ));
            (surface, ingress)
        });
        // Surfaces fan out: the journal (daemon), the event bus (attached
        // terminals, the web chat, and the local chat's own reader), and
        // every enabled channel.
        let bus = Arc::new(EventBus::new());
        // Subscribe before the runtime exists: its recovery notices count.
        let early_rx = bus.subscribe();
        let mut surfaces: Vec<Arc<dyn Surface>> = if opts.channels {
            vec![Arc::new(LogSurface), bus.clone()]
        } else {
            vec![bus.clone()]
        };
        let _telegram_surface = token.as_ref().map(|t| {
            // The operator's last chat survives restarts, so reminders and
            // cron output arrive before anyone writes again.
            let initial_chat = store
                .meta_get("telegram.chat_id")
                .ok()
                .flatten()
                .and_then(|s| s.parse::<i64>().ok());
            let s: Arc<ka_agent_channels::TelegramSurface> =
                Arc::new(ka_agent_channels::TelegramSurface::new(
                    cfg.telegram.api_base().to_string(),
                    t.clone(),
                    initial_chat,
                    Some(Arc::clone(&store)),
                ));
            s.set_streaming(cfg.telegram.stream);
            s.set_voice_out();
            surfaces.push(s.clone());
            s
        });
        let matrix_surface = matrix_token.as_ref().map(|t| {
            let homeserver = cfg.matrix.homeserver.clone().unwrap_or_default();
            // The last room the operator wrote from survives restarts, so
            // proactive notices are delivered before anyone writes again.
            let initial_room = store.meta_get("matrix.room_id").ok().flatten();
            let mut surface = ka_agent_channels::MatrixSurface::new(
                ka_agent_channels::MatrixConfig {
                    homeserver,
                    user_id: cfg.matrix.user_id.clone(),
                    token: t.clone(),
                    transcriber: None,
                },
                initial_room,
            );
            surface.set_store(store.clone());
            surface.set_voice_out();
            let s: Arc<ka_agent_channels::MatrixSurface> = Arc::new(surface);
            surfaces.push(s.clone());
            s
        });
        if let Some((_, parts)) = &slack_parts {
            surfaces.push(parts.surface());
        }
        if let Some((_, parts)) = &discord_parts {
            surfaces.push(parts.surface());
        }
        if let Some((surface, _)) = &whatsapp {
            surfaces.push(surface.clone());
        }
        // Operator hooks ride the fan-out (agent events only; engine
        // events were composed into the engine layer).
        if !cfg.hooks.is_empty() {
            surfaces.push(ka_agent_runtime::hooks::HookSurface::start(
                cfg.hooks.clone(),
                cfg.workspace_path(),
            ));
        }
        let surface: Arc<dyn Surface> = Arc::new(ka_agent_channels::MultiSurface::new(surfaces));

        let mut port = ka_agent_port::WorkerPort::with_current_exe();
        if let Some(sc) = opts.scenario {
            port.scenario_override = Some(sc);
        }
        let runtime = Runtime::new(
            cfg.clone(),
            paths.clone(),
            Arc::clone(&store),
            port,
            Arc::clone(&surface),
        )
        .map_err(|e| format!("ka-agent: runtime init failed: {e}"))?;
        runtime.set_config_path(config.to_path_buf());
        if let Some((surface, _)) = &whatsapp {
            surface.set_store(Arc::clone(&store));
        }
        // Approval profile: reads, proposals and local writes never ask.
        // The app owns the tool registry, so it computes the exact names
        // (engine-visible `kagent__*` + granted web_search) once at start.
        {
            let mut names: Vec<String> = ka_agent_channels::tools::BUILTINS
                .iter()
                .filter(|t| ka_agent_channels::tools::auto_allowed(t.effect))
                .map(|t| format!("kagent__{}", t.name))
                .collect();
            names.extend(ka_agent_channels::tools::plugins::auto_allow_names(&paths));
            if cfg.search.is_some() {
                names.push("web_search".to_string());
            }
            runtime.set_auto_allow(names);
        }
        // `voice.out*` are live for the phone surfaces on every reload path,
        // the config file watcher's included (ops.rs used to re-sync two of
        // them by hand).
        runtime.on_config_reload(Arc::new(|cfg| {
            ka_agent_channels::voice::Out::global().sync_config(cfg.voice.as_ref());
        }));

        // No-agent cron handlers (M11): the calendar digest runs without the
        // engine. Registered right after the runtime exists, before any tick.
        {
            let st = Arc::clone(&store);
            let tz = cfg.time_zone();
            runtime.set_no_agent_handler(
                "calendar",
                Arc::new(move |src| ka_agent_channels::calendar::digest_in(src, &st, &tz)),
            );
        }

        // Self-update (`/update` from any channel): the release machinery
        // lives in this binary (update_cli), so the runtime dispatches to
        // a hook. The flow is permission-gated inside — the daemon only
        // updates when it can replace its own binary.
        {
            let p = paths.clone();
            let rt = runtime.clone();
            runtime.set_updater(Arc::new(move |check_only| {
                crate::update_cli::update_from_daemon(check_only, &p, &rt)
            }));
        }
        let name = runtime.persona_name();
        if opts.channels {
            println!(
                "ka-agent run · {} is awake · session {} · data {}",
                name,
                runtime
                    .session_id_for(&ka_agent_core::Principal::operator())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "—".to_string()),
                paths.root().display()
            );
        }

        let maintenance = runtime.clone();
        tasks.push(tokio::spawn(async move {
            maintenance
                .run_maintenance(std::time::Duration::from_secs(15))
                .await;
        }));

        // Update discovery (F4): the resident daemon checks the release
        // metadata on its own — weekly by default — so `status` and a
        // Notice say a newer release exists even if the operator never
        // types `update check`. Test seam: KA_AGENT_UPDATE_INTERVAL_SECS.
        {
            let updater = runtime.clone();
            let check_store = Arc::clone(&store);
            let period = std::env::var("KA_AGENT_UPDATE_INTERVAL_SECS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|s| *s > 0)
                .map(std::time::Duration::from_secs)
                .unwrap_or(std::time::Duration::from_secs(7 * 24 * 3600));
            tasks.push(tokio::spawn(async move {
                // First check shortly after boot (bounded by the period so
                // a test seam stays fast).
                tokio::time::sleep(period.min(std::time::Duration::from_secs(30))).await;
                loop {
                    // `reqwest::blocking` owns a runtime; dropping it inside
                    // this async task panics, so the fetch runs on the
                    // blocking pool.
                    if let Ok(Ok((latest, newer))) =
                        tokio::task::spawn_blocking(crate::update_cli::latest_release).await
                    {
                        crate::update_cli::record_check_in(&check_store, &latest);
                        updater.set_update_available(newer.then_some(latest));
                    }
                    tokio::time::sleep(period).await;
                }
            }));
        }

        // The interactive `/model` listing reads the models.dev snapshot
        // from the runtime: load it at boot and refresh daily (a fresh
        // cache costs no request; a fetch only happens past 24 h).
        {
            let loader = runtime.clone();
            let reg_root = paths.root().to_path_buf();
            tasks.push(tokio::spawn(async move {
                loop {
                    let rt = loader.clone();
                    let root = reg_root.clone();
                    if let Ok(reg) =
                        tokio::task::spawn_blocking(move || crate::models_live::load(&root, false))
                            .await
                    {
                        rt.set_model_registry(reg);
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(24 * 3600)).await;
                }
            }));
        }

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let (fatal_tx, _) = tokio::sync::watch::channel(None);

        // Voice-note transcription for the phone channels (key from the
        // engine `.env` tier, like every provider key).
        let transcriber = if opts.channels {
            cfg.voice.as_ref().and_then(|voice| {
                let env = ka_agent_port::catalog::read_env_file(
                    &ka_agent_port::catalog::engine_env_path(&paths.engine_home()),
                );
                ka_agent_channels::voice::Transcriber::from_config(voice, &env)
                    .map_err(|e| eprintln!("ka-agent: {e} (voice notes off)"))
                    .ok()
            })
        } else {
            None
        };

        // One bot token, one poller: refuse before the fight starts (the
        // provider would answer 409 and the two daemons would steal updates).
        let mut token_locks = Vec::new();
        if opts.channels {
            let base = ka_agent_core::layout::base_dir();
            for (kind, t) in [("telegram", &token), ("matrix", &matrix_token)] {
                if let Some(t) = t {
                    match ka_agent_port::token_lock::acquire(
                        kind,
                        t,
                        &ka_agent_core::layout::profile_name(),
                        &base,
                    ) {
                        Ok(lock) => token_locks.push(lock),
                        Err(e) => return Err(format!("ka-agent: {e}")),
                    }
                }
            }
        }
        if let Some(token) = token {
            let mut tcfg = ka_agent_channels::TelegramConfig::from_config(&cfg, token);
            tcfg.transcriber = transcriber.clone();
            let channel =
                ka_agent_channels::TelegramChannel::new(tcfg, runtime.clone(), Arc::clone(&store));
            // A poller that stops on its own ends the daemon: the Bot API
            // refused the token, and nothing would reach the phone until it
            // is fixed and the daemon started again. A network error keeps
            // the poller (and the daemon) alive inside `run`.
            let fatal = fatal_tx.clone();
            let rx = shutdown_rx.clone();
            tasks.push(tokio::spawn(async move {
                if let Err(reason) = channel.run(rx).await {
                    // `send_replace`, not `send`: the token can be refused
                    // before `run_daemon` has its receiver, and `send` drops
                    // a value nobody is listening for yet.
                    fatal.send_replace(Some(reason.to_string()));
                }
            }));
        }
        if let (Some(surface), Some(token)) = (matrix_surface, matrix_token) {
            let mcfg = ka_agent_channels::MatrixConfig {
                homeserver: cfg.matrix.homeserver.clone().unwrap_or_default(),
                user_id: cfg.matrix.user_id.clone(),
                token,
                transcriber: transcriber.clone(),
            };
            let channel = ka_agent_channels::MatrixChannel::new(
                mcfg,
                runtime.clone(),
                Arc::clone(&store),
                surface,
            );
            use ka_agent_channels::Channel as _;
            tasks.push(tokio::spawn(channel.run(shutdown_rx.clone())));
            if opts.channels {
                println!(
                    "matrix channel on {}",
                    cfg.matrix.homeserver.clone().unwrap_or_default()
                );
            }
        }

        if let Some((_, parts)) = &slack_parts {
            parts.attach_runtime(&runtime);
        }
        if let Some((_, parts)) = &discord_parts {
            parts.attach_runtime(&runtime);
        }
        if let Some((scfg, parts)) = slack_parts {
            let teams = scfg.teams.clone();
            let channel = std::sync::Arc::new(ka_agent_channels::slack::SlackChannel::new(
                scfg,
                runtime.clone(),
                Arc::clone(&store),
                parts,
            ));
            if opts.channels {
                println!("slack channel on workspace(s) {}", teams.join(", "));
            }
            tasks.push(tokio::spawn(channel.run(shutdown_rx.clone())));
        }

        if let Some((dcfg, parts)) = discord_parts {
            let guilds = dcfg.guilds.clone();
            let channel = std::sync::Arc::new(ka_agent_channels::discord::DiscordChannel::new(
                dcfg,
                runtime.clone(),
                Arc::clone(&store),
                parts,
            ));
            if opts.channels {
                println!("discord channel on guild(s) {}", guilds.join(", "));
            }
            tasks.push(tokio::spawn(channel.run(shutdown_rx.clone())));
        }

        // Knowledge-base syncs: the runtime asks on every maintenance tick;
        // this hook decides which sources are due and runs one connector per
        // source, pausing a source (with a notice) when it fails.
        {
            let store = Arc::clone(&store);
            let paths = paths.clone();
            let rt = runtime.clone();
            // One sync per source at a time: a slow connector must not run
            // concurrently with its own next tick.
            let in_flight: Arc<std::sync::Mutex<std::collections::HashSet<String>>> =
                Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
            runtime.set_kb_sync(Arc::new(move || {
                let store = Arc::clone(&store);
                let secrets = paths.root().join("secrets");
                let rt = rt.clone();
                let in_flight = std::sync::Arc::clone(&in_flight);
                let Ok(sources) = store.list_kb_sources() else {
                    return;
                };
                let now = ka_agent_core::now_ms();
                for src in sources {
                    let key = format!(
                        "kbsync:last:{}:{}:{}",
                        src.kb_name, src.kind, src.target
                    );
                    let error_key = format!("{key}:error");
                    let last: i64 = store
                        .meta_get(&key)
                        .ok()
                        .flatten()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    if now - last < src.schedule_ms.max(60_000) {
                        continue;
                    }
                    // A failing source stays paused until an operator looks
                    // (`ka-agent kb source sync` clears it).
                    if store.meta_get(&error_key).ok().flatten().is_some_and(|e| !e.is_empty()) {
                        continue;
                    }
                    store.meta_set(&key, &now.to_string()).ok();
                    if !in_flight.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone()) {
                        continue;
                    }
                    let store = Arc::clone(&store);
                    let secrets = secrets.clone();
                    let rt = rt.clone();
                    let in_flight = std::sync::Arc::clone(&in_flight);
                    tokio::spawn(async move {
                        let result =
                            ka_agent_channels::kbsync::sync(&store, &src, &secrets).await;
                        in_flight
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&key);
                        match result {
                            Ok(report) => {
                                store.meta_set(&error_key, "").ok();
                                let mut rec = ka_agent_core::AuditRecord::new(
                                    "kbsync",
                                    "kb.sync",
                                    &format!("{}:{}", report.kb, src.kind),
                                    Some(format!(
                                        "{} indexed, {} unchanged, {} removed",
                                        report.indexed, report.unchanged, report.removed
                                    )),
                                );
                                let _ = store.append_audit(&mut rec);
                            }
                            Err(e) => {
                                store.meta_set(&error_key, &e).ok();
                                let mut rec = ka_agent_core::AuditRecord::new(
                                    "kbsync",
                                    "kb.sync_failed",
                                    &format!("{}:{}", src.kb_name, src.kind),
                                    Some(e.clone()),
                                );
                                let _ = store.append_audit(&mut rec);
                                rt.emit(ka_agent_runtime::AgentEvent::Notice {
                                    text: format!(
                                        "knowledge sync paused for {} ({}): {e} — fix it and run `ka-agent kb source sync {} {}`{}",
                                        src.kb_name,
                                        src.kind,
                                        src.kb_name,
                                        src.kind,
                                        if e.contains("secret") || e.contains("token") || e.contains("401") || e.contains("403")
                                        {
                                            format!(
                                                " (check the token file under {})",
                                                secrets.display()
                                            )
                                        } else {
                                            String::new()
                                        }
                                    ),
                                });
                            }
                        }
                    });
                }
            }));
        }

        // Admin socket: newline-delimited JSON. The lock above proves a
        // leftover socket is stale.
        let listener = ipc::IpcListener::bind(&paths).map_err(|e| {
            format!(
                "ka-agent: cannot bind {}: {e}",
                ipc::socket_path(&paths).display()
            )
        })?;
        let sock_path = ipc::socket_path(&paths);
        if opts.channels {
            println!("admin socket {}", sock_path.display());
        }

        // Web UI (M7): loopback-only, session auth; `[web]` in the config,
        // or `--web-port` as an override. Only the daemon serves it — a
        // local `chat` is a client and never binds the panel port (an
        // occupied 8480 on a second profile must not garble its screen).
        let web_port = if opts.channels {
            opts.web_port
                .or_else(|| cfg.web.enabled.then_some(cfg.web.port))
        } else {
            None
        };
        // WhatsApp: the channel starts once the web port is known (wacli
        // posts to it) and hands its ingress to the web server below.
        let wacli_ingress = match (&whatsapp, web_port) {
            (Some((surface, ingress)), Some(port)) => {
                let wcfg = ka_agent_channels::WhatsappConfig::from_config(
                    &cfg,
                    paths.root(),
                    Some(port),
                    &cfg.web.bind,
                );
                let channel = ka_agent_channels::WhatsappChannel::new(
                    wcfg,
                    runtime.clone(),
                    Arc::clone(&store),
                    surface.clone(),
                    ingress.clone(),
                );
                if opts.channels {
                    println!(
                        "whatsapp channel on the self-chat (wacli store {})",
                        ka_agent_channels::whatsapp::store_dir(&cfg, paths.root()).display()
                    );
                }
                use ka_agent_channels::Channel as _;
                tasks.push(tokio::spawn(channel.run(shutdown_rx.clone())));
                Some(ingress.clone())
            }
            _ => None,
        };
        if whatsapp.is_some() && web_port.is_none() {
            runtime.note_channel_err(
                "whatsapp",
                "web panel off: the wacli webhook needs [web] enabled",
            );
        }
        if let Some(web_port) = web_port {
            let bind = cfg.web.bind.clone();
            let public_url = cfg.web.public_url.clone();
            let web = ka_agent_web::WebServer::new(
                web_port,
                bind,
                public_url,
                runtime.clone(),
                Arc::clone(&store),
                Arc::clone(&bus),
            );
            let web = match wacli_ingress {
                Some(ingress) => web.with_wacli(ingress),
                None => web,
            };
            let web_rx = shutdown_rx.clone();
            let notice_bus = Arc::clone(&bus);
            tasks.push(tokio::spawn(async move {
                if let Err(e) = web.run(web_rx).await {
                    // A failure this late is operational news, not stderr:
                    // the surfaces the operator already watches carry it
                    // without corrupting a live terminal area.
                    notice_bus.emit(&Envelope::new(
                        0,
                        AgentEvent::Notice {
                            text: format!("web UI disabled: {e}"),
                        },
                    ));
                }
            }));
            if opts.channels {
                let host = if cfg.web.bind == "0.0.0.0" || cfg.web.bind == "::" {
                    "127.0.0.1"
                } else {
                    cfg.web.bind.as_str()
                };
                println!("web UI http://{host}:{web_port} (open it with: ka-agent dashboard)");
            }
        }
        let ctx = ka_agent_channels::ops::OpCtx::new(
            runtime.clone(),
            Arc::clone(&store),
            Arc::clone(&bus),
        )
        .with_config(config.to_path_buf())
        .with_shutdown(shutdown_tx.clone());
        tasks.push(tokio::spawn(async move {
            loop {
                let Ok(stream) = listener.accept().await else {
                    continue;
                };
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    if let Err(e) = ipc::serve_admin(stream, ctx).await {
                        eprintln!("ka-agent: admin request: {e}");
                    }
                });
            }
        }));

        Ok(Host {
            runtime,
            store,
            bus,
            shutdown: shutdown_tx,
            fatal: fatal_tx,
            _lock: lock,
            _token_locks: token_locks,
            tasks,
            sock_path,
            early_rx: Some(early_rx),
        })
    }

    /// Stop the host: signal every spawned task, abort the acceptors, and
    /// remove the admin socket so a stopped host looks stopped (leaving it
    /// behind made `ka-agent restore` refuse after any clean stop). The
    /// credential locks go with it: dropped at the end, with their channels
    /// already stopped.
    pub fn shutdown(self) {
        let _ = self.shutdown.send(true);
        for task in self.tasks {
            task.abort();
        }
        // The admin socket is created (and removed) at startup normally;
        // remove it here so a stopped host looks stopped.
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

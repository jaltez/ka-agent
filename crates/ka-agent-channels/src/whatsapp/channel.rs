//! WhatsappChannel: the supervised `wacli sync --follow` child, its
//! stderr events as channel health, and the inbound turn path.

use super::client::WEBHOOK_SECRET_NAME;
use super::surface::WhatsappSurface;
use super::{
    InboundMedia, InboundMessage, LOGGED_OUT, NOT_LINKED, SYNC_PID_KEY, WacliIngress,
    WhatsappConfig,
};
use crate::channel::Channel;
use crate::commands::{self, Outcome};
use ka_agent_core::Principal;
use ka_agent_runtime::Runtime;
use ka_agent_store::Store;
use rand_core::{OsRng, RngCore};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// Backoff after an abnormal sync exit: 1 s, doubling, capped here.
const BACKOFF_FIRST: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// A child that ran this long resets the backoff.
const BACKOFF_RESET_AFTER: Duration = Duration::from_secs(60);
/// Refused outbox chunks are redelivered this often while connected.
const RETRY_EVERY: Duration = Duration::from_secs(30);
/// A message wacli stamped before channel start minus this is history,
/// not a turn (the offline backlog a connect replays is minutes, not
/// days).
const HISTORY_GRACE_MS: i64 = 15 * 60 * 1000;

pub struct WhatsappChannel {
    cfg: WhatsappConfig,
    runtime: Runtime,
    store: Arc<Store>,
    surface: Arc<WhatsappSurface>,
    ingress: Arc<WacliIngress>,
}

impl WhatsappChannel {
    pub fn new(
        cfg: WhatsappConfig,
        runtime: Runtime,
        store: Arc<Store>,
        surface: Arc<WhatsappSurface>,
        ingress: Arc<WacliIngress>,
    ) -> Self {
        Self {
            cfg,
            runtime,
            store,
            surface,
            ingress,
        }
    }

    /// The self-chat address and the source stamp for its turns
    /// (`whatsapp:<linked jid>`).
    fn source(jid: &str) -> String {
        format!("whatsapp:{jid}")
    }

    /// One self-chat message through the same intake as every channel.
    async fn handle(&self, jid: &str, msg: InboundMessage) {
        let source = Self::source(jid);
        let text = match &msg.media {
            Some(media) => self.inbound_text(jid, &msg, media).await,
            None => msg.text.clone(),
        };
        if text.trim().is_empty() {
            return;
        }
        match commands::route(&self.runtime, &source, &text).await {
            Outcome::Reply(reply) => self.surface.enqueue_text(&reply),
            Outcome::Silent => {}
            Outcome::NotACommand => {
                if let Err(e) = self.runtime.handle_message(&text, &source).await {
                    eprintln!("whatsapp: handle_message: {e}");
                }
            }
        }
    }

    /// A media message: the bytes, when wacli kept them, land in the
    /// workspace attachments; the caption and the metadata are the turn
    /// either way.
    async fn inbound_text(&self, jid: &str, msg: &InboundMessage, media: &InboundMedia) -> String {
        let who = self
            .runtime
            .principal_for_source(&Self::source(jid))
            .unwrap_or_else(Principal::operator);
        let attachment = match self.fetch_media(jid, &msg.id, media, &who).await {
            Ok(rel) => format!("[attachment saved: @{rel} — {}]", media_label(media)),
            Err(e) => format!("[attachment not read: {} — {e}]", media_label(media)),
        };
        match msg.text.trim() {
            "" => attachment,
            caption => format!("{caption}\n\n{attachment}"),
        }
    }

    /// `wacli media download` for one message → a workspace attachment.
    async fn fetch_media(
        &self,
        jid: &str,
        id: &str,
        media: &InboundMedia,
        who: &Principal,
    ) -> Result<String, String> {
        let name = crate::attachments::sanitize_attachment_name(&media.filename)
            .or_else(|| {
                crate::attachments::sanitize_attachment_name(&format!(
                    "{}-{}",
                    media.kind,
                    ka_agent_core::ids::short_id(id)
                ))
            })
            .unwrap_or_else(|| "attachment".to_string());
        let dir = std::env::temp_dir().join(format!(
            "ka-whatsapp-media-{}-{}",
            std::process::id(),
            ka_agent_core::ids::short_id(id)
        ));
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let out = dir.join(&name);
        // Resolved around the download, like the other channels: a
        // privacy change mid-download discards the file.
        let before = self.runtime.private_session_token_for(who);
        let fetched = self.surface.client().media_download(jid, id, &out).await;
        let bytes = fetched.and_then(|()| {
            std::fs::read(&out).map_err(|e| format!("reading the downloaded media: {e}"))
        });
        let _ = std::fs::remove_dir_all(&dir);
        let bytes = bytes?;
        let after = self.runtime.private_session_token_for(who);
        let workspace = self.runtime.workspace_for(who);
        match (&before, &after) {
            (Some(short), Some(now)) if short == now => {
                crate::attachments::save_private_attachment_bytes(&workspace, short, &name, &bytes)
            }
            (None, None) => crate::attachments::save_attachment_bytes(&workspace, &name, &bytes),
            _ => Err(
                "the private conversation ended while this file was downloading — it was not saved"
                    .into(),
            ),
        }
    }

    /// One `--events` NDJSON line from the sync child's stderr. `true`
    /// when it ended the channel (`logged_out`).
    fn on_event(&self, line: &str) -> bool {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            // Human text (a crash trace, a libsignal warning): not an
            // event; nothing to act on.
            return false;
        };
        let event = value["event"].as_str().unwrap_or("");
        match event {
            "connected" => self.runtime.note_channel_ok("whatsapp"),
            "reconnecting" | "disconnected" | "stale" | "stream_replaced" => {
                self.runtime.note_channel_err("whatsapp", event);
            }
            "logged_out" => return true,
            "error" => {
                let message = value["data"]["message"]
                    .as_str()
                    .or_else(|| value["message"].as_str())
                    .unwrap_or("sync error");
                self.runtime
                    .note_channel_err("whatsapp", &format!("error: {message}"));
            }
            // Warnings name other chats' undecryptable messages: never
            // logged (content-free counters only would be, and they are
            // not needed).
            _ => {}
        }
        false
    }
}

/// `"<kind> <filename> (<size>)"` for one media message.
fn media_label(media: &InboundMedia) -> String {
    let size = match media.file_length {
        0 => String::new(),
        n if n < 1024 * 1024 => format!(" ({} KB)", n / 1024),
        n => format!(" ({} MB)", n / (1024 * 1024)),
    };
    format!(
        "{} {}{size}",
        if media.kind.is_empty() {
            "file"
        } else {
            &media.kind
        },
        media.filename
    )
    .trim()
    .to_string()
}

enum End {
    Shutdown,
    LoggedOut,
    Exited(Option<std::process::ExitStatus>),
}

impl Channel for WhatsappChannel {
    fn name(&self) -> &'static str {
        "whatsapp"
    }

    fn run(self, shutdown: watch::Receiver<bool>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(self.serve(shutdown))
    }
}

impl WhatsappChannel {
    async fn serve(self, mut shutdown: watch::Receiver<bool>) {
        let Some((jid, secret)) = self.link().await else {
            return;
        };
        let Some(outbound) = self.surface.take_receiver() else {
            eprintln!("whatsapp: outbound queue already taken; not starting");
            return;
        };
        let sender = {
            let inner = self.surface.shared();
            tokio::spawn(super::surface::sender_loop(
                inner,
                outbound,
                shutdown.clone(),
            ))
        };
        // Refused chunks from before this start go out first.
        let recovered = self.surface.retry_failed();
        if recovered > 0 {
            eprintln!("whatsapp: redelivering {recovered} refused chunk(s)");
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<InboundMessage>();
        self.ingress.open(
            &secret,
            &jid,
            tx,
            ka_agent_core::now_ms() - HISTORY_GRACE_MS,
        );
        let mut backoff = BACKOFF_FIRST;
        let mut retry_tick = tokio::time::interval(RETRY_EVERY);
        retry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let end = loop {
            let mut cmd = self.surface.client().sync_command(
                self.cfg.webhook_url.as_deref().unwrap_or(""),
                &secret,
                self.cfg.download_media,
            );
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt as _;
                cmd.as_std_mut().process_group(0);
            }
            let started = tokio::time::Instant::now();
            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(e) => {
                    let text = if e.kind() == std::io::ErrorKind::NotFound {
                        format!(
                            "{} not found — install it: {}",
                            self.cfg.binary,
                            super::INSTALL_URL
                        )
                    } else {
                        format!("cannot start wacli sync: {e}")
                    };
                    eprintln!("whatsapp: {text}");
                    self.runtime.note_channel_err("whatsapp", &text);
                    break End::Shutdown;
                }
            };
            let pid = child.id();
            if let Some(pid) = pid {
                let _ = self.store.meta_set(SYNC_PID_KEY, &pid.to_string());
            }
            eprintln!("whatsapp: wacli sync started (pid {pid:?}); linked as {jid}");
            let stderr = child.stderr.take();
            let (ev_tx, mut ev_rx) = mpsc::channel::<String>(64);
            let reader = tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let Some(stderr) = stderr else {
                    return;
                };
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if ev_tx.send(line).await.is_err() {
                        break;
                    }
                }
            });
            let outcome = loop {
                tokio::select! {
                    _ = shutdown.changed() => break End::Shutdown,
                    _ = retry_tick.tick() => {
                        if self.surface.retry_failed() > 0 {
                            eprintln!("whatsapp: redelivering refused chunks");
                        }
                    }
                    msg = rx.recv() => {
                        if let Some(msg) = msg {
                            self.handle(&jid, msg).await;
                        }
                    }
                    line = ev_rx.recv() => match line {
                        Some(line) if self.on_event(&line) => break End::LoggedOut,
                        Some(_) => {}
                        None => {
                            // stderr closed: wait for the exit status.
                        }
                    },
                    status = child.wait() => break End::Exited(status.ok()),
                }
            };
            // The child may exit before its last stderr lines were read
            // (`logged_out` then exit): drain them before deciding.
            let outcome = match outcome {
                End::Exited(status) => {
                    let _ = tokio::time::timeout(Duration::from_secs(2), reader).await;
                    let mut outcome = End::Exited(status);
                    while let Ok(line) = ev_rx.try_recv() {
                        if self.on_event(&line) {
                            outcome = End::LoggedOut;
                        }
                    }
                    outcome
                }
                other => {
                    reader.abort();
                    other
                }
            };
            self.kill(&mut child).await;
            match outcome {
                End::Shutdown => break End::Shutdown,
                End::LoggedOut => break End::LoggedOut,
                End::Exited(status) => {
                    // Any exit while the daemon runs is abnormal (a crash,
                    // a lost session, a storage cap): say so and restart.
                    let ran = started.elapsed();
                    let text = match status {
                        Some(status) => format!("sync exited ({status}); restarting"),
                        None => "sync exited (status unknown); restarting".to_string(),
                    };
                    eprintln!("whatsapp: {text}");
                    self.runtime.note_channel_err("whatsapp", &text);
                    if ran >= BACKOFF_RESET_AFTER {
                        backoff = BACKOFF_FIRST;
                    }
                    if sleeps(&mut shutdown, backoff).await {
                        break End::Shutdown;
                    }
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                }
            }
        };
        self.ingress.close();
        self.surface.set_linked(None);
        let _ = self.store.meta_set(SYNC_PID_KEY, "");
        if let End::LoggedOut = end {
            self.runtime.note_channel_err("whatsapp", LOGGED_OUT);
            self.runtime.emit(ka_agent_runtime::AgentEvent::Notice {
                text: format!("WhatsApp {LOGGED_OUT}"),
            });
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), sender).await;
        eprintln!("whatsapp: channel stopped");
    }

    /// The store, the secret and the linked JID: everything the channel
    /// needs before the first sync child. `None` leaves the channel down
    /// with the reason in its health.
    async fn link(&self) -> Option<(String, String)> {
        if self.cfg.webhook_url.as_deref().is_none_or(str::is_empty) {
            self.runtime.note_channel_err(
                "whatsapp",
                "web panel off: the wacli webhook needs [web] enabled",
            );
            return None;
        }
        if let Err(e) = std::fs::create_dir_all(&self.cfg.store) {
            let text = format!("store {}: {e}", self.cfg.store.display());
            eprintln!("whatsapp: {text}");
            self.runtime.note_channel_err("whatsapp", &text);
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&self.cfg.store, std::fs::Permissions::from_mode(0o700));
        }
        let status = match self.surface.client().auth_status().await {
            Ok(status) => status,
            Err(e) => {
                eprintln!("whatsapp: {e}");
                self.runtime.note_channel_err("whatsapp", &e);
                return None;
            }
        };
        let jid = status
            .authenticated
            .then_some(status.linked_jid)
            .flatten()
            .filter(|j| !j.trim().is_empty());
        let Some(jid) = jid else {
            eprintln!("whatsapp: {NOT_LINKED}");
            self.runtime.note_channel_err("whatsapp", NOT_LINKED);
            return None;
        };
        let secret = match self.secret() {
            Ok(s) => s,
            Err(e) => {
                let text = format!("webhook secret: {e}");
                eprintln!("whatsapp: {text}");
                self.runtime.note_channel_err("whatsapp", &text);
                return None;
            }
        };
        self.surface.set_linked(Some(&jid));
        Some((jid, secret))
    }

    /// The per-install webhook secret from the secret store, generated
    /// on first use (`wacli.webhook`, a `0600` file — never the config).
    fn secret(&self) -> Result<String, String> {
        match ka_agent_core::secret::resolve(WEBHOOK_SECRET_NAME, &self.cfg.secrets_dir) {
            Ok(s) if !s.trim().is_empty() => Ok(s.trim().to_string()),
            _ => {
                let mut bytes = [0u8; 32];
                OsRng
                    .try_fill_bytes(&mut bytes)
                    .map_err(|e| format!("no randomness available: {e}"))?;
                let secret: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
                ka_agent_core::secret::store(WEBHOOK_SECRET_NAME, &secret, &self.cfg.secrets_dir)
                    .map_err(|e| e.to_string())?;
                Ok(secret)
            }
        }
    }

    /// SIGKILL the sync child's whole process group and reap it.
    async fn kill(&self, child: &mut tokio::process::Child) {
        if let Some(pid) = child.id() {
            let _ = ka_agent_port::kill_process_tree(pid);
            let _ = child.start_kill();
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    }
}

/// Sleep `d` unless shutdown fires first (`true` when it did).
async fn sleeps(shutdown: &mut watch::Receiver<bool>, d: Duration) -> bool {
    tokio::select! {
        _ = shutdown.changed() => true,
        _ = tokio::time::sleep(d) => false,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{InboundMedia, media_label};

    #[test]
    fn media_labels_carry_kind_name_and_size() {
        let m = InboundMedia {
            kind: "image".into(),
            filename: "cat.jpg".into(),
            file_length: 2048,
            ..InboundMedia::default()
        };
        assert_eq!(media_label(&m), "image cat.jpg (2 KB)");
        assert_eq!(media_label(&InboundMedia::default()), "file");
    }
}

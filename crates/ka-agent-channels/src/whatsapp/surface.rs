//! WhatsappSurface: the outbound `Surface` impl (settled answers, notices,
//! approval cards, files). WhatsApp has no drafts to edit, so the settled
//! answer is sent once, chunked; every message is one `wacli send` child,
//! drained in order by one sender task so rapid sends stay paced.

use super::WacliIngress;
use super::client::{WacliClient, chunk_text};
use crate::commands;
use ka_agent_runtime::Envelope;
use ka_agent_runtime::event::AgentEvent;
use ka_agent_runtime::surface::Surface;
use ka_agent_store::Store;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// WhatsApp caps a text message near 65 536 chars; one conservative chunk
/// keeps a long answer a handful of messages.
pub const REPLY_CHUNK: usize = 4000;

/// One queued send.
#[derive(Debug)]
pub(in crate::whatsapp) enum Outbound {
    /// `chunk` names the outbox row (`turn`, 1-based chunk index) a
    /// failed send marks `failed` for redelivery; `None` for notices,
    /// cards and command replies.
    Text {
        text: String,
        chunk: Option<(String, u32)>,
    },
    File {
        path: PathBuf,
        name: String,
        caption: String,
    },
}

pub(in crate::whatsapp) struct Inner {
    client: WacliClient,
    ingress: Arc<WacliIngress>,
    /// The self-chat to write to; `None` until the channel links.
    jid: Mutex<Option<String>>,
    tx: mpsc::UnboundedSender<Outbound>,
    rx: Mutex<Option<mpsc::UnboundedReceiver<Outbound>>>,
    /// The daemon's store (outbox redelivery); `None` in tests.
    store: Mutex<Option<Arc<Store>>>,
}

/// The WhatsApp surface: everything destined for the operator's self-chat.
pub struct WhatsappSurface {
    inner: Arc<Inner>,
}

impl WhatsappSurface {
    pub fn new(binary: &str, store_dir: &std::path::Path, ingress: Arc<WacliIngress>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            inner: Arc::new(Inner {
                client: WacliClient::new(binary, store_dir),
                ingress,
                jid: Mutex::new(None),
                tx,
                rx: Mutex::new(Some(rx)),
                store: Mutex::new(None),
            }),
        }
    }

    /// Give the surface the store (outbox redelivery of refused chunks).
    pub fn set_store(&self, store: Arc<Store>) {
        *self.inner.store.lock().unwrap_or_else(|e| e.into_inner()) = Some(store);
    }

    /// The shared state the channel's sender task runs on.
    pub(in crate::whatsapp) fn shared(&self) -> Arc<Inner> {
        Arc::clone(&self.inner)
    }

    pub(crate) fn client(&self) -> &WacliClient {
        &self.inner.client
    }

    /// The self-chat to write to (`None`: the channel is down, nothing is
    /// sent).
    /// Whether the self-chat is known (a sender task may deliver).
    pub(crate) fn is_linked(&self) -> bool {
        self.inner
            .jid
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    pub(crate) fn set_linked(&self, jid: Option<&str>) {
        *self.inner.jid.lock().unwrap_or_else(|e| e.into_inner()) = jid.map(str::to_string);
    }

    /// Take the outbound queue (once): the channel's sender task drains it.
    pub(in crate::whatsapp) fn take_receiver(&self) -> Option<mpsc::UnboundedReceiver<Outbound>> {
        self.inner
            .rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Queue a text for the self-chat (command replies, redeliveries).
    pub(crate) fn enqueue_text(&self, text: &str) {
        let _ = self.inner.tx.send(Outbound::Text {
            text: text.to_string(),
            chunk: None,
        });
    }

    /// Queue one outbox row (a refused final chunk, redelivered).
    pub(crate) fn enqueue_chunk(&self, turn: &str, chunk_index: u32, text: &str) {
        let _ = self.inner.tx.send(Outbound::Text {
            text: text.to_string(),
            chunk: Some((turn.to_string(), chunk_index + 1)),
        });
    }

    /// The refused chunks of the operator's latest session, queued again
    /// oldest first. Returns how many.
    pub(crate) fn retry_failed(&self) -> usize {
        let store = self
            .inner
            .store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(store) = store else {
            return 0;
        };
        let rows = store
            .latest_session_for_user(ka_agent_core::OPERATOR_USER)
            .ok()
            .flatten()
            .map(|s| store.failed_chunks_for_session(&s.id).unwrap_or_default())
            .unwrap_or_default();
        for row in &rows {
            self.enqueue_chunk(row.turn.as_str(), row.chunk_index, &row.text);
        }
        rows.len()
    }

    /// Whether an envelope's source is meant for this surface: the
    /// self-chat, the operator's local surfaces (terminal, CLI, cron, the
    /// briefing) — never another channel's sender, whose own channel
    /// answers it.
    fn wants(source: Option<&str>) -> bool {
        match source {
            None => true,
            Some(s) => s.starts_with("whatsapp:") || !is_channel_sender(s),
        }
    }
}

/// `telegram:<id>`, `matrix:<id>`, `slack:<id>`, `discord:<id>`,
/// `web:<user>`: a sender another surface owns.
fn is_channel_sender(source: &str) -> bool {
    ["telegram:", "matrix:", "slack:", "discord:", "web:"]
        .iter()
        .any(|p| source.starts_with(p))
}

impl Inner {
    /// The send starts now: the row says in flight, so a crash mid-send
    /// leaves a row the next start settles `unconfirmed` and never
    /// re-sends.
    fn mark_in_flight(&self, turn: &str, chunk_index: u32) {
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(store) = store else {
            return;
        };
        let turn = ka_agent_core::TurnId(turn.to_string());
        if let Err(e) = store.mark_in_flight(&turn, chunk_index) {
            eprintln!("whatsapp: outbox chunk {turn}/{}: {e}", chunk_index + 1);
        }
    }

    fn mark(&self, turn: &str, chunk_index: u32, sent: bool) {
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(store) = store else {
            return;
        };
        let turn = ka_agent_core::TurnId(turn.to_string());
        let res = if sent {
            store.mark_sent(&turn, chunk_index, 0)
        } else {
            store.mark_chunk_failed(&turn, chunk_index)
        };
        if let Err(e) = res {
            eprintln!("whatsapp: outbox chunk {turn}/{}: {e}", chunk_index + 1);
        }
    }

    /// Deliver one queued item; `Err` names the failure (never the text).
    async fn deliver(&self, item: Outbound) -> Result<(), String> {
        let jid = self.jid.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let (chunk, result) = match item {
            Outbound::Text { text, chunk } => {
                if let Some((turn, index)) = &chunk {
                    self.mark_in_flight(turn, index.saturating_sub(1));
                }
                let mut result = Ok(());
                for part in chunk_text(&text, REPLY_CHUNK) {
                    result = match self
                        .client
                        .send_text(jid.as_deref().unwrap_or(""), &part)
                        .await
                    {
                        Ok(id) => {
                            self.ingress.note_sent(&id);
                            Ok(())
                        }
                        Err(e) => Err(e),
                    };
                    if result.is_err() {
                        break;
                    }
                }
                (chunk, result)
            }
            Outbound::File {
                path,
                name,
                caption,
            } => {
                let as_ = media_as(&name);
                let result = match &jid {
                    Some(jid) => self
                        .client
                        .send_file(jid, &path, &name, &caption, as_)
                        .await
                        .map(|id| self.ingress.note_sent(&id)),
                    None => Err("not linked".into()),
                };
                (None, result.map(|_| ()))
            }
        };
        if let Some((turn, index)) = chunk {
            self.mark(&turn, index.saturating_sub(1), result.is_ok());
        }
        result
    }
}

/// The wacli bubble for a file: images inline, audio as a voice-style
/// bubble, everything else a document.
fn media_as(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" => "image",
        "mp3" | "m4a" | "ogg" | "opus" | "wav" | "aac" => "audio",
        _ => "document",
    }
}

impl Surface for WhatsappSurface {
    fn emit(&self, env: &Envelope) {
        // Not linked (channel down, logged out): nothing can be sent, so
        // nothing is queued either.
        if !self.is_linked() || !Self::wants(env.source.as_deref()) {
            return;
        }
        let inner = &self.inner;
        let text = |t: String| {
            let _ = inner.tx.send(Outbound::Text {
                text: t,
                chunk: None,
            });
        };
        match &env.ev {
            AgentEvent::TurnStarted { .. } | AgentEvent::Delta { .. } => {}
            // In-turn progress is never sent (the journal keeps it).
            AgentEvent::Note { .. } => {}
            AgentEvent::Notice { text: t } => text(t.clone()),
            AgentEvent::Approval {
                id,
                question,
                expires_at_ms,
                ..
            } => {
                let left = (expires_at_ms - ka_agent_core::now_ms()).max(0);
                text(format!(
                    "approval {} — {question}\n\nexpires in {}\n/y {} to allow · /n {} to deny",
                    ka_agent_core::ids::short_id(id),
                    commands::fmt_interval(left),
                    ka_agent_core::ids::short_id(id),
                    ka_agent_core::ids::short_id(id),
                ));
            }
            AgentEvent::ApprovalSettled { id, status } => text(format!(
                "approval {} → {status}",
                ka_agent_core::ids::short_id(id)
            )),
            AgentEvent::FinalChunk {
                index,
                turn,
                text: t,
                ..
            } => {
                let _ = inner.tx.send(Outbound::Text {
                    text: t.clone(),
                    chunk: Some((turn.clone(), *index)),
                });
            }
            AgentEvent::Error {
                class,
                message,
                retryable,
            } => {
                let card = crate::errfmt::friendly_error(class, message);
                let mut t = card
                    .plain()
                    .replace("tap ↻ Retry in a minute", "/retry re-sends it in a minute")
                    .replace(
                        "↻ Retry once you're back online",
                        "/retry re-sends it once you're back online",
                    );
                if ka_agent_core::retry::retry_offered(class, *retryable) {
                    t.push_str("\n/retry re-sends it");
                }
                text(t);
            }
            AgentEvent::File {
                path,
                name,
                caption,
            } => {
                let _ = inner.tx.send(Outbound::File {
                    path: PathBuf::from(path),
                    name: name.clone(),
                    caption: caption.clone(),
                });
            }
            AgentEvent::MemoryProposal { id, text: t } => text(format!(
                "💡 remember this? {t}\n   /memory accept {short} · /memory reject {short}",
                short = ka_agent_core::ids::short_id(id)
            )),
            AgentEvent::Reminder { text: t, .. } => text(format!("⏰ {t}")),
            // Reasoning, tool structure, plans and cost live in the
            // journal and `/status`.
            AgentEvent::Thought { .. }
            | AgentEvent::ToolStarted { .. }
            | AgentEvent::ToolFinished { .. }
            | AgentEvent::Plan { .. }
            | AgentEvent::Context { .. }
            | AgentEvent::Compacting { .. }
            | AgentEvent::Inbound { .. }
            | AgentEvent::TurnFinished { .. }
            | AgentEvent::Session { .. }
            | AgentEvent::CronFinished { .. }
            | AgentEvent::Queue { .. }
            | AgentEvent::Settings { .. }
            | AgentEvent::SkillProposal { .. } => {}
            // Per-connection events never reach a broadcast surface.
            AgentEvent::Hello { .. } | AgentEvent::Reply { .. } => {}
        }
    }
}

/// The sender task: one send at a time, in order, until `shutdown`.
/// A queue item whose outbox row cannot be delivered is marked `failed`
/// for the channel's retry pass; a notice is logged and dropped.
pub(in crate::whatsapp) async fn sender_loop(
    inner: Arc<Inner>,
    mut rx: mpsc::UnboundedReceiver<Outbound>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        let item = tokio::select! {
            _ = shutdown.changed() => break,
            item = rx.recv() => match item {
                Some(item) => item,
                None => break,
            },
        };
        if let Err(e) = inner.deliver(item).await {
            eprintln!("whatsapp: send failed: {e}");
        }
        // wacli warns on sends closer than 5 s; a long answer is a few
        // children back to back, which is the pace it asks for.
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(SEND_GAP) => {}
        }
    }
}

/// The pause between two sends (wacli's rapid-send window is 5 s).
const SEND_GAP: Duration = Duration::from_millis(1200);

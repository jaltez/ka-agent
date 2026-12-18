//! The WhatsApp channel over the `wacli` CLI (docs/contract/whatsapp.md):
//! the daemon runs one `wacli sync --follow` child per install — a linked
//! WhatsApp Web device, i.e. the operator's OWN account — and receives the
//! self-chat ("message yourself") through a loopback webhook. The
//! assistant answers only there: every other chat is the operator's human
//! correspondence and is never answered, never logged, never transcribed.
//!
//! - `client`: the CLI as typed calls, plus the webhook signature.
//! - `surface`: outbound (settled answers, notices, cards, files), one
//!   `wacli send` child per message, no streaming drafts.
//! - `channel`: the supervised sync child, the health state and the
//!   inbound turn path.
//!
//! [`WacliIngress`] is the webhook's front door: the web server hands it
//! every `POST /api/whatsapp/wacli` body, it verifies the HMAC and drops
//! everything that is not a fresh self-chat message.

pub(crate) mod channel;
pub(crate) mod client;
pub(crate) mod surface;

pub use channel::WhatsappChannel;
pub use client::{AuthStatus, INSTALL_URL, WacliClient, parse_auth_status, sign};
pub use surface::WhatsappSurface;

use ka_agent_core::DaemonConfig;
use serde::Deserialize;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// The loopback route wacli posts messages to (`ka-agent-web`).
pub const WEBHOOK_PATH: &str = "/api/whatsapp/wacli";

/// Channel health (`status`, `doctor`) when the store holds no session.
pub const NOT_LINKED: &str = "not linked: run ka-agent pair whatsapp";
/// Channel health after `wacli sync` reported `logged_out`.
pub const LOGGED_OUT: &str = "logged out: run ka-agent pair whatsapp";

/// Sent to the self-chat right after `ka-agent pair whatsapp` links.
pub const GREETING: &str =
    "✓ Ka Agent is linked to this chat. Message yourself here and I answer — try: what can you do?";

/// Meta key holding the running sync child's pid (doctor reads it).
pub(crate) const SYNC_PID_KEY: &str = "whatsapp.sync_pid";

/// wacli's store directory for this install: `whatsapp.store`, else
/// `<data>/whatsapp`.
pub fn store_dir(cfg: &DaemonConfig, data_root: &Path) -> PathBuf {
    cfg.whatsapp
        .store
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| data_root.join("whatsapp"))
}

/// Everything the channel and its surface need.
pub struct WhatsappConfig {
    pub binary: String,
    pub store: PathBuf,
    pub download_media: bool,
    /// `http://127.0.0.1:<port>/api/whatsapp/wacli`; `None` when the web
    /// panel is off (the channel then stays down and says so).
    pub webhook_url: Option<String>,
    pub secrets_dir: PathBuf,
}

impl WhatsappConfig {
    /// Resolve from the config; `web_port` is the port the daemon's web
    /// server listens on (`None` = no web server).
    pub fn from_config(
        cfg: &DaemonConfig,
        data_root: &Path,
        web_port: Option<u16>,
        web_bind: &str,
    ) -> Self {
        Self {
            binary: cfg.whatsapp.binary.clone(),
            store: store_dir(cfg, data_root),
            download_media: cfg.whatsapp.download_media,
            webhook_url: web_port
                .map(|port| format!("{}/api/whatsapp/wacli", loopback_base(web_bind, port))),
            secrets_dir: data_root.join("secrets"),
        }
    }
}

/// The base URL of the daemon's own web server as wacli dials it: the
/// loopback literal the panel binds, else `127.0.0.1` (a wildcard or
/// non-loopback bind is reached through the local side).
pub fn loopback_base(web_bind: &str, port: u16) -> String {
    let host = match web_bind.trim() {
        "" | "0.0.0.0" | "::" => "127.0.0.1".to_string(),
        b if b.contains(':') => format!("[{b}]"),
        b => b.to_string(),
    };
    format!("http://{host}:{port}")
}

/// One inbound self-chat message, past every gate.
#[derive(Debug, Clone)]
pub struct InboundMessage {
    pub id: String,
    pub text: String,
    pub from_me: bool,
    pub media: Option<InboundMedia>,
    /// When wacli stamped the message (ms since epoch; `None` when the
    /// timestamp did not parse).
    pub at_ms: Option<i64>,
}

/// A message's media metadata: the webhook carries these and never the
/// bytes (`docs/sync.md`, "Webhook payloads").
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct InboundMedia {
    #[serde(rename = "Type", default)]
    pub kind: String,
    #[serde(default)]
    pub caption: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub file_length: u64,
}

/// What the webhook route did with one POST.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// A fresh self-chat message, handed to the channel.
    Accepted,
    /// The channel is not running (no secret, no linked JID yet).
    NotReady,
    /// Missing or wrong `X-Wacli-Signature`.
    Unauthorized,
    /// A message id seen before, or one of the daemon's own sends echoed
    /// back.
    Duplicate,
    /// Another chat, another event kind, a stale message or an unreadable
    /// body: ignored without being read further.
    Dropped,
}

/// The webhook's state while the channel is up.
struct Ready {
    secret: String,
    linked_jid: String,
    tx: mpsc::UnboundedSender<InboundMessage>,
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
    /// Message ids `send` returned, newest last: the sync echoes them.
    sent: VecDeque<String>,
    /// Messages wacli stamped before this are history (the offline
    /// backlog replayed at connect), not turns.
    not_before_ms: i64,
}

const SEEN_CAP: usize = 4096;
const SENT_CAP: usize = 1024;

/// The loopback webhook's front door, shared by the web server and the
/// channel. Empty until the channel opens it.
#[derive(Default)]
pub struct WacliIngress {
    ready: Mutex<Option<Ready>>,
}

impl WacliIngress {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Start accepting for `linked_jid`, signing with `secret`, handing
    /// messages to `tx`. Messages stamped before `not_before_ms` are
    /// history, not turns.
    pub fn open(
        &self,
        secret: &str,
        linked_jid: &str,
        tx: mpsc::UnboundedSender<InboundMessage>,
        not_before_ms: i64,
    ) {
        *self.ready.lock().unwrap_or_else(|e| e.into_inner()) = Some(Ready {
            secret: secret.to_string(),
            linked_jid: linked_jid.to_string(),
            tx,
            seen: HashSet::new(),
            seen_order: VecDeque::new(),
            sent: VecDeque::new(),
            not_before_ms,
        });
    }

    /// Stop accepting: the channel went down.
    pub fn close(&self) {
        self.ready.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// A message id `send` returned: its echo through the sync is not a
    /// turn.
    pub(crate) fn note_sent(&self, id: &str) {
        if id.is_empty() {
            return;
        }
        if let Some(r) = self
            .ready
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            r.sent.push_back(id.to_string());
            while r.sent.len() > SENT_CAP {
                r.sent.pop_front();
            }
        }
    }

    /// Gate one webhook POST. Order matters for privacy: the signature,
    /// then `Chat` alone, then everything else.
    pub fn accept(&self, body: &[u8], header: Option<&str>) -> Verdict {
        let mut guard = self.ready.lock().unwrap_or_else(|e| e.into_inner());
        let Some(r) = guard.as_mut() else {
            return Verdict::NotReady;
        };
        if !client::signature_ok(&r.secret, body, header) {
            return Verdict::Unauthorized;
        }
        // `Chat` first: any other chat is dropped before another field
        // is deserialized.
        #[derive(Deserialize)]
        struct ChatOnly {
            #[serde(rename = "Chat")]
            chat: String,
        }
        let Ok(chat) = serde_json::from_slice::<ChatOnly>(body) else {
            return Verdict::Dropped;
        };
        if !client::same_account(&chat.chat, &r.linked_jid) {
            return Verdict::Dropped;
        }
        #[derive(Deserialize)]
        struct Wire {
            #[serde(rename = "ID")]
            id: String,
            #[serde(default, rename = "FromMe")]
            from_me: bool,
            #[serde(default, rename = "Text")]
            text: String,
            #[serde(default, rename = "Media")]
            media: Option<InboundMedia>,
            /// Receipt and chat-presence payloads carry this; a message
            /// payload omits it.
            #[serde(default, rename = "EventType")]
            event_type: Option<String>,
            #[serde(default, rename = "Timestamp")]
            timestamp: String,
        }
        let Ok(msg) = serde_json::from_slice::<Wire>(body) else {
            return Verdict::Dropped;
        };
        if msg.event_type.as_deref().is_some_and(|t| t != "message") {
            return Verdict::Dropped;
        }
        if msg.id.is_empty() || r.sent.iter().any(|s| s == &msg.id) {
            return Verdict::Duplicate;
        }
        if r.seen.contains(&msg.id) {
            return Verdict::Duplicate;
        }
        let at_ms = msg
            .timestamp
            .trim()
            .parse::<jiff::Timestamp>()
            .ok()
            .map(|t| t.as_millisecond());
        if at_ms.is_some_and(|at| at < r.not_before_ms) {
            return Verdict::Dropped;
        }
        r.seen.insert(msg.id.clone());
        r.seen_order.push_back(msg.id.clone());
        while r.seen.len() > SEEN_CAP {
            if let Some(old) = r.seen_order.pop_front() {
                r.seen.remove(&old);
            }
        }
        let _ = r.tx.send(InboundMessage {
            id: msg.id,
            text: msg.text,
            from_me: msg.from_me,
            media: msg.media,
            at_ms,
        });
        Verdict::Accepted
    }
}

/// Whether the wacli binary is on PATH (the setup wizard offers WhatsApp
/// only then).
pub fn binary_on_path(binary: &str) -> bool {
    if binary.contains('/') {
        return Path::new(binary).is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(binary).is_file()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn base() -> String {
        loopback_base("127.0.0.1", 8480)
    }

    #[test]
    fn loopback_base_covers_the_bind_shapes() {
        assert_eq!(base(), "http://127.0.0.1:8480");
        assert_eq!(loopback_base("0.0.0.0", 1), "http://127.0.0.1:1");
        assert_eq!(loopback_base("::1", 8480), "http://[::1]:8480");
        assert_eq!(loopback_base("192.168.1.5", 80), "http://192.168.1.5:80");
    }

    #[test]
    fn store_dir_defaults_under_the_data_root() {
        let mut cfg = DaemonConfig::default();
        assert_eq!(
            store_dir(&cfg, Path::new("/d")),
            PathBuf::from("/d/whatsapp")
        );
        cfg.whatsapp.store = Some(" /x/wa ".into());
        assert_eq!(store_dir(&cfg, Path::new("/d")), PathBuf::from("/x/wa"));
    }
}

// TelegramSurface: the outbound Surface impl (drafts, progress, cards). Split from telegram.rs (moves only).
//
// Every live turn is kept per chat. Several linked senders (and the
// operator's own terminal and scheduled jobs) run turns at the same time;
// a single "the turn" would stream one person's answer into another
// person's chat, so a draft, a typing indicator, a progress message and a
// start time belong to the chat the turn came from.

use super::*;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use ka_agent_core::ApprovalStatus;
use ka_agent_runtime::Envelope;
use ka_agent_runtime::event::AgentEvent;
use ka_agent_runtime::surface::Surface;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::Notify;

use crate::voice;
// ---------------------------------------------------------------------------
// Surface (outbound, throttled)
// ---------------------------------------------------------------------------

/// The daemon constructs the surface before the runtime exists, then the
/// poller picks the same state up by token (see `take_surface_state`), so
/// callbacks can resolve the cards the runtime rendered.
fn surfaces() -> &'static Mutex<HashMap<String, Arc<SurfaceInner>>> {
    static REGISTRY: LazyLock<Mutex<HashMap<String, Arc<SurfaceInner>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    &REGISTRY
}

pub(super) fn take_surface_state(client: TelegramClient, token: &str) -> Arc<SurfaceInner> {
    let mut map = surfaces().lock().unwrap_or_else(|e| e.into_inner());
    map.remove(token)
        .unwrap_or_else(|| Arc::new(SurfaceInner::new(client)))
}

/// The in-turn progress message: none yet, being sent, or on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Progress {
    #[default]
    None,
    Sending,
    Shown(i64),
}

/// Whether a source names a channel sender (`telegram:123`, `web:ana`,
/// `matrix:@a:host`, …) rather than a local surface or a schedule
/// (`console`, `cli`, `cron`, `briefing`, `plan:<id>`, `retry`).
fn is_sender_source(source: &str) -> bool {
    ["telegram:", "matrix:", "slack:", "discord:", "web:"]
        .iter()
        .any(|prefix| source.starts_with(prefix))
}

pub(super) struct SurfaceInner {
    pub(super) client: TelegramClient,
    /// The last adopted chat — the fallback for local sources when no
    /// administrator's chat is known yet.
    chat_id: AtomicI64,
    /// The chat a linked sender writes from, keyed by source
    /// (`telegram:<uid>`): with several identities on one bot, replies go
    /// back to whoever asked, never to whoever wrote last.
    chats: Mutex<HashMap<String, i64>>,
    /// One live turn per chat: its draft, typing indicator, progress
    /// message and start time.
    turns: Mutex<HashMap<i64, ChatTurn>>,
    /// short approval id → the card as posted.
    pub(super) cards: Mutex<HashMap<String, Card>>,
    /// Channel sources known to belong to an administrator.
    admin_sources: Mutex<HashSet<String>>,
    last_send_ms: AsyncMutex<i64>,
    /// Stream replies with `sendMessageDraft`; cleared for good the first
    /// time the API refuses a draft (older Bot API servers).
    drafts: AtomicBool,
    /// Set after a 429: no draft request before this instant (`retry_after`).
    draft_blocked_until_ms: AtomicI64,
    /// One draft request at a time: a slow one is never overtaken by an
    /// older snapshot.
    draft_in_flight: AtomicBool,
    /// The messages this surface may clean up later (`/cleanup`, or any
    /// successful turn): bot-sent error cards and notices, newest last.
    pub(super) tracked: Mutex<VecDeque<TrackedMsg>>,
    /// The daemon's store for outbox requeue of undeliverable final
    /// chunks; `None` in tests.
    pub(super) store: Option<Arc<ka_agent_store::Store>>,
    /// Voice out is wired for this surface (`set_voice_out`): settled
    /// answers are then spoken while `voice::Out::global()` is on.
    voice_out: AtomicBool,
    /// Voice out: the first chunk of a settling answer on hold for
    /// [`voice::CHUNK_HOLD`] (the runtime may still emit the next one, and
    /// only a one-chunk answer is spoken) — turn id → its text.
    voice_held: Mutex<HashMap<String, String>>,
    /// The turns whose last final chunk left a code block open (the runtime
    /// splits an answer at paragraph boundaries, which can fall inside
    /// one): their next chunk starts inside it and opens it again.
    open_fences: Mutex<HashSet<String>>,
    /// The turns whose final chunks are going out: the next chunk's index.
    /// Every chunk is sent from its own task and tasks race; a chunk waits
    /// for the ones before it, so an answer arrives in its order.
    next_chunk: Mutex<HashMap<String, u32>>,
    chunk_gone: Notify,
    /// A reply could not be spoken this run and the Notice went out: the
    /// next failures are silent until a reply is spoken again.
    voice_noted: AtomicBool,
}

/// A pending approval's card in one chat.
pub(super) struct Card {
    pub(super) full: String,
    /// The chat the card sits in (several senders may have asks at once).
    pub(super) chat: i64,
    pub(super) first_line: String,
    /// The card's message, `None` until the Bot API answers the post. The
    /// phone shows the card the moment the server has it — a decision can
    /// arrive before that answer does — so a settle that comes first waits
    /// in `settle`, and the post applies it.
    pub(super) message_id: Option<i64>,
    /// The decision that reached the card while its post was in flight.
    pub(super) settle: Option<ApprovalStatus>,
}

/// What the store keeps of a pending approval's card (`meta`, under
/// [`card_key`]). It is written before the card's post leaves, with no
/// message yet: a restart loses the in-memory map, and a daemon that died
/// before the Bot API answered the post never learns the message — either
/// way the settle still reaches the chat.
#[derive(Serialize, Deserialize)]
struct KeptCard {
    chat: i64,
    /// `None` until the Bot API answers the post.
    message_id: Option<i64>,
    first_line: String,
}

/// The `meta` key holding approval `id`'s card.
fn card_key(id: &str) -> String {
    format!("telegram.approval_card.{id}")
}

/// Why a sent message is tracked for later cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TrackedKind {
    Error,
    Notice,
}

/// One bot-sent message worth deleting later. In-memory only: a restart
/// loses the ids (acceptable — Telegram's delete window is 48 h, and
/// `/cleanup` simply finds nothing).
pub(super) struct TrackedMsg {
    /// The chat the message sits in.
    pub(super) chat: i64,
    pub(super) message_id: i64,
    pub(super) at_ms: i64,
    pub(super) kind: TrackedKind,
}

/// The tracked-message ring cap: old entries drop off the front.
const TRACKED_MAX: usize = 200;

/// How one outbound send ended, for the outbox row behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SendEnd {
    /// The API took the message.
    Sent(i64),
    /// The API answered with an error and refused the send, or the request
    /// never reached it: the row may go out again.
    Refused,
    /// No answer came after the request went out: the server may have
    /// applied it, so the row is never re-sent (a duplicate is worse than
    /// the possible loss).
    Unconfirmed,
}

impl SendEnd {
    /// Classify a failed send: only a transport failure after the request
    /// left the client is ambiguous; an API refusal or a pre-send failure
    /// is retryable.
    pub(super) fn from_error(e: &ChannelError) -> Self {
        if e.may_have_posted() {
            Self::Unconfirmed
        } else {
            Self::Refused
        }
    }
}

/// The outbox row behind one delivered chunk: its turn and its 0-based
/// chunk index. The row's status is this channel's to write (SEED §3.7):
/// the runtime's handoff leaves it `queued`, and from the moment the
/// channel takes the chunk until the API answers, nothing else may call
/// it delivered. Without the store (tests; a private session, which
/// writes no rows) every operation is a no-op.
pub(super) struct ChunkRow<'a> {
    store: Option<&'a ka_agent_store::Store>,
    turn: ka_agent_core::TurnId,
    index: u32,
}

impl<'a> ChunkRow<'a> {
    pub(super) fn new(store: Option<&'a ka_agent_store::Store>, turn: &str, index: u32) -> Self {
        Self {
            store,
            turn: ka_agent_core::TurnId(turn.to_string()),
            index,
        }
    }

    /// The send starts now: the row says in flight — a crash mid-send
    /// leaves a row the next start settles `unconfirmed` and never
    /// re-sends (the server may have posted it).
    pub(super) fn in_flight(&self) {
        self.write(|store| store.mark_in_flight(&self.turn, self.index));
    }

    /// The send is over. `Sent`: the API took the message, the row is
    /// `sent` with its id. `Refused` (or never attempted): the row is
    /// `failed`, for the channel's retry pass within a poll cycle and the
    /// startup drain after a restart. `Unconfirmed`: no answer came — the
    /// row is `unconfirmed`, never re-sent, and named in the journal.
    pub(super) fn settle(&self, end: SendEnd) {
        match end {
            SendEnd::Sent(message_id) => {
                self.write(|store| store.mark_sent(&self.turn, self.index, message_id))
            }
            SendEnd::Refused => self.write(|store| store.mark_chunk_failed(&self.turn, self.index)),
            SendEnd::Unconfirmed => {
                eprintln!(
                    "telegram: outbox chunk {}/{} unconfirmed — its send got no answer and is not re-sent (see /status)",
                    self.turn,
                    self.index + 1
                );
                self.write(|store| store.mark_chunk_unconfirmed(&self.turn, self.index))
            }
        }
    }

    fn write(&self, op: impl FnOnce(&ka_agent_store::Store) -> ka_agent_store::Result<()>) {
        let Some(store) = self.store else {
            return;
        };
        if let Err(e) = op(store) {
            eprintln!(
                "telegram: outbox chunk {}/{}: {e}",
                self.turn,
                self.index + 1
            );
        }
    }
}

/// The reply being streamed in one chat's live turn.
#[derive(Default)]
struct Draft {
    /// Non-zero while the turn has a draft; scheduled turns (cron, the
    /// briefing) keep it at zero and never open one.
    id: i64,
    /// Streamed answer text; once any arrived it is what the draft shows.
    text: String,
    /// Newest tool activity (`⋯ label`) while no answer text has streamed.
    activity: Option<String>,
    pushed_len: usize,
    pushed_activity: Option<String>,
    pushed_ms: i64,
}

/// One chat's live turn.
struct ChatTurn {
    draft: Draft,
    /// The `typing…` loop; stopped at the turn's end, and on its own
    /// after this long in case that end never comes.
    typing: Option<tokio::task::JoinHandle<()>>,
    progress: Progress,
    last_progress_edit_ms: i64,
    pending_notes: Vec<String>,
    /// Wall clock of the turn's start — the auto-clean boundary (tracked
    /// messages older than it go when the turn succeeds).
    started_ms: i64,
}

/// Throttle for `sendMessageDraft`: at most one per second, and only when
/// the text grew enough to be worth a request.
const DRAFT_MIN_INTERVAL_MS: i64 = 1000;
const DRAFT_MIN_GROWTH: usize = 40;

/// How long one turn's `typing…` loop runs at most.
const TYPING_MAX: Duration = Duration::from_secs(20 * 60);

/// The text one `sendMessageDraft` carries, plus the length the throttle
/// compares: plain text, at most `MAX_MESSAGE_CHARS - 1` characters (the
/// Bot API cap is 4096, drafts stay one under it).
fn draft_text(full: &str) -> (String, usize) {
    let text: String = full.chars().take(MAX_MESSAGE_CHARS - 1).collect();
    let len = text.chars().count();
    (text, len)
}

/// Telegram caps an uploaded photo at 10 MB; bigger images go as documents.
const PHOTO_MAX_BYTES: usize = 10 * 1024 * 1024;

/// Telegram caps an uploaded video/animation at 50 MB; bigger ones go as
/// documents (the tool cap is 50 MB too).
const VIDEO_MAX_BYTES: usize = 50 * 1024 * 1024;

/// What a progress note does to the chat's progress message.
enum NoteAction {
    Send,
    Edit(i64),
    Nothing,
}

impl SurfaceInner {
    fn new(client: TelegramClient) -> Self {
        Self {
            client,
            chat_id: AtomicI64::new(0),
            chats: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
            cards: Mutex::new(HashMap::new()),
            admin_sources: Mutex::new(HashSet::new()),
            last_send_ms: AsyncMutex::new(0),
            drafts: AtomicBool::new(true),
            draft_blocked_until_ms: AtomicI64::new(0),
            draft_in_flight: AtomicBool::new(false),
            tracked: Mutex::new(VecDeque::new()),
            store: None,
            voice_out: AtomicBool::new(false),
            voice_held: Mutex::new(HashMap::new()),
            open_fences: Mutex::new(HashSet::new()),
            next_chunk: Mutex::new(HashMap::new()),
            chunk_gone: Notify::new(),
            voice_noted: AtomicBool::new(false),
        }
    }

    /// Run `send` for final chunk `index` of `turn` once the chunks before
    /// it have gone out, and let the next one go. The runtime numbers an
    /// answer's chunks from 1.
    async fn in_chunk_order(
        &self,
        turn: &str,
        index: u32,
        last: bool,
        send: impl Future<Output = ()>,
    ) {
        loop {
            let gone = self.chunk_gone.notified();
            tokio::pin!(gone);
            gone.as_mut().enable();
            let mine = {
                let mut next = self.next_chunk.lock().unwrap_or_else(|e| e.into_inner());
                *next.entry(turn.to_string()).or_insert(1) == index
            };
            if mine {
                send.await;
                {
                    let mut next = self.next_chunk.lock().unwrap_or_else(|e| e.into_inner());
                    if last {
                        next.remove(turn);
                    } else if let Some(next) = next.get_mut(turn) {
                        *next = index + 1;
                    }
                }
                self.chunk_gone.notify_waiters();
                return;
            }
            gone.await;
        }
    }

    /// `text` is a final chunk of `turn`, as the runtime split it. Whether
    /// the chunk before left a code block open is remembered per turn, so
    /// this one opens it again when it starts inside — and whether this one
    /// leaves one open is kept for the next. Called where the chunks arrive
    /// in their order, never inside their tasks.
    fn fence_across(&self, turn: &str, text: &str, last: bool) -> String {
        let mut open = self.open_fences.lock().unwrap_or_else(|e| e.into_inner());
        let (sent, left_open) = balance_fences(text, open.contains(turn));
        if left_open && !last {
            open.insert(turn.to_string());
        } else {
            open.remove(turn);
        }
        sent
    }

    /// The last adopted chat (today's behavior for inbound-triggered
    /// replies, which name their own chat).
    pub(super) fn chat(&self) -> Option<i64> {
        match self.chat_id.load(Ordering::Acquire) {
            0 => None,
            id => Some(id),
        }
    }

    /// Remember the operator's chat (the last private chat of a linked
    /// user wins); `true` when it changed.
    pub(super) fn set_chat(&self, chat_id: i64) -> bool {
        chat_id != 0 && self.chat_id.swap(chat_id, Ordering::AcqRel) != chat_id
    }

    /// Adopt one sender's chat: remembered per source, and as the last
    /// chat for sources that carry no identity (local turns, reminders).
    pub(super) fn set_chat_for(&self, source: &str, chat_id: i64) -> bool {
        if chat_id == 0 {
            return false;
        }
        self.chats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(source.to_string(), chat_id);
        // Who is an administrator may have changed with the new identity.
        self.admin_sources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.set_chat(chat_id)
    }

    /// Whether a channel source belongs to an administrator: an admin's
    /// events reach the operator's chat even when another surface started
    /// them. Answered once per source until the next adoption.
    fn is_admin_source(&self, source: &str) -> bool {
        if self
            .admin_sources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(source)
        {
            return true;
        }
        let Some((channel, address)) = source.split_once(':') else {
            return false;
        };
        let admin = self.store.as_ref().is_some_and(|store| {
            store
                .identity_role(channel, address)
                .ok()
                .flatten()
                .is_some_and(|role| role == ka_agent_core::ADMIN_ROLE)
        });
        if admin {
            self.admin_sources
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(source.to_string());
        }
        admin
    }

    /// The admin's chat: every linked identity with role `admin` whose
    /// chat is known, else the last adopted chat. Used for admin-only
    /// events (approval cards, memory proposals) even during a subject's
    /// turn.
    pub(super) fn admin_chat(&self) -> Option<i64> {
        let chats = self.chats.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(store) = &self.store {
            for identity in store.list_identities().unwrap_or_default() {
                if identity.role == ka_agent_core::ADMIN_ROLE && identity.channel == "telegram" {
                    let source = format!("telegram:{}", identity.address);
                    if let Some(chat) = chats.get(&source) {
                        return Some(*chat);
                    }
                }
            }
        }
        // No admin chat is known. Fail closed: the last chat may belong to
        // a subject, and an admin-only card must never land there.
        let last = self.chat()?;
        if let Some(store) = &self.store
            && let Some((source, _)) = chats.iter().find(|(_, chat)| **chat == last)
            && let Some((channel, address)) = source.split_once(':')
            && store
                .identity_role(channel, address)
                .ok()
                .flatten()
                .is_some_and(|role| role != ka_agent_core::ADMIN_ROLE)
        {
            return None;
        }
        Some(last)
    }

    /// Where one event goes: its source's chat when known. A sender the
    /// surface has not adopted yet, a sender from another channel, or an
    /// unlinked address gets nowhere — never another person's chat. Local
    /// sources (console, cli, cron, the briefing) and an administrator's
    /// own channel sources go to the admin's chat.
    fn dest(&self, env: &Envelope) -> Option<i64> {
        // Unstamped is local too (an old envelope, a bare test event).
        let source = env.source.as_deref().unwrap_or("");
        // Drop the map guard before `admin_chat` re-locks it: the
        // mutex is not reentrant.
        let known = self
            .chats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(source)
            .copied();
        if known.is_some() {
            return known;
        }
        if is_sender_source(source) && !self.is_admin_source(source) {
            return None;
        }
        self.admin_chat()
    }

    /// A turn started in `chat`: a fresh draft (none for a scheduled turn),
    /// a typing indicator, an empty note buffer.
    fn turn_started(self: &Arc<Self>, chat: i64, scheduled: bool, at_ms: i64) {
        let client = self.client.clone();
        let typing = tokio::spawn(async move {
            let until = tokio::time::Instant::now() + TYPING_MAX;
            while tokio::time::Instant::now() < until {
                let _ = client.send_chat_action(chat, "typing").await;
                tokio::time::sleep(TYPING_INTERVAL).await;
            }
        });
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = turns.get_mut(&chat).and_then(|t| t.typing.take()) {
            old.abort();
        }
        turns.insert(
            chat,
            ChatTurn {
                draft: Draft {
                    id: if scheduled {
                        0
                    } else {
                        (now_ms() & 0x7fff_ffff).max(1)
                    },
                    ..Draft::default()
                },
                typing: Some(typing),
                progress: Progress::None,
                last_progress_edit_ms: 0,
                pending_notes: Vec::new(),
                started_ms: at_ms,
            },
        );
    }

    /// In-turn progress: the first note sends `⏳ {note}`; later notes edit
    /// that message (last 3 shown) at most every 3 s. Notes outside a turn
    /// are dropped here.
    fn turn_note(self: &Arc<Self>, env: &Envelope, text: &str) {
        let Some(chat) = self.dest(env) else {
            return;
        };
        // The engine's retry note ends "(esc cancels)" — a local
        // keyboard hint with no meaning on the phone (there Esc does
        // nothing; /stop is the remote interrupt).
        let text = text.replace(" (esc cancels)", "");
        let now = now_ms();
        let shown = {
            let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            let Some(turn) = turns.get_mut(&chat) else {
                return;
            };
            turn.pending_notes.push(text.clone());
            let drop_n = turn.pending_notes.len().saturating_sub(3);
            turn.pending_notes.drain(..drop_n);
            let action = match turn.progress {
                Progress::None => {
                    turn.progress = Progress::Sending;
                    turn.last_progress_edit_ms = now;
                    NoteAction::Send
                }
                Progress::Sending => NoteAction::Nothing,
                Progress::Shown(id) => {
                    if now - turn.last_progress_edit_ms < NOTE_EDIT_INTERVAL_MS {
                        NoteAction::Nothing
                    } else {
                        turn.last_progress_edit_ms = now;
                        NoteAction::Edit(id)
                    }
                }
            };
            (turn.pending_notes.join("\n"), action)
        };
        match shown {
            (shown, NoteAction::Send) => {
                let inner = Arc::clone(self);
                let body = format!("⏳ {shown}");
                tokio::spawn(async move {
                    let sent = inner.client.send_message(chat, &body, None).await.ok();
                    let orphan = {
                        let mut turns = inner.turns.lock().unwrap_or_else(|e| e.into_inner());
                        let cell = turns.get_mut(&chat).map(|t| &mut t.progress);
                        match (sent, cell) {
                            (Some(id), Some(p)) if *p == Progress::Sending => {
                                *p = Progress::Shown(id);
                                None
                            }
                            (None, Some(p)) if *p == Progress::Sending => {
                                *p = Progress::None;
                                None
                            }
                            (sent, _) => sent,
                        }
                    };
                    if let Some(id) = orphan {
                        let _ = inner.client.delete_message(chat, id).await;
                    }
                });
            }
            (shown, NoteAction::Edit(message_id)) => {
                let client = self.client.clone();
                let body = format!("⏳ {shown}");
                tokio::spawn(async move {
                    let _ = client
                        .edit_message_text(chat, message_id, &body, None)
                        .await;
                });
            }
            (_, NoteAction::Nothing) => {}
        }
    }

    /// A notice the surface tracks for later cleanup, posted to the chat
    /// the event belongs to. The ring entry is stamped at EVENT time, not
    /// send completion — a card whose send is delayed (flood-control sleep)
    /// must still count as older than a turn that started after the
    /// event, or the auto-clean boundary would keep it forever.
    fn post_tracked(self: &Arc<Self>, env: &Envelope, kind: TrackedKind, text: String) {
        let Some(chat) = self.dest(env) else {
            return;
        };
        self.post_in(chat, kind, text, now_ms());
    }

    /// Post one tracked message to a chat already resolved.
    fn post_in(self: &Arc<Self>, chat: i64, kind: TrackedKind, text: String, at_ms: i64) {
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            if let SendEnd::Sent(message_id) = inner.send_rich(chat, &text).await {
                inner.track_at(chat, kind, message_id, at_ms);
            }
        });
    }

    /// One chunk of a settled answer (`AgentEvent::FinalChunk`). With voice
    /// out on, an answer that is this one chunk is spoken as a voice note
    /// instead ([`Self::speak`]); voice out off, a later chunk of a split
    /// answer, or any speech failure sends today's text message. Either
    /// way the chunk's outbox row is this task's to settle.
    fn final_chunk(
        self: &Arc<Self>,
        env: &Envelope,
        index: u32,
        turn: &str,
        text: &str,
        last: bool,
    ) {
        let chat = self.dest(env);
        let inner = Arc::clone(self);
        let turn = turn.to_string();
        let text = inner.fence_across(&turn, text, last);
        let voicing = self.voice_out.load(Ordering::Acquire) && voice::Out::global().is_on();
        // Both moves on the hold happen here, in `emit`'s order: chunk 1's
        // entry must be in the map before chunk 2's `emit` returns. Inside
        // the spawned task it was not, and on a loaded runner chunk 2's task
        // ran first — chunk 2 sent alone as text, then chunk 1 spoken after
        // the hold: a split answer turned into a voice note.
        let first = if voicing && voice::opens_answer(index) {
            inner
                .voice_held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(turn.clone(), text.clone());
            None
        } else if voicing && chat.is_some() {
            inner
                .voice_held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&turn)
        } else {
            // No chat known: the hold's own task still owns the entry.
            None
        };
        let gate = turn.clone();
        tokio::spawn(async move {
            // The chunks of one answer go out in their order, whatever
            // order their tasks run in.
            let body = Arc::clone(&inner);
            inner
                .in_chunk_order(&gate, index, last, async move {
                    // From here to the API's answer the row says
                    // undelivered — through the voice hold too: the next
                    // start's drain delivers whatever a crash leaves in
                    // flight.
                    let row = ChunkRow::new(body.store.as_deref(), &turn, index.saturating_sub(1));
                    row.in_flight();
                    if voicing {
                        if voice::opens_answer(index) {
                            tokio::time::sleep(voice::CHUNK_HOLD).await;
                            // A later chunk took it: that chunk's task sends it.
                            let alone = body
                                .voice_held
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&turn)
                                .is_some();
                            if !alone {
                                return;
                            }
                            if let Some(chat) = chat {
                                match body.speak(chat, &text).await {
                                    SendEnd::Sent(message_id) => {
                                        row.settle(SendEnd::Sent(message_id));
                                        return;
                                    }
                                    // The voice note may have been posted:
                                    // the text would duplicate it.
                                    SendEnd::Unconfirmed => {
                                        row.settle(SendEnd::Unconfirmed);
                                        return;
                                    }
                                    // refused or no speech: the text goes
                                    SendEnd::Refused => {}
                                }
                            }
                        } else if let Some(chat) = chat
                            && let Some(first) = first
                        {
                            // A split answer is text: the held first chunk
                            // goes out ahead of this one.
                            let held = ChunkRow::new(body.store.as_deref(), &turn, 0);
                            held.in_flight();
                            body.send_chunk(Some(chat), &held, &first).await;
                        }
                    }
                    body.send_chunk(chat, &row, &text).await;
                })
                .await;
        });
    }

    /// Today's delivery of one final chunk: the text message, then its
    /// outbox row settled by how the send went ([`ChunkRow::settle`]).
    /// No chat known yet is no attempt at all: the row stays retryable.
    async fn send_chunk(&self, chat: Option<i64>, row: &ChunkRow<'_>, text: &str) {
        let end = match chat {
            Some(chat) => self.send_rich(chat, text).await,
            None => SendEnd::Refused,
        };
        row.settle(end);
    }

    /// Speak `text` into `chat` as one voice note: the message id when it
    /// went out. A failure answers `None` — the text follows — after one
    /// Notice per daemon run names the reason ([`Self::voice_unavailable`]).
    async fn speak(self: &Arc<Self>, chat: i64, text: &str) -> SendEnd {
        let spoken = match voice::Out::global().speak(&voice::speech_text(text)).await {
            Ok(bytes) => {
                match self
                    .client
                    .send_media(
                        chat,
                        "sendVoice",
                        "voice",
                        voice::REPLY_FILE,
                        Some(voice::REPLY_MIME),
                        bytes,
                        "",
                    )
                    .await
                {
                    Ok(message_id) => SendEnd::Sent(message_id),
                    Err(e) => {
                        let end = SendEnd::from_error(&e);
                        self.voice_unavailable(chat, format!("sendVoice: {e}"));
                        end
                    }
                }
            }
            Err(reason) => {
                self.voice_unavailable(chat, reason);
                SendEnd::Refused
            }
        };
        if matches!(spoken, SendEnd::Sent(_)) {
            self.voice_noted.store(false, Ordering::Release);
        }
        spoken
    }

    /// A reply that could not be spoken: the first failure of a run posts
    /// one tracked Notice into `chat`, naming the reason; the rest of the
    /// run only logs, until a reply is spoken again.
    fn voice_unavailable(self: &Arc<Self>, chat: i64, reason: String) {
        eprintln!("telegram: voice out unavailable: {reason}; replying in text");
        if self.voice_noted.swap(true, Ordering::AcqRel) {
            return;
        }
        self.post_in(
            chat,
            TrackedKind::Notice,
            format!("voice out unavailable: {reason} — replying in text"),
            now_ms(),
        );
    }

    /// Record one bot-sent message for later cleanup (bounded ring),
    /// stamped at event time (see [`Self::post_tracked`]).
    pub(super) fn track_at(&self, chat: i64, kind: TrackedKind, message_id: i64, at_ms: i64) {
        let mut tracked = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
        tracked.push_back(TrackedMsg {
            chat,
            message_id,
            at_ms,
            kind,
        });
        while tracked.len() > TRACKED_MAX {
            tracked.pop_front();
        }
    }

    /// Delete every tracked message of one chat recorded before
    /// `boundary_ms` (the start of a turn that then succeeded),
    /// sequentially and best-effort: a refusal past Telegram's 48 h window
    /// is skipped.
    fn delete_tracked_before(&self, chat: i64, boundary_ms: i64) {
        let due: Vec<i64> = {
            let mut tracked = self.tracked.lock().unwrap_or_else(|e| e.into_inner());
            let all: Vec<TrackedMsg> = tracked.drain(..).collect();
            let (due, keep): (Vec<TrackedMsg>, Vec<TrackedMsg>) = all
                .into_iter()
                .partition(|m| m.chat == chat && m.at_ms < boundary_ms);
            tracked.extend(keep);
            due.into_iter().map(|m| m.message_id).collect()
        };
        if due.is_empty() {
            return;
        }
        let client = self.client.clone();
        tokio::spawn(async move {
            for message_id in due {
                let _ = client.delete_message(chat, message_id).await;
            }
        });
    }

    /// Send one message as rendered HTML to `chat`, keeping ≥1 s between
    /// sends, and return its message id (for later cleanup tracking).
    async fn send_rich(&self, chat: i64, text: &str) -> SendEnd {
        let html = ka_agent_core::markdown::render(text, ka_agent_core::markdown::Target::Telegram);
        self.send_card(chat, &html, text, None).await
    }

    /// One HTML-or-plain send to `chat` with ≥1 s spacing: HTML first,
    /// plain-text fallback when the HTML is over-length or Telegram refuses
    /// it (`can't parse entities`). The card form of [`Self::send_rich`] —
    /// error cards pass their own markup. The outcome says whether an
    /// error answer refused the send (retryable) or no answer came at all
    /// (the message may have been posted: never re-sent).
    async fn send_card(
        &self,
        chat: i64,
        html: &str,
        plain: &str,
        markup: Option<Value>,
    ) -> SendEnd {
        let mut last = self.last_send_ms.lock().await;
        let wait = SEND_SPACING_MS - (now_ms() - *last);
        if wait > 0 {
            tokio::time::sleep(Duration::from_millis(wait as u64)).await;
        }
        let mut sent = None;
        let mut fallback = true;
        let mut unconfirmed = false;
        if html.chars().count() <= MAX_MESSAGE_CHARS {
            match self
                .client
                .send_message_html(chat, html, markup.clone())
                .await
            {
                Ok(id) => {
                    fallback = false;
                    sent = Some(id);
                }
                // Only the markup's own refusal is about the markup; a 5xx
                // or a 429 the retry did not clear is named by its code.
                Err(e) if e.is_parse_refusal() => {
                    eprintln!("telegram: HTML refused ({}); sending plain text", e.coded());
                }
                Err(e @ ChannelError::Api { .. }) => {
                    eprintln!("telegram: send refused ({}); sending plain text", e.coded());
                }
                Err(e) => {
                    eprintln!("telegram: send: {e}");
                    fallback = false;
                    unconfirmed = e.may_have_posted();
                }
            }
        }
        if fallback {
            // Over-length plain text is split at paragraph boundaries
            // and sent piece by piece with the usual spacing; the card's
            // keyboard rides on the first piece.
            for (i, piece) in split_plain(plain).into_iter().enumerate() {
                if i > 0 {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                match self
                    .client
                    .send_message(chat, &piece, if i == 0 { markup.clone() } else { None })
                    .await
                {
                    Ok(id) => {
                        if sent.is_none() {
                            sent = Some(id);
                        }
                    }
                    Err(e) => {
                        eprintln!("telegram: send: {e}");
                        if e.may_have_posted() {
                            unconfirmed = true;
                        }
                    }
                }
            }
        }
        *last = now_ms();
        match sent {
            Some(id) => SendEnd::Sent(id),
            None if unconfirmed => SendEnd::Unconfirmed,
            None => SendEnd::Refused,
        }
    }

    /// Add streamed text to the chat's draft and push it when the throttle
    /// allows.
    fn push_delta(self: &Arc<Self>, env: &Envelope, delta: &str) {
        if !self.drafts.load(Ordering::Acquire) {
            return;
        }
        let Some(chat) = self.dest(env) else {
            return;
        };
        {
            let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            let Some(turn) = turns.get_mut(&chat) else {
                return;
            };
            if turn.draft.id == 0 {
                return; // no draft for this turn (none started, or scheduled)
            }
            turn.draft.text.push_str(delta);
        }
        self.flush_draft(chat);
    }

    /// Show `⋯ label` for the newest tool call while no answer text has
    /// streamed; the answer text replaces it once it arrives.
    fn show_activity(self: &Arc<Self>, env: &Envelope, label: &str) {
        if !self.drafts.load(Ordering::Acquire) {
            return;
        }
        let Some(chat) = self.dest(env) else {
            return;
        };
        {
            let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            let Some(turn) = turns.get_mut(&chat) else {
                return;
            };
            if turn.draft.id == 0 || !turn.draft.text.is_empty() {
                return;
            }
            turn.draft.activity = Some(format!("⋯ {label}"));
        }
        self.flush_draft(chat);
    }

    /// A tool finished: the next tool or the answer text replaces the label.
    fn clear_activity(&self, env: &Envelope) {
        let Some(chat) = self.dest(env) else {
            return;
        };
        if let Some(turn) = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&chat)
        {
            turn.draft.activity = None;
        }
    }

    /// Send the chat's draft when the throttle allows: at most one request
    /// per second, and only when it changed enough to be worth it.
    fn flush_draft(self: &Arc<Self>, chat: i64) {
        let snapshot = {
            let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            let Some(d) = turns.get_mut(&chat).map(|t| &mut t.draft) else {
                return;
            };
            if d.id == 0 {
                return;
            }
            let now = now_ms();
            // Flood control: no request before the wait Telegram asked for
            // has elapsed; streaming itself stays on.
            if now < self.draft_blocked_until_ms.load(Ordering::Acquire) {
                return;
            }
            // Drafts are plain text (a half-written reply has unbalanced
            // Markdown); Telegram caps a message at 4096 characters.
            let (text, len, activity) = if d.text.is_empty() {
                (None, 0, d.activity.clone())
            } else {
                let (text, len) = draft_text(&d.text);
                (Some(text), len, None)
            };
            let content = match (&text, &activity) {
                (Some(text), _) => text.clone(),
                (None, Some(activity)) => activity.clone(),
                (None, None) => return,
            };
            let due = now - d.pushed_ms >= DRAFT_MIN_INTERVAL_MS;
            // Streamed text has to grow; the comparison uses the truncated
            // length, so text past the cap never re-sends an identical
            // draft. An activity label replaces the previous one wholesale,
            // so any change is worth a request.
            let worth = match &text {
                Some(_) => len.saturating_sub(d.pushed_len) >= DRAFT_MIN_GROWTH,
                None => d.pushed_activity.as_deref() != Some(content.as_str()),
            };
            if !(due && worth) || self.draft_in_flight.swap(true, Ordering::AcqRel) {
                return;
            }
            d.pushed_len = len;
            d.pushed_activity = activity;
            d.pushed_ms = now;
            (d.id, content)
        };
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            let (id, text) = snapshot;
            match inner.client.send_message_draft(chat, id, &text).await {
                Ok(()) => {}
                // 429 = flood control: transient. Wait what Telegram asks
                // for and keep streaming; the refused text was not shown, so
                // the next flush may resend it.
                Err(ChannelError::Api {
                    description,
                    error_code: Some(429),
                    retry_after,
                }) => {
                    let wait = retry_after.unwrap_or(1).clamp(1, 86_400);
                    inner
                        .draft_blocked_until_ms
                        .store(now_ms() + wait * 1000, Ordering::Release);
                    {
                        let mut turns = inner.turns.lock().unwrap_or_else(|e| e.into_inner());
                        // Only rewind the draft this request belonged to: a
                        // newer turn may already have pushed its own text.
                        if let Some(d) = turns.get_mut(&chat).map(|t| &mut t.draft)
                            && d.id == id
                        {
                            d.pushed_len = 0;
                            d.pushed_activity = None;
                        }
                    }
                    eprintln!("telegram: draft flood control ({description}); retrying in {wait}s");
                }
                // 400/404: the method itself is not there (a Bot API server
                // that predates drafts). Streaming stays off for the process.
                Err(ChannelError::Api {
                    description,
                    error_code: Some(400 | 404),
                    ..
                }) => {
                    if inner.drafts.swap(false, Ordering::AcqRel) {
                        eprintln!(
                            "telegram: streaming off ({description}); replies arrive when finished"
                        );
                    }
                }
                // Any other code: log it and leave the flag unchanged.
                Err(ChannelError::Api {
                    description,
                    error_code,
                    ..
                }) => {
                    eprintln!("telegram: draft refused ({error_code:?}): {description}");
                }
                Err(e) => eprintln!("telegram: draft: {e}"),
            }
            inner.draft_in_flight.store(false, Ordering::Release);
        });
    }

    /// A turn ended in its chat: typing stops, the progress message goes,
    /// and a successful turn clears the stale cards recorded before it.
    fn turn_finished(self: &Arc<Self>, env: &Envelope, stop: &str) {
        let chat = self.dest(env);
        let (typing, progress, started_ms) = {
            let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
            chat.and_then(|chat| turns.remove(&chat))
                .map(|t| (t.typing, t.progress, t.started_ms))
        }
        .unwrap_or_default();
        if let Some(typing) = typing {
            typing.abort();
        }
        if let (Progress::Shown(message_id), Some(chat)) = (progress, chat) {
            let client = self.client.clone();
            tokio::spawn(async move {
                let _ = client.delete_message(chat, message_id).await;
            });
        }
        // Any successful turn clears stale error/notice cards recorded
        // before it started (a retried turn succeeding is the common case).
        if matches!(stop, "done" | "length")
            && let Some(chat) = chat
        {
            self.delete_tracked_before(chat, started_ms);
        }
    }

    /// Settle approval `id`'s card as `status`: `[{status}] <question>`
    /// with the keyboard gone, whichever way the timing goes. A card
    /// whose post is still in flight keeps the decision for the post to
    /// apply; one this process did not post (pending across a crash) is
    /// found in the store. A card whose message the daemon never learned
    /// cannot be edited: the chat is told with a settled card of its own.
    pub(super) fn settle_card(&self, id: &str, status: ApprovalStatus) {
        let short = short_id(id, 12);
        let own = {
            let mut cards = self.cards.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(card) = cards.get_mut(&short)
                && card.message_id.is_none()
            {
                // The decision that came first is the card's: a second
                // press, or a lapse that lands meanwhile, changes nothing.
                if card.settle.is_none() {
                    card.settle = Some(status);
                }
                return;
            }
            cards.remove(&short).map(|card| KeptCard {
                chat: card.chat,
                message_id: card.message_id,
                first_line: card.first_line,
            })
        };
        // The record goes with the card, whichever process wrote it.
        let kept = own.or_else(|| self.kept_card(id));
        self.forget_card(id);
        let Some(kept) = kept else {
            return;
        };
        match kept.message_id {
            Some(message_id) => self.edit_settled(&kept, message_id, status),
            None => self.post_settled(&kept, status),
        }
    }

    /// The card the store keeps for approval `id`, while it is pending.
    fn kept_card(&self, id: &str) -> Option<KeptCard> {
        let value = self.store.as_ref()?.meta_get(&card_key(id)).ok()??;
        serde_json::from_str(&value).ok()
    }

    /// Keep approval `id`'s card where a restart finds it.
    fn keep_card(&self, id: &str, kept: &KeptCard) {
        let Some(store) = &self.store else {
            return;
        };
        let kept = serde_json::to_string(kept)
            .map_err(|e| e.to_string())
            .and_then(|json| {
                store
                    .meta_set(&card_key(id), &json)
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = kept {
            eprintln!("telegram: keep approval card {id}: {e}");
        }
    }

    /// The Bot API answered the post of card `short` with `message_id`: the
    /// card takes its message and the store's record with it; when a
    /// decision reached it while the post was in flight, it leaves the map
    /// for the post to edit — under the same lock a settle takes, so the
    /// decision is applied once.
    fn post_answered(
        &self,
        cards: &mut HashMap<String, Card>,
        short: &str,
        message_id: i64,
    ) -> Option<(KeptCard, ApprovalStatus)> {
        let card = cards.get_mut(short)?;
        card.message_id = Some(message_id);
        let status = card.settle.take();
        let kept = KeptCard {
            chat: card.chat,
            message_id: Some(message_id),
            first_line: card.first_line.clone(),
        };
        match status {
            Some(status) => {
                cards.remove(short);
                Some((kept, status))
            }
            None => {
                self.keep_card(&card.full, &kept);
                None
            }
        }
    }

    /// A settled card is nothing a restart needs to find.
    fn forget_card(&self, id: &str) {
        if let Some(store) = &self.store
            && let Err(e) = store.meta_delete(&card_key(id))
        {
            eprintln!("telegram: forget approval card {id}: {e}");
        }
    }

    /// Edit a posted card to `[{status}] <question>` with the keyboard gone.
    fn edit_settled(&self, kept: &KeptCard, message_id: i64, status: ApprovalStatus) {
        let text = format!("[{status:?}] {}", kept.first_line);
        let client = self.client.clone();
        let chat = kept.chat;
        tokio::spawn(async move {
            let _ = client
                .edit_message_text(
                    chat,
                    message_id,
                    &text,
                    Some(json!({ "inline_keyboard": [] })),
                )
                .await;
        });
    }

    /// The card's message was never learned — the daemon died before the
    /// Bot API answered its post — so there is nothing to edit: the chat
    /// gets the settled card as a message of its own. The one that stayed
    /// is harmless; a press on it only settles it.
    fn post_settled(&self, kept: &KeptCard, status: ApprovalStatus) {
        let text = format!("[{status:?}] {}", kept.first_line);
        let client = self.client.clone();
        let chat = kept.chat;
        tokio::spawn(async move {
            let _ = client.send_message(chat, &text, None).await;
        });
    }
}

/// Outbound Telegram surface. All methods are cheap and non-blocking:
/// network work is spawned; throttling state lives in the shared inner.
pub struct TelegramSurface {
    inner: Arc<SurfaceInner>,
}

impl TelegramSurface {
    /// `initial_chat` is the persisted `telegram.chat_id` meta value, so
    /// proactive notices reach the operator right after a restart. Without
    /// it the surface no-ops until the poller learns the chat id from an
    /// allowed inbound message (`set_chat`). `store` enables the outbox
    /// requeue of final chunks a send could not deliver (tests pass `None`).
    pub fn new(
        api_base: String,
        token: String,
        initial_chat: Option<i64>,
        store: Option<Arc<ka_agent_store::Store>>,
    ) -> Self {
        let mut inner = SurfaceInner::new(TelegramClient::new(&api_base, &token));
        inner.store = store;
        let inner = Arc::new(inner);
        if let Some(chat) = initial_chat {
            inner.set_chat(chat);
        }
        surfaces()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(token, Arc::clone(&inner));
        Self { inner }
    }

    /// Called by the poller on allowed inbound messages.
    pub fn set_chat(&self, chat_id: i64) {
        self.inner.set_chat(chat_id);
    }

    /// Adopt one sender's chat (per-identity delivery).
    pub fn set_chat_for(&self, source: &str, chat_id: i64) {
        self.inner.set_chat_for(source, chat_id);
    }

    /// `telegram.stream`: stream replies as drafts (default on).
    pub fn set_streaming(&self, on: bool) {
        self.inner.drafts.store(on, Ordering::Release);
    }

    /// Speak settled answers as voice notes while `voice.out` is on
    /// (`crate::voice::Out`); the daemon wires this once at start.
    pub fn set_voice_out(&self) {
        self.inner.voice_out.store(true, Ordering::Release);
    }
}

impl Surface for TelegramSurface {
    fn emit(&self, env: &Envelope) {
        let inner = &self.inner;
        match &env.ev {
            // Typing indicator, a fresh draft and an empty note buffer for
            // this turn's chat.
            AgentEvent::TurnStarted { source, .. } => {
                let Some(chat) = inner.dest(env) else {
                    return;
                };
                // Scheduled turns (cron, the briefing) get no draft at all
                // — their output arrives as notices, and the runtime
                // already suppresses their deltas.
                let scheduled = source == "briefing" || source.starts_with("cron");
                inner.turn_started(chat, scheduled, env.at_ms);
            }
            // In-turn progress; notes outside a turn are dropped here.
            AgentEvent::Note { text } => inner.turn_note(env, text),
            // Operator-must-receive messages (reminders, cron output,
            // pauses): always their own message.
            AgentEvent::Notice { text } => {
                // Tracked: `/cleanup` or the next successful turn may
                // delete it (stale status noise).
                inner.post_tracked(env, TrackedKind::Notice, text.clone());
            }
            // Streamed as a Bot API draft (throttled, plain text); the
            // final chunks still carry the rendered answer — or, with
            // voice out on, a one-chunk answer is spoken instead.
            AgentEvent::Delta { text } => inner.push_delta(env, text),
            AgentEvent::FinalChunk {
                index,
                turn,
                text,
                last,
            } => {
                inner.final_chunk(env, *index, turn, text, *last);
            }
            // Stops typing and deletes the progress message; cost lives
            // in /status.
            AgentEvent::TurnFinished { stop, .. } => inner.turn_finished(env, stop),
            AgentEvent::MemoryProposal { id, text } => {
                let Some(chat) = inner.dest(env) else {
                    return;
                };
                let short = ka_agent_core::ids::short_id(id.as_str()).to_string();
                let markup = json!({
                    "inline_keyboard": [[
                        { "text": "✅ Remember", "callback_data": format!("m:{short}:y") },
                        { "text": "✖ Discard", "callback_data": format!("m:{short}:n") }
                    ]]
                });
                let body = format!("💡 Remember this?\n\n{text}");
                let client = inner.client.clone();
                tokio::spawn(async move {
                    let _ = client.send_message(chat, &body, Some(markup)).await;
                });
            }
            // A model-proposed skill: one tap installs (same path as
            // `/skills accept <id>`) or rejects it.
            AgentEvent::SkillProposal {
                id,
                name,
                description,
            } => {
                let Some(chat) = inner.dest(env) else {
                    return;
                };
                // `sk:<verdict>:<id>` must fit the 64-byte callback cap;
                // ids are short (`skill_xxxx`) but a long one falls back to
                // its suffix, which `id_matches` accepts.
                let target = if id.len() <= 59 {
                    id.clone()
                } else {
                    ka_agent_core::ids::short_id(id).to_string()
                };
                let markup = json!({
                    "inline_keyboard": [[
                        { "text": "✅ Accept", "callback_data": format!("sk:a:{target}") },
                        { "text": "✖ Reject", "callback_data": format!("sk:r:{target}") }
                    ]]
                });
                let body = format!("🧩 Proposed skill: {name}\n\n{description}");
                let client = inner.client.clone();
                tokio::spawn(async move {
                    let _ = client.send_message(chat, &body, Some(markup)).await;
                });
            }
            // A file for the operator: a photo when Telegram can take it as
            // one, else a document. A refusal falls back to a notice with
            // the absolute path, so the file is never lost silently.
            AgentEvent::File {
                path,
                name,
                caption,
            } => {
                let Some(chat) = inner.dest(env) else {
                    return;
                };
                let client = inner.client.clone();
                let (path, name, caption) = (path.clone(), name.clone(), caption.clone());
                tokio::spawn(async move {
                    // The phone shows an upload indicator instead of a
                    // minutes-long "typing…" while a big file goes out;
                    // one action covers the whole upload.
                    let action = if photo_mime(&name).is_some() {
                        "upload_photo"
                    } else {
                        "upload_document"
                    };
                    let _ = client.send_chat_action(chat, action).await;
                    if let Err(e) = deliver_file(&client, chat, &path, &name, &caption).await {
                        eprintln!("telegram: file {name}: {e}");
                        let notice = format!("! [file] {name}: {e}\n{path}");
                        let _ = client.send_message(chat, &notice, None).await;
                    }
                });
            }
            AgentEvent::Approval {
                id,
                question,
                detail,
                expires_at_ms,
                ..
            } => {
                let Some(chat) = inner.dest(env) else {
                    return;
                };
                let full = id.clone();
                let short = short_id(&full, 12);
                let mut text = question.clone();
                if let Some(detail) = detail {
                    let head: Vec<&str> = detail.lines().take(20).collect();
                    if !head.is_empty() {
                        text.push_str("\n\n");
                        text.push_str(&head.join("\n"));
                    }
                }
                text.push_str(&format!(
                    "\n\nexpires in {}",
                    crate::commands::fmt_interval(expires_at_ms - now_ms())
                ));
                let first_line = question.lines().next().unwrap_or("").to_string();
                let markup = json!({
                    "inline_keyboard": [
                        [{ "text": "✅ Allow", "callback_data": format!("a:{short}:y") }],
                        [{ "text": "⛔ Deny", "callback_data": format!("a:{short}:n") }]
                    ]
                });
                // The card is known before its post leaves, in the map and in
                // the store: a decision that arrives before the Bot API
                // answers finds it and the post settles it once it knows the
                // message, and a daemon that dies before that answer still
                // finds the chat on the next start.
                let kept = KeptCard {
                    chat,
                    message_id: None,
                    first_line: first_line.clone(),
                };
                let full_id = full.clone();
                inner.keep_card(&full, &kept);
                inner
                    .cards
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        short.clone(),
                        Card {
                            full,
                            chat,
                            message_id: None,
                            first_line,
                            settle: None,
                        },
                    );
                let inner = Arc::clone(inner);
                tokio::spawn(async move {
                    let message_id =
                        match inner.client.send_message(chat, &text, Some(markup)).await {
                            Ok(message_id) => message_id,
                            Err(e) => {
                                eprintln!("telegram: approval card: {e}");
                                inner
                                    .cards
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&short);
                                inner.forget_card(&full_id);
                                return;
                            }
                        };
                    let settled = inner.post_answered(
                        &mut inner.cards.lock().unwrap_or_else(|e| e.into_inner()),
                        &short,
                        message_id,
                    );
                    // A decision that reached the card before its post
                    // answered: the edit is the post's own.
                    if let Some((kept, status)) = settled {
                        inner.forget_card(&full_id);
                        inner.edit_settled(&kept, message_id, status);
                    }
                });
            }
            AgentEvent::ApprovalSettled { id, status } => {
                let parsed = match status.as_str() {
                    "Approved" => ApprovalStatus::Approved,
                    "Denied" => ApprovalStatus::Denied,
                    "Cancelled" => ApprovalStatus::Cancelled,
                    "Superseded" => ApprovalStatus::Superseded,
                    "Expired" => ApprovalStatus::Expired,
                    _ => ApprovalStatus::Pending,
                };
                inner.settle_card(id, parsed);
            }
            AgentEvent::Error {
                class,
                message,
                retryable,
            } => {
                // A structured card, not a raw provider dump: headline,
                // what it means, the remedy, and ≤300 chars of detail.
                let card = crate::errfmt::friendly_error(class, message);
                let html = card.html();
                let plain = card.plain();
                // ka-port.md §7: a retryable failure — or one the engine
                // gave up on (rate_limit, network, overflow) — offers ↻
                // (never automatic). One tap re-sends the interrupted
                // question via the shared /retry path.
                let markup = if ka_agent_core::retry::retry_offered(class, *retryable) {
                    Some(json!({
                        "inline_keyboard": [[
                            { "text": "↻ Retry", "callback_data": "retry:last" }
                        ]]
                    }))
                } else {
                    None
                };
                let chat = inner.dest(env);
                let at_ms = now_ms();
                let inner = Arc::clone(inner);
                tokio::spawn(async move {
                    if let Some(chat) = chat
                        && let SendEnd::Sent(message_id) =
                            inner.send_card(chat, &html, &plain, markup).await
                    {
                        inner.track_at(chat, TrackedKind::Error, message_id, at_ms);
                    }
                });
            }
            // While tools run and no answer text has streamed, the draft
            // shows the newest tool call; the text replaces it later.
            AgentEvent::ToolStarted { tool, detail, .. } => {
                let label = ka_agent_core::labels::tool_label(tool, detail);
                inner.show_activity(env, &label);
            }
            // The activity is cleared: the next tool or the answer text
            // replaces it (no extra request).
            AgentEvent::ToolFinished { .. } => inner.clear_activity(env),
            // Reasoning, plans and status are not drawn on the phone
            // (today's behavior).
            AgentEvent::Thought { .. }
            | AgentEvent::Plan { .. }
            | AgentEvent::Context { .. }
            | AgentEvent::Compacting { .. }
            | AgentEvent::Inbound { .. }
            | AgentEvent::Session { .. } => {}
            // A fired reminder is its own notification, never a model turn.
            AgentEvent::Reminder { text, .. } => {
                let Some(chat) = inner.dest(env) else {
                    return;
                };
                let client = inner.client.clone();
                let text = format!("⏰ {text}");
                tokio::spawn(async move {
                    let _ = client.send_message(chat, &text, None).await;
                });
            }
            // Later steps wire these to real deliveries.
            AgentEvent::CronFinished { .. }
            | AgentEvent::Queue { .. }
            | AgentEvent::Settings { .. } => {}
            // Per-connection events never reach a broadcast surface.
            AgentEvent::Hello { .. } | AgentEvent::Reply { .. } => {}
        }
    }
}

/// Send one event file as the inline method Telegram can play/show:
/// `sendPhoto` for an image Telegram accepts (jpg, jpeg, png, webp
/// ≤ 10 MB), `sendVideo` for a video (mp4, m4v, webm, mkv ≤ 50 MB),
/// `sendAnimation` for a GIF, `sendDocument` otherwise. A refused inline
/// send (a server that predates the method, a codec Telegram rejects,
/// an over-limit file) falls back to `sendDocument`, so the file is
/// never lost. The caption rides along when non-empty.
async fn deliver_file(
    client: &TelegramClient,
    chat: i64,
    path: &str,
    name: &str,
    caption: &str,
) -> Result<(), ChannelError> {
    let bytes = read_file(path).await?;
    if let Some((method, field, mime)) = inline_send(name, bytes.len()) {
        if let Err(e) = client
            .send_media(chat, method, field, name, mime, bytes, caption)
            .await
        {
            eprintln!("telegram: {method} refused ({e}); sending as a document");
            let bytes = read_file(path).await?;
            return client
                .send_media(chat, "sendDocument", "document", name, None, bytes, caption)
                .await
                .map(|_| ());
        }
        return Ok(());
    }
    client
        .send_media(chat, "sendDocument", "document", name, None, bytes, caption)
        .await
        .map(|_| ())
}

/// Read one outbound file off the runtime thread.
async fn read_file(path: &str) -> Result<Vec<u8>, ChannelError> {
    let read = path.to_string();
    tokio::task::spawn_blocking(move || std::fs::read(&read))
        .await
        .map_err(|e| ChannelError::api(format!("read task: {e}")))?
        .map_err(|e| ChannelError::api(format!("{path}: {e}")))
}

/// The inline send (`method`, multipart `field`, MIME) Telegram accepts
/// for `name` at `len` bytes, if any — else the caller sends a document.
fn inline_send(
    name: &str,
    len: usize,
) -> Option<(&'static str, &'static str, Option<&'static str>)> {
    if let Some(mime) = photo_mime(name)
        && len <= PHOTO_MAX_BYTES
    {
        return Some(("sendPhoto", "photo", Some(mime)));
    }
    if let Some(mime) = video_mime(name)
        && len <= VIDEO_MAX_BYTES
    {
        let (method, field) = if mime == "image/gif" {
            ("sendAnimation", "animation")
        } else {
            ("sendVideo", "video")
        };
        return Some((method, field, Some(mime)));
    }
    None
}

/// The image MIME type Telegram accepts for `sendPhoto`, by extension.
fn photo_mime(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// The video/animation MIME type, by extension: `sendVideo` plays mp4/
/// m4v/webm/mkv inline, `sendAnimation` plays a GIF — both up to 50 MB
/// (bigger files go out as documents, the tool cap is 50 MB).
fn video_mime(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        "mkv" => Some("video/x-matroska"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{MAX_MESSAGE_CHARS, draft_text};

    #[test]
    fn draft_length_stops_growing_at_the_cap() {
        assert_eq!(draft_text("short"), ("short".to_string(), 5));

        let full = "a".repeat(MAX_MESSAGE_CHARS + 400);
        let (text, len) = draft_text(&full);
        assert_eq!(len, MAX_MESSAGE_CHARS - 1);
        assert_eq!(text.chars().count(), len);

        // Growing only past the cap leaves the compared length alone, so
        // the throttle sees no growth and sends nothing.
        let (_, longer) = draft_text(&format!("{full}bbbb"));
        assert_eq!(longer, len);

        // Characters, not bytes: multi-byte text never splits a glyph.
        let wide = "🙂".repeat(MAX_MESSAGE_CHARS + 5);
        let (text, len) = draft_text(&wide);
        assert_eq!(len, MAX_MESSAGE_CHARS - 1);
        assert_eq!(text.chars().count(), len);
    }

    #[test]
    fn sender_sources_and_local_sources_tell_apart() {
        assert!(super::is_sender_source("telegram:123"));
        assert!(super::is_sender_source("web:ana"));
        assert!(super::is_sender_source("matrix:@a:host"));
        assert!(!super::is_sender_source("console"));
        assert!(!super::is_sender_source("cli-bg"));
        assert!(!super::is_sender_source("cron"));
        assert!(!super::is_sender_source("briefing"));
        assert!(!super::is_sender_source("plan:plan_1"));
    }

    #[tokio::test]
    async fn two_chats_keep_their_turns_apart() {
        // No store, no adopted chat: a sender this surface has not adopted
        // gets nothing — never the last chat, which may be someone else's.
        let surface = super::TelegramSurface::new(
            "http://127.0.0.1:9".into(),
            "token-apart".into(),
            None,
            None,
        );
        surface.set_chat(100);
        let env = |source: &str, ev: super::AgentEvent| super::Envelope::from(1, ev, Some(source));
        let unknown = env(
            "telegram:200",
            super::AgentEvent::Reminder {
                id: "task_1".into(),
                text: "hi".into(),
            },
        );
        assert!(surface.inner.dest(&unknown).is_none());
        // The operator's terminal turn still reaches the last adopted chat.
        let local = env(
            "console",
            super::AgentEvent::Reminder {
                id: "task_1".into(),
                text: "hi".into(),
            },
        );
        assert_eq!(surface.inner.dest(&local), Some(100));
        // Once 200 has written once, their events go to their own chat.
        surface.set_chat_for("telegram:200", 200);
        assert_eq!(surface.inner.dest(&unknown), Some(200));
        assert_eq!(surface.inner.dest(&local), Some(200));
        surfaces_drop("token-apart");
    }

    #[tokio::test]
    async fn the_voice_hold_is_claimed_in_emit_order() {
        use super::{AgentEvent, Envelope, Surface, TelegramSurface};
        let _out = crate::voice::TEST_OUT_LOCK.lock().await;
        crate::voice::Out::global().sync_config(Some(&ka_agent_core::Voice {
            provider: "local".into(),
            base_url: Some("http://127.0.0.1:9".into()),
            model: Some("m".into()),
            out: true,
            out_model: Some("tts-x".into()),
            out_voice: Some("Ann".into()),
        }));
        let surface = TelegramSurface::new(
            "http://127.0.0.1:9".into(),
            "token-voice-hold".into(),
            None,
            None,
        );
        surface.set_chat_for("telegram:42", 7);
        surface.set_voice_out();
        let env = |index: u32, text: &str| {
            Envelope::from(
                1,
                AgentEvent::FinalChunk {
                    index,
                    turn: "turn_hold".into(),
                    text: text.into(),
                    last: index == 2,
                },
                Some("telegram:42"),
            )
        };
        // No await between the two emits: nothing yields to chunk 1's
        // spawned task, which is how chunk 2's task used to run first —
        // chunk 2 sent alone, chunk 1 spoken as a voice note.
        surface.emit(&env(1, "first chunk"));
        assert!(
            surface
                .inner
                .voice_held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key("turn_hold"),
            "chunk 1's hold was not claimed when emit returned"
        );
        surface.emit(&env(2, "second chunk"));
        assert!(
            !surface
                .inner
                .voice_held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key("turn_hold"),
            "chunk 2 did not take the hold"
        );
        crate::voice::Out::global().sync_config(None);
        surfaces_drop("token-voice-hold");
    }

    #[tokio::test]
    async fn the_last_chunk_releases_its_turn_state() {
        use super::{AgentEvent, Envelope, Surface, TelegramSurface};
        let surface = TelegramSurface::new(
            "http://127.0.0.1:9".into(),
            "token-chunk-state".into(),
            None,
            None,
        );
        // TurnFinished precedes the idle boundary's final chunks; the last
        // chunk must still release the per-turn ordering and fence state.
        surface.emit(&Envelope::new(
            1,
            AgentEvent::TurnFinished {
                stop: "done".into(),
                cost_usd: 0.0,
                tokens: 0,
                ms: 0,
                text: String::new(),
            },
        ));
        surface.emit(&Envelope::from(
            2,
            AgentEvent::FinalChunk {
                index: 1,
                turn: "turn_state".into(),
                text: "```rust\nfn main() {}".into(),
                last: true,
            },
            Some("telegram:42"),
        ));
        assert!(
            !surface
                .inner
                .open_fences
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains("turn_state"),
            "the last chunk left fence state behind"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let empty = !surface
                .inner
                .next_chunk
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key("turn_state");
            if empty {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the last chunk left its chunk-ordering entry behind"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        surfaces_drop("token-chunk-state");
    }

    fn surfaces_drop(token: &str) {
        super::surfaces()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(token);
    }
}

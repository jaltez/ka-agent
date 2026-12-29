// MatrixSurface: the outbound Surface impl and sender queue. Split from matrix.rs (moves only).

use super::MatrixConfig;
use super::client::Client;
use crate::commands;
use crate::voice;
use ka_agent_runtime::Envelope;
use ka_agent_runtime::event::AgentEvent;
use ka_agent_runtime::surface::Surface;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, mpsc, watch};

/// The first streamed message waits for this much text (or a short pause)
/// so a one-liner still arrives as one ordinary message.
const STREAM_MIN_CHARS: usize = 80;
/// Minimum time between streamed sends/edits.
const STREAM_MIN_INTERVAL_MS: i64 = 2000;
/// Without enough text, the first draft is flushed after this pause.
const STREAM_FIRST_DELAY_MS: i64 = 2000;
/// `m.typing` is a heartbeat: the homeserver drops it after the timeout.
const TYPING_TIMEOUT_MS: u64 = 30_000;
const TYPING_REFRESH: Duration = Duration::from_secs(20);
/// Bounded card-event → approval map (oldest evicted).
const CARD_CAP: usize = 256;

/// One queued outbound item. Approval cards must keep their sent event id
/// so a ✅/❌ reaction can be resolved back to the approval.
pub(super) enum Outbound {
    Text {
        /// The room this item belongs to; `None` = the last known room.
        room: Option<String>,
        text: String,
    },
    Card {
        room: Option<String>,
        id: String,
        text: String,
    },
}

/// How a settled turn's final text reaches the room.
#[derive(Debug, Clone)]
enum Settlement {
    /// Edit the streamed draft in place.
    Edit { event_id: String, room: String },
    /// A first draft send is in flight: the pump settles this text after
    /// it records the draft id, under the same gate.
    Deferred,
    /// Nothing was streamed: the text is its own message.
    Message,
}

/// The reply being streamed in the current turn.
#[derive(Default)]
struct Stream {
    /// A turn is live on this surface.
    active: bool,
    /// The turn this stream belongs to (a repeated `TurnStarted` is a no-op).
    turn: Option<String>,
    /// The turn is scheduled (`cron`/`briefing`): text is delivered once,
    /// at the end, with no typing indicator.
    scheduled: bool,
    /// Everything the model streamed so far.
    text: String,
    /// When the first delta arrived (0 before it).
    first_ms: i64,
    /// The room the draft went to: every edit and the final delivery of
    /// this turn target it, even if the operator writes elsewhere.
    room: Option<String>,
    /// The message being streamed, once it exists.
    event_id: Option<String>,
    /// Text length already on the homeserver.
    pushed_len: usize,
    /// Last send/edit time.
    last_ms: i64,
    /// The pump task is running.
    pumping: bool,
    /// A send/edit is in flight; a settlement waits for its write-back.
    sending: bool,
    /// The turn settled while a send was in flight: the pump delivers this
    /// text once it knows whether a draft exists.
    pending_final: Option<String>,
    /// Turn counter: a pump from an older turn stops at once.
    epoch: u64,
}

/// Stream + typing + card state shared with the channel's tasks.
pub(super) struct Shared {
    pub(super) client: Arc<Client>,
    pub(super) room: Arc<Mutex<Option<String>>>,
    /// The room a linked sender writes from, keyed by source
    /// (`matrix:@user:domain`): replies go back to the sender, not to
    /// whoever wrote last.
    rooms: Mutex<std::collections::HashMap<String, String>>,
    user: String,
    tx: mpsc::UnboundedSender<Outbound>,
    rx: Mutex<Option<mpsc::UnboundedReceiver<Outbound>>>,
    stream: Mutex<Stream>,
    wake: Arc<Notify>,
    /// One stream request at a time: a final edit never gets overtaken by
    /// an older snapshot.
    gate: Arc<tokio::sync::Mutex<()>>,
    typing: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The daemon's store: admin-room lookup for admin-only events.
    store: Option<Arc<ka_agent_store::Store>>,
    /// Voice out is wired for this surface (`set_voice_out`): settled
    /// answers are then spoken while `voice::Out::global()` is on.
    voice_out: AtomicBool,
    /// Voice out: the first chunk of a settling answer on hold for
    /// [`voice::CHUNK_HOLD`] (the runtime may still emit the next one, and
    /// only a one-chunk answer is spoken) — turn id → its text and how
    /// that text would be delivered.
    voice_held: Mutex<HashMap<String, (String, Settlement)>>,
    /// A reply could not be spoken this run and the Notice went out: the
    /// next failures are silent until a reply is spoken again.
    voice_noted: AtomicBool,
}

/// The Matrix surface: notices, answers and approval cards go to the room
/// the operator last wrote from (one operator per instance). Replies on
/// operator turns stream as an edited message; scheduled turns arrive once.
pub struct MatrixSurface {
    pub(super) client: Arc<Client>,
    pub(super) room: Arc<Mutex<Option<String>>>,
    pub(super) room_known: Arc<Notify>,
    pub(super) cards: Arc<Mutex<VecDeque<(String, String)>>>,
    inner: Arc<Shared>,
}

impl MatrixSurface {
    pub fn new(cfg: MatrixConfig, initial_room: Option<String>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let client = Arc::new(Client::new(cfg.homeserver, cfg.token));
        let room = Arc::new(Mutex::new(initial_room.filter(|r| !r.is_empty())));
        let room_known = Arc::new(Notify::new());
        let cards = Arc::new(Mutex::new(VecDeque::new()));
        let inner = Arc::new(Shared {
            client: Arc::clone(&client),
            room: Arc::clone(&room),
            rooms: Mutex::new(std::collections::HashMap::new()),
            user: cfg.user_id,
            tx,
            rx: Mutex::new(Some(rx)),
            stream: Mutex::new(Stream::default()),
            wake: Arc::new(Notify::new()),
            gate: Arc::new(tokio::sync::Mutex::new(())),
            typing: Mutex::new(None),
            store: None,
            voice_out: AtomicBool::new(false),
            voice_held: Mutex::new(HashMap::new()),
            voice_noted: AtomicBool::new(false),
        });
        Self {
            client,
            room,
            room_known,
            cards,
            inner,
        }
    }

    /// Give the surface the store (admin-room lookup).
    pub fn set_store(&mut self, store: Arc<ka_agent_store::Store>) {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.store = Some(store);
        }
    }

    /// Speak settled answers as `m.audio` while `voice.out` is on
    /// (`crate::voice::Out`); the daemon wires this once at start.
    pub fn set_voice_out(&self) {
        self.inner.voice_out.store(true, Ordering::Release);
    }

    /// Take the outbound queue (once): the channel's sender task drains it,
    /// keeping sends on one task and in order.
    pub(super) fn take_receiver(&self) -> Option<mpsc::UnboundedReceiver<Outbound>> {
        self.inner
            .rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Adopt one sender's room (per-identity delivery).
    pub(super) fn set_room_for(&self, source: &str, room: &str) {
        self.inner
            .rooms
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(source.to_string(), room.to_string());
        self.set_room(room);
    }

    /// Set the delivery room; returns whether it changed.
    pub(super) fn set_room(&self, room: &str) -> bool {
        let changed = {
            let mut cur = self.room.lock().unwrap_or_else(|e| e.into_inner());
            if cur.as_deref() == Some(room) {
                false
            } else {
                *cur = Some(room.to_string());
                true
            }
        };
        self.room_known.notify_one();
        changed
    }

    pub(super) fn enqueue(&self, text: &str) {
        let _ = self.inner.tx.send(Outbound::Text {
            room: None,
            text: text.to_string(),
        });
    }

    /// Enqueue for the event's source: a subject's notice goes to its own
    /// room, admin-only events to the admin's.
    fn enqueue_for(&self, env: &Envelope, text: &str) {
        let _ = self.inner.tx.send(Outbound::Text {
            room: self.inner.room_for(env),
            text: text.to_string(),
        });
    }

    fn enqueue_card(&self, env: &Envelope, id: &str, text: &str) {
        let _ = self.inner.tx.send(Outbound::Card {
            room: self.inner.room_for(env),
            id: id.to_string(),
            text: text.to_string(),
        });
    }

    /// The approval a card's event id stands for (a ✅/❌ reaction target).
    pub(super) fn approval_for_card(&self, event_id: &str) -> Option<String> {
        self.cards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(card, _)| card == event_id)
            .map(|(_, id)| id.clone())
    }

    /// Drop a card (reacted to, or settled).
    pub(super) fn forget_card(&self, event_id: &str) {
        self.cards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(card, _)| card != event_id);
    }

    fn forget_approval(&self, approval_id: &str) {
        self.cards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(_, id)| id != approval_id);
    }
}

impl Shared {
    fn room(&self) -> Option<String> {
        self.room.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The admin's room: the first linked admin identity with a known
    /// room, else the last adopted one.
    fn admin_room(&self) -> Option<String> {
        {
            let rooms = self.rooms.lock().unwrap_or_else(|e| e.into_inner());
            for identity in self
                .store
                .as_ref()
                .and_then(|s| s.list_identities().ok())
                .unwrap_or_default()
            {
                if identity.role == ka_agent_core::ADMIN_ROLE && identity.channel == "matrix" {
                    let source = format!("matrix:{}", identity.address);
                    if let Some(room) = rooms.get(&source) {
                        return Some(room.clone());
                    }
                }
            }
        }
        // Fail closed: the last room may belong to a subject, and an
        // admin-only card must never land there.
        let last = self.room()?;
        if let Some(store) = &self.store {
            let rooms = self.rooms.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((source, _)) = rooms.iter().find(|(_, room)| **room == last)
                && let Some((channel, address)) = source.split_once(':')
                && store
                    .identity_role(channel, address)
                    .ok()
                    .flatten()
                    .is_some_and(|role| role != ka_agent_core::ADMIN_ROLE)
            {
                return None;
            }
        }
        Some(last)
    }

    /// Where one event goes: its source's room when known, else (and for
    /// admin-only events) the admin's room.
    fn room_for(&self, env: &Envelope) -> Option<String> {
        match env.source.as_deref() {
            Some(source) => {
                // Drop the map guard before `admin_room` re-locks it (the
                // mutex is not reentrant).
                let known = self
                    .rooms
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(source)
                    .cloned();
                known.or_else(|| self.admin_room())
            }
            None => self.admin_room(),
        }
    }

    /// A turn started: reset the stream and start typing on operator turns.
    /// Reset happens once per turn id: a repeated `TurnStarted` for the same
    /// turn must not wipe the draft (the runtime announces each turn once).
    fn start(self: &Arc<Self>, turn: &str, scheduled: bool, room: Option<String>) {
        let room = room.or_else(|| self.room());
        let pending = {
            let mut s = self.stream.lock().unwrap_or_else(|e| e.into_inner());
            if s.turn.as_deref() == Some(turn) {
                return;
            }
            // A settlement still waiting on the old turn's in-flight send
            // cannot edit its draft once the turn is replaced: post it.
            let pending = s.pending_final.take();
            let epoch = s.epoch + 1;
            *s = Stream {
                active: true,
                turn: Some(turn.to_string()),
                scheduled,
                epoch,
                room: room.clone(),
                ..Stream::default()
            };
            pending
        };
        if let Some(text) = pending {
            let _ = self.tx.send(Outbound::Text {
                room: room.clone(),
                text,
            });
        }
        if scheduled {
            return;
        }
        let Some(room) = room else { return };
        let mut typing = self.typing.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = typing.take() {
            old.abort();
        }
        let client = Arc::clone(&self.client);
        let user = self.user.clone();
        *typing = Some(tokio::spawn(async move {
            loop {
                client.typing(&room, &user, TYPING_TIMEOUT_MS).await;
                tokio::time::sleep(TYPING_REFRESH).await;
            }
        }));
    }

    /// Stop the typing heartbeat; `send_stop` also clears the indicator in
    /// the room the turn is pinned to (falling back to the current room).
    fn stop_typing(&self, send_stop: bool) {
        if let Some(handle) = self.typing.lock().unwrap_or_else(|e| e.into_inner()).take() {
            handle.abort();
        }
        if !send_stop {
            return;
        }
        let pinned = {
            let s = self.stream.lock().unwrap_or_else(|e| e.into_inner());
            s.room.clone()
        };
        let Some(room) = pinned.or_else(|| self.room()) else {
            return;
        };
        let client = Arc::clone(&self.client);
        let user = self.user.clone();
        tokio::spawn(async move { client.typing(&room, &user, 0).await });
    }

    /// Accumulate a streamed delta and make sure a pump is watching it.
    /// The draft stops growing at [`super::REPLY_CAP`]: a longer answer
    /// splits at the final boundary, exactly like a non-streamed reply.
    fn push_delta(self: &Arc<Self>, delta: &str) {
        let spawn = {
            let mut s = self.stream.lock().unwrap_or_else(|e| e.into_inner());
            if !s.active || s.scheduled {
                return;
            }
            if s.text.is_empty() {
                s.first_ms = ka_agent_core::now_ms();
            }
            let room = super::REPLY_CAP.saturating_sub(s.text.len());
            s.text
                .push_str(ka_agent_core::truncate_at_char(delta, room));
            if s.pumping {
                None
            } else {
                s.pumping = true;
                Some(s.epoch)
            }
        };
        if let Some(epoch) = spawn {
            tokio::spawn(Arc::clone(self).pump(epoch));
        } else {
            self.wake.notify_one();
        }
    }

    /// The pump: sends the first draft once it is worth a message, then
    /// edits it at most every [`STREAM_MIN_INTERVAL_MS`] with ≥
    /// [`STREAM_MIN_CHARS`] new bytes, until the turn settles.
    async fn pump(self: Arc<Self>, epoch: u64) {
        enum Step {
            Push,
            Wait(i64),
            Idle,
            Stop,
        }
        loop {
            let now = ka_agent_core::now_ms();
            let step = {
                let s = self.stream.lock().unwrap_or_else(|e| e.into_inner());
                if s.epoch != epoch || !s.active || s.scheduled {
                    Step::Stop
                } else if s.text.is_empty() {
                    Step::Idle
                } else if s.event_id.is_none() {
                    let due = s.text.len() >= STREAM_MIN_CHARS
                        || now - s.first_ms >= STREAM_FIRST_DELAY_MS;
                    if !due {
                        Step::Wait(s.first_ms + STREAM_FIRST_DELAY_MS)
                    } else if s.last_ms != 0 && now - s.last_ms < STREAM_MIN_INTERVAL_MS {
                        // A failed draft send backs off instead of retrying
                        // in a tight loop.
                        Step::Wait(s.last_ms + STREAM_MIN_INTERVAL_MS)
                    } else {
                        Step::Push
                    }
                } else if s.text.len().saturating_sub(s.pushed_len) < STREAM_MIN_CHARS {
                    // Nothing time alone can make due: wait for more text.
                    Step::Idle
                } else if now - s.last_ms >= STREAM_MIN_INTERVAL_MS {
                    Step::Push
                } else {
                    Step::Wait(s.last_ms + STREAM_MIN_INTERVAL_MS)
                }
            };
            match step {
                Step::Stop => break,
                Step::Idle => self.wake.notified().await,
                Step::Wait(at) => {
                    let wait = (at - ka_agent_core::now_ms()).max(0) as u64;
                    tokio::select! {
                        _ = self.wake.notified() => {}
                        _ = tokio::time::sleep(Duration::from_millis(wait)) => {}
                    }
                }
                Step::Push => {
                    let current = self.room();
                    // The room is pinned by the first send of the turn:
                    // edits, the final edit and typing all stay in it even
                    // if the operator writes from another room meanwhile.
                    let pinned = {
                        let s = self.stream.lock().unwrap_or_else(|e| e.into_inner());
                        if s.epoch != epoch || !s.active || s.scheduled {
                            break;
                        }
                        s.room.clone().or(current)
                    };
                    let Some(room) = pinned else {
                        // No room yet: wait for one instead of spinning.
                        self.wake.notified().await;
                        continue;
                    };
                    let (text, event_id) = {
                        let mut s = self.stream.lock().unwrap_or_else(|e| e.into_inner());
                        if s.epoch != epoch || !s.active || s.scheduled {
                            break;
                        }
                        // Pinning the room and marking the send in flight
                        // happen together: a settlement from here on waits
                        // for this send's write-back.
                        s.room = Some(room.clone());
                        s.sending = true;
                        (s.text.clone(), s.event_id.clone())
                    };
                    if !self.push(epoch, &room, &text, event_id.as_deref()).await {
                        break;
                    }
                }
            }
        }
        let mut s = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        if s.epoch == epoch {
            s.pumping = false;
        }
    }

    /// One send/edit and its write-back, under the stream gate. Returns
    /// whether the pump keeps looping.
    async fn push(
        self: &Arc<Self>,
        epoch: u64,
        room: &str,
        text: &str,
        event_id: Option<&str>,
    ) -> bool {
        enum Action {
            Send,
            Settle(String),
            Stop,
        }
        let _gate = self.gate.lock().await;
        // The turn may have settled (and queued its final text) while this
        // push waited for the gate.
        let action = {
            let mut s = self.stream.lock().unwrap_or_else(|e| e.into_inner());
            if s.epoch != epoch {
                Action::Stop
            } else if !s.active {
                s.sending = false;
                match s.pending_final.take() {
                    Some(text) => Action::Settle(text),
                    None => Action::Stop,
                }
            } else {
                Action::Send
            }
        };
        match action {
            Action::Stop => false,
            Action::Settle(text) => {
                self.stop_typing(false);
                self.settle(room, None, &text).await;
                false
            }
            Action::Send => {
                let outcome = match event_id {
                    Some(event_id) => self
                        .client
                        .edit(room, event_id, text, false)
                        .await
                        .map(|()| None),
                    None => self.client.send_plain(room, text).await.map(Some),
                };
                if let Err(e) = &outcome {
                    eprintln!("matrix: stream: {e}");
                }
                // Record the outcome only on the stream this push belongs
                // to: a stale send must not seed the next turn's draft.
                let record = {
                    let mut s = self.stream.lock().unwrap_or_else(|e| e.into_inner());
                    if s.epoch != epoch {
                        None
                    } else {
                        s.sending = false;
                        s.last_ms = ka_agent_core::now_ms();
                        if outcome.is_ok() {
                            s.pushed_len = text.len();
                        }
                        if let Ok(Some(event_id)) = &outcome {
                            s.event_id = Some(event_id.clone());
                        }
                        Some((s.pending_final.take(), s.event_id.clone()))
                    }
                };
                match record {
                    // A newer turn owns the stream; this send changed nothing.
                    None => false,
                    Some((Some(final_text), event_id)) => {
                        // The turn settled while this send was in flight:
                        // settle now that the draft id is known.
                        self.stop_typing(false);
                        self.settle(room, event_id.as_deref(), &final_text).await;
                        false
                    }
                    Some((None, _)) => true,
                }
            }
        }
    }

    /// Deliver a settled turn's final text: edit the streamed draft in
    /// place; with no draft (or when the homeserver refuses the edit) post
    /// the whole text as its own message, so the answer is never left
    /// truncated. Clears the typing indicator in `room` last.
    async fn settle(&self, room: &str, event_id: Option<&str>, text: &str) {
        let edited = match event_id {
            Some(event_id) => match self.client.edit(room, event_id, text, true).await {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("matrix: final edit: {e}");
                    false
                }
            },
            None => false,
        };
        if !edited {
            let _ = self.tx.send(Outbound::Text {
                room: Some(room.to_string()),
                text: text.to_string(),
            });
        }
        self.client.typing(room, &self.user, 0).await;
    }

    /// The turn settled: stop the stream and say how its final text is
    /// delivered. A message that was streamed is edited in place.
    fn settle_stream(self: &Arc<Self>, text: &str) -> Settlement {
        let current_room = self.room();
        let decision = {
            let mut s = self.stream.lock().unwrap_or_else(|e| e.into_inner());
            s.active = false;
            match s.event_id.take() {
                Some(event_id) => match s.room.clone().or(current_room) {
                    Some(room) => Settlement::Edit { event_id, room },
                    None => {
                        s.event_id = Some(event_id);
                        Settlement::Message
                    }
                },
                None if s.sending => {
                    s.pending_final = Some(text.to_string());
                    Settlement::Deferred
                }
                None => Settlement::Message,
            }
        };
        // `notify_one` keeps a permit: a wakeup racing the pump's own
        // `notified()` is never lost (`notify_waiters` drops it).
        self.wake.notify_one();
        decision
    }

    /// Deliver a settlement as text: the edit is spawned here; `false` for
    /// `Message` — the caller sends the text as its own message.
    fn deliver(self: &Arc<Self>, settlement: Settlement, text: &str) -> bool {
        match settlement {
            Settlement::Message => false,
            Settlement::Deferred => true,
            Settlement::Edit { event_id, room } => {
                self.stop_typing(false);
                let inner = Arc::clone(self);
                let text = text.to_string();
                tokio::spawn(async move {
                    let _gate = inner.gate.lock().await;
                    inner.settle(&room, Some(&event_id), &text).await;
                });
                true
            }
        }
    }

    /// The final chunk as text: a streamed draft is edited in place with
    /// the rendered final text (and typing stops); nothing streamed is its
    /// own message.
    fn text(self: &Arc<Self>, settlement: Settlement, text: &str) {
        if !self.deliver(settlement, text) {
            self.stop_typing(true);
            let _ = self.tx.send(Outbound::Text {
                room: None,
                text: text.to_string(),
            });
        }
    }

    /// One chunk of a settled answer (`AgentEvent::FinalChunk`). With voice
    /// out on, an answer that is this one chunk is spoken — uploaded and
    /// posted as `m.audio`, the streamed draft redacted — instead of text
    /// ([`Self::speak`]); voice out off, a later chunk of a split answer,
    /// or any speech failure delivers today's text.
    fn final_chunk(self: &Arc<Self>, index: u32, turn: &str, text: &str) {
        let inner = Arc::clone(self);
        if !self.voice_out.load(Ordering::Acquire) || !voice::Out::global().is_on() {
            inner.text(inner.settle_stream(text), text);
            return;
        }
        // Where a text chunk would land (`enqueue` sends to the current room).
        let room = self.room();
        let turn = turn.to_string();
        let text = text.to_string();
        // Both moves on the hold happen here, in `emit`'s order: chunk 1's
        // entry must be in the map before chunk 2's `emit` returns. Inside
        // the spawned task it was not, and on a loaded runner chunk 2's task
        // ran first — chunk 2 sent alone as text, then chunk 1 spoken after
        // the hold: a split answer turned into a voice note.
        let held_here = voice::opens_answer(index);
        let first = if held_here {
            let settlement = inner.settle_stream(&text);
            // A draft still being sent has no id yet to replace: it
            // settles as text, as today.
            if matches!(settlement, Settlement::Deferred) {
                inner.text(settlement, &text);
                return;
            }
            inner
                .voice_held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(turn.clone(), (text.clone(), settlement));
            None
        } else {
            // A later chunk of a split answer is text; the held first
            // chunk goes ahead of it.
            inner
                .voice_held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&turn)
        };
        tokio::spawn(async move {
            if held_here {
                tokio::time::sleep(voice::CHUNK_HOLD).await;
                // A later chunk took it: that chunk's task sends it.
                let Some((held, settlement)) = inner
                    .voice_held
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&turn)
                else {
                    return;
                };
                if let Some(room) = room
                    && inner.speak(&room, &held, &settlement).await
                {
                    return;
                }
                inner.text(settlement, &held);
                return;
            }
            if let Some((held, settlement)) = first {
                inner.text(settlement, &held);
            }
            inner.text(inner.settle_stream(&text), &text);
        });
    }

    /// Speak `text` into its room: upload it and post it as `m.audio`, and
    /// redact the streamed draft it replaces (`Edit`). `true` when it went
    /// out. A failure answers `false` — the text follows — after one Notice
    /// per daemon run names the reason ([`Self::voice_unavailable`]).
    async fn speak(self: &Arc<Self>, room: &str, text: &str, settlement: &Settlement) -> bool {
        // A streamed draft is answered where it sits.
        let room = match settlement {
            Settlement::Edit { room, .. } => room.clone(),
            _ => room.to_string(),
        };
        let spoken = match voice::Out::global().speak(&voice::speech_text(text)).await {
            Ok(bytes) => match self.client.send_audio(&room, bytes).await {
                Ok(_) => {
                    if let Settlement::Edit { event_id, .. } = settlement
                        && let Err(e) = self.client.redact(&room, event_id).await
                    {
                        eprintln!("matrix: redact the streamed draft: {e}");
                    }
                    self.client.typing(&room, &self.user, 0).await;
                    true
                }
                Err(e) => {
                    self.voice_unavailable(&room, format!("m.audio: {e}"));
                    false
                }
            },
            Err(reason) => {
                self.voice_unavailable(&room, reason);
                false
            }
        };
        if spoken {
            self.voice_noted.store(false, Ordering::Release);
        }
        spoken
    }

    /// A reply that could not be spoken: the first failure of a run posts
    /// one Notice into `room`, naming the reason; the rest of the run only
    /// logs, until a reply is spoken again.
    fn voice_unavailable(self: &Arc<Self>, room: &str, reason: String) {
        eprintln!("matrix: voice out unavailable: {reason}; replying in text");
        if self.voice_noted.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.tx.send(Outbound::Text {
            room: Some(room.to_string()),
            text: format!("voice out unavailable: {reason} — replying in text"),
        });
    }

    /// An `AgentEvent::File`: upload it and post `m.image`/`m.file`.
    fn send_file(self: &Arc<Self>, path: String, name: String, caption: String) {
        let Some(room) = self.room() else {
            eprintln!("matrix: no room for file {name}");
            return;
        };
        let client = Arc::clone(&self.client);
        tokio::spawn(async move {
            if let Err(e) = client
                .send_file(&room, std::path::Path::new(&path), &name, &caption)
                .await
            {
                eprintln!("matrix: send file {name}: {e}");
            }
        });
    }
}

/// Whether the turn's source is a scheduled job (silent while running,
/// delivered once at the end).
fn is_scheduled(source: &str) -> bool {
    source == "cron" || source.starts_with("cron:") || source == "briefing"
}

impl Surface for MatrixSurface {
    fn emit(&self, env: &Envelope) {
        match &env.ev {
            AgentEvent::TurnStarted { turn, source } => {
                self.inner
                    .start(turn, is_scheduled(source), self.inner.room_for(env))
            }
            // Streamed assistant text: the draft message + throttled edits.
            AgentEvent::Delta { text } => self.inner.push_delta(text),
            // In-turn progress: never sent (the journal keeps them).
            AgentEvent::Note { .. } => {}
            AgentEvent::Notice { text } => self.enqueue_for(env, text),
            AgentEvent::Approval {
                id,
                question,
                expires_at_ms,
                ..
            } => {
                let left = (expires_at_ms - ka_agent_core::now_ms()).max(0);
                let text = format!(
                    "approval {} — {}\n\nexpires in {}\n/y to allow · /n to deny\nreact ✅ to allow · ❌ to deny",
                    ka_agent_core::ids::short_id(id),
                    question,
                    commands::fmt_interval(left)
                );
                self.enqueue_card(env, id, &text);
            }
            AgentEvent::ApprovalSettled { id, status } => {
                self.forget_approval(id);
                self.enqueue_for(
                    env,
                    &format!("approval {} → {status}", ka_agent_core::ids::short_id(id)),
                );
            }
            // The final chunk: a streamed draft is edited in place, else
            // the chunk is its own message — or, with voice out on, a
            // one-chunk answer is spoken instead.
            AgentEvent::FinalChunk {
                index, turn, text, ..
            } => {
                self.inner.final_chunk(*index, turn, text);
            }
            AgentEvent::Error {
                class,
                message,
                retryable,
            } => {
                self.inner.stop_typing(true);
                // The same card as Telegram in plain form, with the
                // Telegram-only button hints replaced by the text
                // command (Matrix has no callback buttons).
                let card = crate::errfmt::friendly_error(class, message);
                let mut text = card
                    .plain()
                    .replace("tap ↻ Retry in a minute", "/retry re-sends it in a minute")
                    .replace(
                        "↻ Retry once you're back online",
                        "/retry re-sends it once you're back online",
                    );
                if ka_agent_core::retry::retry_offered(class, *retryable) {
                    text.push_str("\n/retry re-sends it");
                }
                self.enqueue_for(env, &text);
            }
            // A file for the operator: uploaded and posted as media.
            AgentEvent::File {
                path,
                name,
                caption,
            } => self
                .inner
                .send_file(path.clone(), name.clone(), caption.clone()),
            // Cost and token counts live in `/status`; nothing is posted.
            AgentEvent::TurnFinished { .. } => {
                self.inner.stop_typing(true);
            }
            // Session state changes are not posted (pauses arrive as
            // notices).
            AgentEvent::Session { .. } => {}
            AgentEvent::MemoryProposal { id, text } => {
                let short = ka_agent_core::ids::short_id(id);
                self.enqueue_for(
                    env,
                    &format!(
                        "💡 remember this? {text}\n   /memory accept {short} · /memory reject {short}"
                    ),
                );
            }
            // Reasoning, tool structure and plans are not drawn on Matrix.
            AgentEvent::Thought { .. }
            | AgentEvent::ToolStarted { .. }
            | AgentEvent::ToolFinished { .. }
            | AgentEvent::Plan { .. }
            | AgentEvent::Context { .. }
            | AgentEvent::Compacting { .. }
            | AgentEvent::Inbound { .. } => {}
            // A fired reminder is its own notification, never a model turn.
            AgentEvent::Reminder { text, .. } => self.enqueue_for(env, &format!("⏰ {text}")),
            // Later steps wire these to real deliveries.
            AgentEvent::CronFinished { .. }
            | AgentEvent::Queue { .. }
            | AgentEvent::Settings { .. }
            | AgentEvent::SkillProposal { .. } => {}
            // Per-connection events never reach a broadcast surface.
            AgentEvent::Hello { .. } | AgentEvent::Reply { .. } => {}
        }
    }
}

/// Record a card's event id (bounded); the reaction handler resolves it.
fn record_card(cards: &Mutex<VecDeque<(String, String)>>, event_id: String, id: String) {
    let mut cards = cards.lock().unwrap_or_else(|e| e.into_inner());
    while cards.len() >= CARD_CAP {
        cards.pop_front();
    }
    cards.push_back((event_id, id));
}

/// The sender task: sends each queued message to the current room right
/// away; with no room known yet, messages wait (bounded) until one is set.
pub(super) async fn sender_loop(
    client: Arc<Client>,
    room: Arc<Mutex<Option<String>>>,
    room_known: Arc<Notify>,
    cards: Arc<Mutex<VecDeque<(String, String)>>>,
    mut rx: mpsc::UnboundedReceiver<Outbound>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backlog: VecDeque<Outbound> = VecDeque::new();
    let push = |backlog: &mut VecDeque<Outbound>, item: Outbound| {
        if backlog.len() >= super::BACKLOG_CAP {
            backlog.pop_front();
            eprintln!("matrix: no room known yet; dropped the oldest queued message");
        }
        backlog.push_back(item);
    };
    loop {
        let mut stop = false;
        tokio::select! {
            _ = shutdown.changed() => stop = true,
            msg = rx.recv() => match msg {
                Some(item) => push(&mut backlog, item),
                None => stop = true,
            },
            _ = room_known.notified() => {}
        }
        if stop {
            // Best effort: whatever is already queued still goes out.
            while let Ok(item) = rx.try_recv() {
                push(&mut backlog, item);
            }
        }
        let current = room.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(r) = current {
            while let Some(item) = backlog.pop_front() {
                match item {
                    Outbound::Text { room, text } => {
                        client
                            .send_split(room.as_deref().unwrap_or(&r), &text)
                            .await
                    }
                    Outbound::Card { room, id, text } => {
                        match client.send(room.as_deref().unwrap_or(&r), &text).await {
                            Ok(event_id) => record_card(&cards, event_id, id),
                            Err(e) => eprintln!("matrix: card: {e}"),
                        }
                    }
                }
            }
        }
        if stop {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{AgentEvent, Envelope, MatrixConfig, MatrixSurface, Surface};

    #[tokio::test]
    async fn the_voice_hold_is_claimed_in_emit_order() {
        let _out = crate::voice::TEST_OUT_LOCK.lock().await;
        crate::voice::Out::global().sync_config(Some(&ka_agent_core::Voice {
            provider: "local".into(),
            base_url: Some("http://127.0.0.1:9".into()),
            model: Some("m".into()),
            out: true,
            out_model: Some("tts-x".into()),
            out_voice: Some("Ann".into()),
        }));
        let surface = MatrixSurface::new(
            MatrixConfig {
                homeserver: "http://127.0.0.1:9".into(),
                user_id: "@bot:x".into(),
                token: "tok-voice-hold".into(),
                transcriber: None,
            },
            Some("!room:x".into()),
        );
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
                Some("matrix:42"),
            )
        };
        // No await between the two emits: nothing yields to chunk 1's
        // spawned task, which is how chunk 2's task used to run first —
        // chunk 2 sent alone, chunk 1 spoken as audio.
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
    }
}

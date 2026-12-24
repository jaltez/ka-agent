# Matrix channel + identity linking contract (Phase 6)

## Identities (SEED.md §8.1)

One daemon; every linked identity acts as a **role** (ADR-0002: `admin` is
the operator, other roles are subjects with their own session, memory and
toolset). The `identities` table links channel identities and their role:

```
$ ka-agent identity link telegram 12345
$ ka-agent identity link matrix @javier:example.org
$ ka-agent identity list
  telegram:12345            via cli              at 12:01
  matrix:@javier:…          via cli              at 12:02
```

- Pairing is **CLI-only** and audited (`identity.link`, `identity.unlink`).
- Every channel gates inbound traffic on this table: `telegram:<uid>`,
  `matrix:<user_id>`. Anything else is audited
  (`telegram.unauthorized`, `matrix.unauthorized`) and **never answered**.
- The legacy `[telegram] allow_user_ids` is a deprecated migration source:
  the daemon links each entry at startup (provenance `config-migration`,
  idempotent) and tells the operator to remove the key.
- Unlinking is immediate policy; a channel stops answering that identity on
  the next message.

## The channel trait (`channels::Channel`)

`fn name() -> &'static str` + `fn run(shutdown) -> boxed future`. Telegram
and Matrix implement it; the daemon spawns one task per enabled channel over
the same runtime and store. Outbound runtime traffic (notes, answers,
approval cards, errors) fans out through `MultiSurface` to every enabled
channel surface, so the operator sees it wherever they are; each channel
also sends its own direct command replies through its transport.

Command semantics are shared (`channels::commands`): every channel parses
the same `/commands` — including `/y`/`/n` text approvals — and returns the
same replies. Only the transport differs.

## Matrix (CS API v3 subset)

Config:

```toml
[matrix]
enabled = true
homeserver = "http://127.0.0.1:8008"   # local reverse proxy or homeserver
user_id = "@ka-agent:example.org"      # the bot account; own events skipped
token_secret = "matrix.access_token"   # KA_AGENT_SECRET_MATRIX_ACCESS_TOKEN
                                        # or <data>/secrets/matrix.access_token
```

- **Inbound**: `GET /_matrix/client/v3/sync?timeout=25000&since=…` long-poll
  (milliseconds, matching `SYNC_TIMEOUT_SECS = 25`);
  `m.room.message` events from joined rooms. `next_batch` persists to
  `meta["matrix.next_batch"]` **after** dispatch — at-least-once with
  token dedupe, mirroring the Telegram offset. A crash between the two
  replays the event.
- **Outbound**: `PUT …/rooms/<id>/send/m.room.message/<txn>`; replies go to
  the room **the sender** last wrote from (one room per linked identity);
  admin-only events (approval cards, memory proposals) go to the admin's
  room. Bodies over 3500 bytes split on
  newline boundaries.
- **Streaming**: on an operator turn the reply streams as one message
  edited in place. All thresholds count **bytes** (`String::len`), not
  characters. The first draft is sent once 80 bytes accumulated or 2 s
  passed since the first delta; further `m.replace` edits
  (`m.new_content` + `m.relates_to: {rel_type: "m.replace", event_id}`)
  follow every 2 s with at least 80 new bytes. The final edit carries the
  shared renderer's `formatted_body` (HTML). Scheduled turns (`cron`,
  `briefing`) are not streamed: their text arrives once, at the end.
  A failed draft send backs off one interval instead of retrying in a
  tight loop. If the final chunk lands while the first draft is still in
  flight, settlement waits for that send's event id and edits the draft
  (never a second message); if the homeserver refuses the final edit, the
  full text is posted as its own message so the answer is not truncated.
- **Voice out** (`voice.out`, default off): with `[voice]` configured, a
  settled answer that is **one** final chunk is spoken instead of posted
  as text — the provider, key, speech model, voice and plain-text input
  are `telegram.md`'s (Voice out). The Opus bytes go through the file
  path (`POST /_matrix/media/v3/upload`, `reply.ogg`, `audio/ogg`) and
  are posted as `m.audio` (`body` and `filename` `reply.ogg`, `url`,
  `info.size`, `info.mimetype`) in the room the text would land in; a
  draft that streamed is redacted once the audio is up
  (`PUT …/rooms/<id>/redact/<event>/<txn>`), so the answer is not
  doubled. A draft whose first send is still in flight settles as text,
  as without voice out. The same answers stay text as on Telegram (a
  split answer, anything that is not a final chunk, any failure), with
  the same one Notice per daemon run (`voice out unavailable: <reason> —
  replying in text`).
- **Room pinning**: the first send pins the turn to one room; its edits,
  final edit and typing stay there even if the operator writes from another
  linked room meanwhile.
- **Typing**: `PUT …/rooms/<id>/typing/<user>` with `timeout: 30000` when an
  operator turn starts, refreshed while it runs; finishing the turn
  (`TurnFinished`) and the final delivery clear it (`timeout: 0`) in the
  pinned room.
- **Reminders**: `AgentEvent::Reminder` is posted as its own message,
  `⏰ <text>` (the same prefix the console and terminal use).
- **Errors**: engine errors render as the plain form of the shared
  error card (`errfmt::friendly_error`: `emoji title`, one explanation
  line, one remedy hint, and the first 300 characters of the raw
  message) — the same mapping Telegram's HTML card uses, without the
  `<code>` wrapping. A retryable error (or `rate_limit`, `network`,
  `overflow`) appends `/retry re-sends it` (Matrix has no callback
  buttons, so the retry affordance is the text command).
- **Attachments in**: `m.image`/`m.file`/`m.video` download through
  `/_matrix/client/v1/media/download/<server>/<id>` (falling back to
  `/_matrix/media/v3/download/…` on 404) into `<workspace>/attachments/`,
  and the room gets the `@attachments/<file>` reference to paste back.
  The operator's `body` is the filename when usable; otherwise one is
  minted from the message type and mxc id. Both are sanitized
  (`[A-Za-z0-9._-]`, no leading dot, ≤ 64 bytes), so an mxc id tail cannot
  steer the write outside the inbox; collisions get a `-N` suffix and are
  created exclusively (never overwrite, even for concurrent saves). In a
  private conversation (`/new private`) media lands under
  `attachments/.private-<short-id>/` instead, destroyed when the
  conversation ends (see `telegram.md` and `memory.md`).
- **Attachments out**: `AgentEvent::File` uploads via
  `POST /_matrix/media/v3/upload` and posts `m.image`/`m.file` with the
  caption as the body. The 50 MB size limit is checked from the file's
  metadata before it is read; the caption is capped to one message body
  (3500 bytes — media bodies cannot split like a reply).
- **HTTP**: the client speaks plain HTTP/1.1 — point `homeserver` at a local
  homeserver or your TLS-terminating reverse proxy; it does not do TLS
  itself.
- **Approvals**: text commands (`/y`, `/n`) and a ✅/❌ `m.annotation`
  reaction on the card message (a bounded event-id → approval map resolves
  it). Both decide through the same runtime call.

## Isolation and parity (exit criteria)

- `apps/ka-agent/tests/isolation_e2e.rs`: instance A works (turn, memory,
  grant); instance B — separate data root — sees no episode, no grant, no
  identity, no memory row of A's. Nothing crosses.
- `apps/ka-agent/tests/matrix_e2e.rs`: the same suite shape as Telegram —
  scripted turn + `next_batch` persistence across restart, ask-mode
  approval round-trip over `/y`, unlinked sender ignored and audited while
  the linked operator is served.

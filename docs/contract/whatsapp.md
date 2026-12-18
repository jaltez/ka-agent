# WhatsApp channel (wacli linked device) contract

Status: v0.19. WhatsApp is the operator's **own account**, linked as a
second device (like WhatsApp Web) through [`wacli`](https://github.com/openclaw/wacli)
(MIT). The assistant lives in the **self-chat** ("Message yourself") and
nowhere else.

## Model

- wacli pairs as a linked WhatsApp Web device. There is no bot, no second
  number, no business API: every message the daemon can see is the
  operator's own human correspondence.
- The assistant answers **only** messages whose `Chat` is the linked JID
  (the self-chat). Every other chat — one-to-one, groups, channels,
  statuses — is **never answered, never logged (content), never turned
  into a transcript**, and is dropped before any field other than `Chat`
  is parsed.
- A self-chat message is a turn whatever `FromMe` says: a message sent
  from the phone carries `FromMe: true`.
- The linked JID comes from `wacli --store DIR auth status --json`
  (`data.linked_jid`) at channel start. Unauthenticated, a missing
  binary or a missing store leaves the channel down; `status` and
  `doctor` say `run ka-agent pair whatsapp` (or name the install).
- One identity: the operator. Sources are stamped
  `whatsapp:<linked JID>` and resolve to the operator principal; there is
  no pairing code, no `identities` row and no `--role`.

## Config (`[whatsapp]`, applies on restart)

| Key | Default | Meaning |
|---|---|---|
| `whatsapp.enabled` | `false` | Start the channel (`ka-agent pair whatsapp` links first). |
| `whatsapp.binary` | `wacli` | The wacli binary (PATH name or absolute path). |
| `whatsapp.store` | unset → `<data>/whatsapp` | wacli's store directory. |
| `whatsapp.download_media` | `false` | Let the sync child download inbound media. |

The webhook shared secret is **not** a config key: it is generated per
install (32 random bytes, hex) and kept in the secret store as
`wacli.webhook` (a `0600` file under `<data>/secrets/`).

The channel needs the web panel's loopback port (`[web]`); with the panel
off it stays down and `status` says so.

## Ingress

The daemon runs, as a supervised child:

```
wacli --store DIR sync --follow --events \
  --webhook http://127.0.0.1:<web port>/api/whatsapp/wacli \
  --webhook-secret <secret> --webhook-allow-private --webhook-events message \
  --max-messages 250000 --max-db-size 2GB [--download-media]
```

- stdin and stdout are closed; stderr carries NDJSON lifecycle events
  only (every live message goes to the webhook, never to stderr).
- Started, watched and restarted with backoff (1 s, doubling, 60 s cap)
  on any exit while the daemon runs; killed with its whole process tree
  on daemon stop. Its pid is recorded in the `whatsapp.sync_pid` meta key
  while it runs (`doctor` reads it).
- `--webhook-allow-private` is required: wacli's safe HTTP client refuses
  loopback otherwise. `--max-messages`/`--max-db-size` are wacli's
  documented store caps (`docs/sync.md`: total messages; `wacli.db` plus
  sidecars). Reaching a cap makes `sync` exit, which the channel reports
  as `sync exited (…); restarting` and restarts with backoff.
- One writer per store: while the child runs, sends are delegated to it
  by wacli over the store's `.send.sock`; the daemon never opens the
  store's databases itself.

`POST /api/whatsapp/wacli` (the web server) accepts **loopback peers
only** and:

1. verifies `X-Wacli-Signature: sha256=<hex HMAC-SHA256(secret, raw body)>`
   with a constant-time compare; anything else is **403** and no turn;
2. deserializes `Chat` alone and drops any non-self chat (200, nothing
   read, nothing logged);
3. drops anything that is not a message event (receipts, presence), has
   no `ID`, was stamped before channel start minus 15 minutes (the
   offline backlog a connect replays is history, not a turn), was seen
   before (`ID`, bounded set), or is one of the daemon's own sends
   echoed back (the ids `send` returned, bounded set);
4. hands the rest to the channel as a turn through the same intake as
   every channel (`commands::route`, then `handle_message`), source
   `whatsapp:<linked JID>`.

While the channel is down the route answers 503 (wacli warns and moves
on; it does not retry).

Inbound media: the webhook carries `Media` (`Type`, `Caption`,
`Filename`, `MimeType`, `FileLength`) and never the bytes. The channel
fetches them with `wacli --read-only media download --chat JID --id ID
--output PATH` (the cached copy a `--download-media` child kept — the
running sync holds the store lock, so without `download_media` the fetch
fails) and saves the file as a workspace attachment. Either way the turn
is the caption plus `[attachment saved: @<path> — <kind> <name>]` or
`[attachment not read: …]`.

## Egress

- Text: `wacli --store DIR send text --to JID --message TEXT --allow-self
  --no-preview --json`; files: `send file --to JID --file PATH --as
  document|image|audio [--filename N] [--caption T] --json`. One child
  process per send, `--json` parsed; a non-zero exit or `sent != true`
  is a failed delivery: the outbox chunk is marked `failed` and
  redelivered by the channel's retry pass (every 30 s while connected,
  and at start), like Telegram's.
- `--allow-self`: wacli refuses the linked account's own JID by default
  and warns that WhatsApp may acknowledge a self-DM without delivering
  it — `sent: true` means accepted, not delivered. `--no-preview`: an
  answer is sent as typed, without fetching the first URL in it.
- Streaming drafts are impossible. The settled answer is sent once,
  chunked at 4 000 chars (WhatsApp caps near 65 536) on paragraph, line
  or space boundaries. One sender task drains the queue in order with a
  short gap (wacli warns on sends closer than 5 s).
- Approval cards are text with `/y <id>` / `/n <id>`; `always` and
  `session` grants are refused from this channel like from a phone.
- The surface delivers the self-chat's own turns, the operator's local
  turns (terminal, CLI, cron, the briefing: notices, reminders, approval
  cards, files) and never another channel's sender.
- Nothing is sent while the channel is down (not linked, logged out):
  there is no chat to send to.

## Health

| stderr event | Channel health |
|---|---|
| `connected` | ok |
| `reconnecting`, `disconnected`, `stale`, `stream_replaced` | degraded, with the word |
| `error` | degraded, `error: <message>` |
| `logged_out` | the child is killed, the channel stops (no restart), one Notice, status `logged out: run ka-agent pair whatsapp` |
| `warning` and anything not JSON | ignored (warnings name other chats' undecryptable messages) |

`logged_out` and "not linked" both end with: link again
(`ka-agent pair whatsapp`) and restart the daemon.

## Pairing

`ka-agent pair whatsapp` runs `wacli --store DIR auth` with the terminal
passed through (wacli draws its own QR; the operator scans it under
Linked devices), waits for exit 0, asks before writing
`whatsapp.enabled = true` through the config-set path, then sends one
greeting to the self-chat. A missing wacli names the install:
<https://github.com/openclaw/wacli/releases>. `--role` is refused: the
channel has one identity, the operator.

## Privacy

wacli mirrors the account's recent history (about three months by
default) into its store. The store lives under `<data>/whatsapp` with
mode `0700`, is capped by `--max-messages`/`--max-db-size`, and is read
by the daemon only through wacli's own commands. Nothing from a
non-self chat reaches the daemon: not a log line, not an audit row, not
a turn. `doctor` warns when the store is readable by others.

## Non-goals

Group chats, other people's chats, multi-user, voice calls.

# Admin socket protocol — M2

Status: implemented, 2026-10-15. The daemon (`ka-agent run`) always binds one
admin unix socket; it is the local, privileged control plane (SEED.md §5.1:
policy changes are CLI-only).

## Endpoint

- Path: `<KA_AGENT_DATA_DIR-or-default>/admin.sock`
- Permissions: `0600`, owner = the daemon user. A stale socket file is removed
  at startup.
- One request per connection; newline-delimited JSON (the line is capped at
  8 KiB — an oversized request closes the connection); connection: close.

## Authentication

`SO_PEERCRED` via `UnixStream::peer_cred()`: the connecting process's uid
must equal the daemon's uid, otherwise the reply is `{"error":"forbidden"}`
and the connection closes. (Combined with the 0600 mode this is same-user
only.)

## Operations

| op | request | reply |
|---|---|---|
| status | `{"op":"command","text":"/approvals"}` runs one router command in the
daemon and returns its reply (`{"ok":true,"reply":"…"}`) — this is what
`ka-agent approvals` drives; `{"op":"status"}` | `{"ok":true,"session":"sess_…","status":"Idle","strand":"s…"\|null,"budget_usd":0.0,"budget_tokens":0,"crashes":0,"queue":0}` |
| — | anything else | `{"error":"unknown op"}` |
| — | invalid JSON | `{"error":"bad json"}` |

`ka-agent status` is the reference client (3 s timeout; friendly hint when the
daemon is not running).

## Resuming

`attach` takes the last seq the client saw as `since` (0 is live only); the
web `/events` takes it as `Last-Event-ID`. Both follow one rule:

- A seq never names two envelopes. A fresh data root counts from 1, and
  every later start of the same root leases the next block of seqs from the
  store (`meta` key `seq_base`), so a seq saved before a restart cannot be
  mistaken for one of the new start.
- The daemon replays what it still holds, the last 256 envelopes after
  `since`, oldest first. Everything else the client missed is one
  `(missed events)` notice (seq 0) before the live stream: a `seq` older
  than that, one from an earlier start, or one ahead of the newest envelope.
- A client resets its saved seq on a seq-0 notice and keeps reading: what
  follows is new.
- A client that stops reading is lagged, never buffered without bound. An
  attached terminal may have 256 lines waiting and a web stream 1024
  envelopes; past that it receives `(missed N events)` when it reads again.

## Deliberately absent

No write operations over the socket in M2: pairing, grants, budget overrides
and policy changes stay on the local CLI/file plane by design; nothing here
can approve, prompt or reconfigure the engine.

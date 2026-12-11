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

One request, one reply, then the connection closes — `attach` excepted:
it stays open as a stream.

| op | request | reply |
|---|---|---|
| status | `{"op":"status"}` — the operator's full status report (what `/status` renders from) | `{"ok":true,"report":{…}}` |
| command | `{"op":"command","text":"/approvals"}` — one router command, run in the daemon as the operator; what `ka-agent approvals` drives | `{"ok":true,"reply":"…"}` (`""` when the command is silent); `{"error":"not a command"}` for free text |
| say | `{"op":"say","text":"…"}` — one line as typed on a chat, submitted as the context's source (`web:<user>` at the panel's `POST /op`): a router command answers this client, anything else is the model's to answer | `{"ok":true,"reply":"…"}` for a command (`""` when it is silent); `{"ok":true}` once the model has the message; `{"error":"say needs a text"}` for an empty line, `{"error":"…"}` when the turn could not start |
| history | `{"op":"history","limit":20}` — the actor's last turns, oldest first: what a chat shows on arrival (`limit` defaults to 20, 100 at most) | `{"ok":true,"turns":[{"id","inbound","answer","created_ms","stop"}]}` |
| notify | `{"op":"notify","text":"…"}` — a notice on every surface, no model turn (`ka-agent notify`) | `{"ok":true}`; `{"error":"notify needs a text"}` |
| ask | `{"op":"ask","text":"…","background":false,"wait":false}` — a message through the normal ingest path (`cli` / `cli-bg` source); with `wait` the reply is held until the turn settles (`ka-agent ask`) | `{"error":"…"}` when refused; `{"ok":true,"queued":<n>}` when only queued; with `wait`, `{"ok","queued","stop","reply"}` — `ok:false` and `stop` name a failed, stopped or interrupted turn, or a `timeout` |
| reload | `{"op":"reload","restart_worker":false}` — re-read the config file and apply it live; what `ka-agent config set`, `ka-agent model` and `ka-agent secret set` drive | `{"ok":true,"report":{…}}`, or `{"error":"…"}` with the parse error |
| shutdown | `{"op":"shutdown"}` — graceful stop; the process exits 0 and the service manager brings it back (`ka-agent restart`) | `{"ok":true,"shutting_down":true}` |
| tool_list | `{"op":"tool_list","user":"<name>"}` — the daemon's tool list as that user (the `__mcp` relay) | `{"ok":true,"tools":[…]}` |
| tool_call | `{"op":"tool_call","name","args","user"}` — run one tool as that user | `{"ok":true,"text":"…","is_error":false}` |
| attach | `{"op":"attach","since":N}` — the live event stream for a terminal (`ka-agent chat` attached to the daemon), replaying from `since` | a stream of envelopes, then live |
| — | anything else | `{"error":"unknown op"}` |
| — | invalid JSON | `{"error":"bad json"}` |

`ka-agent status` is the reference client (3 s timeout; friendly hint when the
daemon is not running).

The operations are written once, in `ka_agent_channels::ops`, and every
transport calls them: this endpoint serves all of them; the local chat's own
stream runs `say` and `status` on them; the web panel serves every session
its own `status`, `say` and `history` at `POST /op` (an admin session adds
`command`), and the same at `POST /v1/op` for a program holding an app token
(with the token's user and `app:<user>` source); `notify` and `ask` are at
`/api/notify` and `/api/ask` with the bearer token.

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

Nothing here changes policy: pairing, grants, budget overrides and role
changes stay on the local CLI/file plane by design. `command` runs a router
command, so it can do exactly what the operator could type in the terminal
— approve an ask, switch the model, start a private session — and no more;
`tool_call` runs under the named user's role and grants, never above them.

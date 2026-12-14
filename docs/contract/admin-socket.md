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
| users | `{"op":"users"}` — every account with role, state, quota, groups and identity count, the group names and the invites | `{"ok":true,"report":{"users":[{"username","display_name","role","disabled","quota_daily_usd","password","groups","identity_count","created_ms"}],"groups":[…],"invites":[{"role","groups","expires_ms","used"}]}}` |
| groups | `{"op":"groups"}` — every group with its members and the knowledge bases it reads | `{"ok":true,"groups":[{"name","models_allow","models_default","members","kbs"}]}` |
| user_invite | `{"op":"user_invite","role":"member","groups":["dev"]}` — a one-time code (24 h); an empty role is `member` | `{"ok":true,"invite":{"code","role","groups","expires_ms"}}`; `{"error":"invite not stored: …"}` |
| user_edit | `{"op":"user_edit","username":"ana","role":"member","quota":"2.5","groups":["dev"]}` — role, quota and membership in one write; an empty `role` keeps it, an empty `quota` clears the cap | `{"ok":true}`; `{"error":"…"}` in the panel's wording |
| user_disable · user_enable | `{"op":"user_disable","username":"ana"}` — disable clears the sessions and pauses the crons; enable resumes them | `{"ok":true,"note":"…"}`; `{"error":"…"}` |
| user_reset | `{"op":"user_reset","username":"ana"}` — clear the password, drop the sessions, mint a reset code that only reopens that account | `{"ok":true,"invite":{"code",…}}` |
| user_export | `{"op":"user_export","username":"ana"}` — a tar of the account's trees under `backups/` | `{"ok":true,"path":"…"}`; `{"error":"no data directory for ana"}` |
| user_purge | `{"op":"user_purge","username":"ana","confirm":"ana"}` — delete the data trees; the account row and its audit rows stay | `{"ok":true,"note":"…"}`; `{"error":"type the username to confirm"}` |
| group_save | `{"op":"group_save","name":"dev","models_allow":["anthropic/*"],"models_default":"","members":["ana"]}` — upsert the policy; `members` absent leaves membership alone, present replaces it | `{"ok":true}`; `{"ok":true,"warning":"no account is named …"}`; `{"error":"…"}` |
| group_delete | `{"op":"group_delete","name":"dev"}` | `{"ok":true}`; `{"error":"no group named dev"}` |
| knowledge | `{"op":"knowledge"}` — every KB with its owner, sharing groups and documents | `{"ok":true,"kbs":[{"name","display_name","owner","access":[…],"docs":[{"path","title","bytes","source"}]}]}` |
| kb_create | `{"op":"kb_create","name":"handbook","display_name":"Team handbook","groups":["dev"]}` | `{"ok":true}`; `{"error":"kb name: lowercase word"}`; `{"error":"that KB already exists"}` |
| kb_access | `{"op":"kb_access","kb":"handbook","groups":["dev"]}` — replace the sharing groups | `{"ok":true}` |
| kb_remove | `{"op":"kb_remove","kb":"handbook","path":"plan/q3.md"}` — one document; without `path`, the whole KB | `{"ok":true,"removed":"doc"}` or `{"ok":true,"removed":"kb"}`; `{"error":"no knowledge base named handbook"}` / `{"error":"no document plan/q3.md in handbook"}` |
| kb_put | `{"op":"kb_put","kb":"handbook","path":"plan/q3.md","title":"Q3 plan","content":"…"}` — one text document (≤ 10 MiB) | `{"ok":true}`; `{"error":"no content — paste the document text in \`content\`"}`; `{"error":"a document needs a path"}`; `{"error":"document exceeds 10 MiB"}` |
| agents | `{"op":"agents"}` — the shared agents the caller can see, with their level, grants and edit rights | `{"ok":true,"agents":[{"name","owner","level","model","persona","skills","kbs","grants","can_edit","can_delete"}]}` |
| agent_create | `{"op":"agent_create","name":"reviewer","persona":"…","model":"","skills":["review"],"kbs":["handbook"],"group":"dev"}` — owned by the caller, shared with one group as viewer | `{"ok":true}`; `{"error":"agent name: lowercase word"}` |
| agent_save | `{"op":"agent_save","name":"reviewer","persona":"…","model":"","skills":[…],"kbs":[…]}` — editor or owner | `{"ok":true}`; `{"error":"no access to that agent"}`; `{"error":"viewers cannot edit an agent"}` |
| agent_delete | `{"op":"agent_delete","name":"reviewer"}` — owner only | `{"ok":true}`; `{"error":"only an owner can delete an agent"}` |
| config | `{"op":"config"}` — every registered key with its type (`bool`, `int` with bounds, `float`, `enum` with options, `list`, `string`, `table`), apply timing, default, current value and whether it is editable here; the file's text; why it does not parse; the `stamp` a save carries | `{"ok":true,"config":{"path","keys":[{"path","doc","kind":{"kind",…},"apply","default","current","web"}],"raw","problem","stamp"}}` |
| config_set | `{"op":"config_set","stamp":"...","values":{"budgets.daily_usd":1.5}}` - every value is validated first (a refusal writes nothing); only the keys that changed are written and reloaded live; a `stamp` older than the file is refused | `{"ok":true,"saved":{"applied":["budgets.daily_usd = 1.5"],"errors":[],"unchanged":false,"restart_required":[]}}`; `{"error":"refused, nothing was written: budgets.daily_usd: must be a number >= 0"}`; `{"error":"the config changed since this page was loaded - ..."}`; `{"error":"nope: not an editable key"}` |
| status_view | `{"op":"status_view"}` - the report the `/status` page renders, plus the cards' extras: the account and role it belongs to, the session's model and effort, the enabled channels, the worker's stderr tail and the tool count | `{"ok":true,"status":{"report":{...},"username","role","model","effort","channels":["telegram"],"worker_stderr":[...],"tools":3}}` |
| model | `{"op":"model"}` - the `/models` page's view: the session's model, where its key stands, the mode and its choices, the effort and its levels, the persona text, the catalog with the current provider marked, and the groups' model policies | `{"ok":true,"model":{"model","key":{"state":"present"\|"missing"\|"keyless"\|"none"\|"error",...},"mode","modes":[{"name","description"}],"effort","efforts":["off","low","medium","high","max"],"persona","current","providers":[{"name","note","models":[...],"current"}],"groups":[{"name","models_allow":[...],"models_default":null}]}}` |
| model_set | `{"op":"model_set","selector":"anthropic/claude-sonnet-5"}` - validated against the catalog; the operator's choice persists to the config, a subject's switches this session inside their allowlist | `{"ok":true,"id":"anthropic/claude-sonnet-5"}`; `{"error":"..."}` for a selector the catalog does not know or the caller may not use |
| model_mode | `{"op":"model_mode","mode":"readonly"}` - persisted and applied to a live worker; a channel source may only get stricter | `{"ok":true,"mode":"readonly"}`; `{"error":"..."}` for an unknown mode |
| model_effort | `{"op":"model_effort","level":"low"}` - session-scoped ("" clears it, the model's own default); it resets with every `/new` | `{"ok":true,"reply":"..."}`; `{"error":"..."}` for an unknown level |
| persona_set | `{"op":"persona_set","text":"# Ka\n..."}` - writes the persona and recompiles IDENTITY.md for every role's engine home | `{"ok":true}`; `{"error":"..."}` when the memory store refuses the text |
| queue | `{"op":"queue"}` - the messages waiting for the next turn | `{"ok":true,"queue":[{"id","source","text"}]}` |
| queue_remove | `{"op":"queue_remove","id":"<id prefix>"}` | `{"ok":true,"removed":true}`; `{"ok":true,"removed":false}` for no match |
| queue_clear | `{"op":"queue_clear"}` | `{"ok":true,"cleared":2}` |
| tasks | `{"op":"tasks"}` - scheduled prompts, reminders, watchers and triggers; `next` is already described, a webhook carries its lane URL and whether its secret is set; a job with a task contract carries its clauses in one line | `{"ok":true,"tasks":[{"id","kind","label","role","tools":[...],"next","title","status","paused","contract"}],"triggers":[{"id","kind","title","status","paused","next","hook_url","secret","secret_set","cadence","contract"}]}` — `contract` (`allow a.rs · confirm bash`) only when there is one |
| task_add | `{"op":"task_add","kind":"reminder","args":"30m call the bank"}` - the router's own `/remind`, `/cron add`, `/watch` or `/watch schedule`, so the web and the chat share one parser; optional `contract` is the task-contract flags on one line (`--allow a.rs --confirm bash`), for a cron or a schedule trigger only | `{"ok":true,"reply":"..."}`; `{"error":"..."}` when the router refuses the line or the contract |
| task_webhook | `{"op":"task_webhook","path":"ci/ping","prompt":"...","filter":"...","max_body":"32"}` - the same creation `/watch webhook` uses; optional `contract` as on `task_add` | `{"ok":true,"reply":"..."}`; `{"error":"..."}` |
| task_trigger | `{"op":"task_trigger","id":"...","action":"pause"\|"resume"\|"trigger"\|"remove"}` | `{"ok":true,"reply":"paused"}`; `{"error":"..."}` |
| task_cron | `{"op":"task_cron","id":"...","action":"pause"\|"resume"\|"trigger"\|"remove"}` | `{"ok":true,"reply":"resumed — next ..."}`; `{"error":"..."}` |
| task_cancel | `{"op":"task_cancel","id":"..."}` - one reminder by id prefix | `{"ok":true,"outcome":"cancelled"}`; `{"ok":false,"outcome":"not_found"}`; `{"ok":false,"outcome":"ambiguous","ids":[...]}` |
| task_snooze | `{"op":"task_snooze","id":"...","when":"30m"}` - `when` in the `/remind` grammar (`30m`, `18:30`, `tomorrow 9am`) | the same three outcomes as `task_cancel`; `{"error":"could not read ... as a time"}` |
| task_calendar | `{"op":"task_calendar","args":"today"}` - the router's `/calendar` | `{"ok":true,"reply":"..."}`; `{"error":"..."}` |
| approvals | `{"op":"approvals"}` - every card the engine is blocked on: the caller's, the escalated ones and their own accounts' | `{"ok":true,"approvals":[{"id","question","detail","expires_in_ms","escalated"}]}` |
| approval_decide | `{"op":"approval_decide","id":"...","decision":"y"\|"n"\|"session"}` - `session` allows it for the rest of the source's session; a missing or unknown decision is refused, never defaulted | `{"ok":true}`; `{"error":"unknown decision ... — use y, n or session"}` |
| memory | `{"op":"memory"}` - the `/memory` page's view: the compile report (files, bytes, budget, truncated), the accepted entries, the compiled text, the review inbox with the tail of facts.md for the diff preview, and the commit log; a section that failed carries its error beside an empty list | `{"ok":true,"memory":{"total_bytes","budget_bytes","truncated","files":[{"name","bytes"}],"entries":[{"id","file","text","source"}],"entries_error":null,"compiled","compiled_error":null,"facts_tail","candidates":[{"id","source","role","text"}],"log":[{"hash","subject","at"}],"log_error":null}}` |
| memory_remember | `{"op":"memory_remember","text":"..."}` - accepts one fact now (facts.md + a commit) | `{"ok":true,"reply":"remembered ..."}`; `{"error":"nothing to remember (empty text)"}` |
| memory_undo | `{"op":"memory_undo"}` - reverts the last memory commit | `{"ok":true,"reply":"reverted: ..."}`; `{"error":"..."}` |
| memory_propose | `{"op":"memory_propose","text":"..."}` - queues one fact for review | `{"ok":true}`; `{"error":"nothing to remember (empty text)"}` |
| memory_forget | `{"op":"memory_forget","id":"..."}` | `{"ok":true,"removed":true}`; `{"ok":true,"removed":false}` for no match |
| memory_candidate | `{"op":"memory_candidate","id":"...","decision":"y"\|"n"}` - applies one review decision | `{"ok":true,"applied":true}`; `{"ok":true,"applied":false}` when already settled; `{"error":"unknown decision ...: nothing was changed"}` |
| keys | `{"op":"keys"}` - which provider keys (names from the engine .env) and channel secrets exist, and where the current model's key stands; values are never returned | `{"ok":true,"keys":{"providers":[...],"secrets":[...],"model":"provider/model","model_key":{"state":"present\|missing\|keyless\|none\|error",...}}}` |
| keys_provider | `{"op":"keys_provider","name":"OPENAI_API_KEY","value":"..."}` - writes the engine `.env` (0600); the value is never echoed | `{"ok":true,"reply":"OPENAI_API_KEY set (0600) — applies the next time a worker starts"}`; `{"error":"bad key name (A-Z, 0-9, _)"}` |
| keys_secret | `{"op":"keys_secret","name":"telegram_token","value":"..."}` - writes a 0600 secret file | `{"ok":true,"reply":"secret telegram_token set (0600)"}`; `{"error":"bad secret name"}`; `{"error":"empty value"}` |
| keys_secret_rm | `{"op":"keys_secret_rm","name":"..."}` | `{"ok":true,"reply":"secret ... removed"}`; `{"error":"bad secret name"}`; the OS error for a missing file |
| mcp_add | `{"op":"mcp_add","name":"fetch","kind":"stdio","command":"npx -y fetch","env":"K=V"}` (or `"kind":"http","url":"..."`) - appends `[[mcp]]` and hot-reloads | `{"ok":true,"reply":"MCP server fetch added — the next worker starts it"}`; `{"error":"an MCP server with that name exists"}` |
| mcp_rm | `{"op":"mcp_rm","name":"fetch"}` | `{"ok":true,"reply":"MCP server fetch removed"}`; `{"error":"no such MCP server"}` |
| extensions | `{"op":"extensions"}` - MCP servers, plugins, hooks and the live tool inventory | `{"ok":true,"extensions":{"mcp":[{"name","transport","target","args"}],"plugins":[{"id","version","enabled"}],"plugins_loaded":true,"hooks":[{"on","tool","command"}],"tools":[...]}}` |
| logs | `{"op":"logs"}` - the daemon log tail (the last 300 lines, at most 256 KiB read) | `{"ok":true,"logs":{"path","total_lines","shown_lines","tail"}}` |
| skills | `{"op":"skills"}` - the library, one enabled flag per home (`roles`, admin first) and the proposed skills | `{"ok":true,"skills":{"roles":["admin",...],"rows":[{"name","description","enabled":[true,false]}],"proposals":[{"id","name","description"}]}}` |
| skill_toggle | `{"op":"skill_toggle","name":"deploy","role":"admin","enable":"1"}` - `"1"` provisions, anything else unprovisions; an empty role means the admin home | `{"ok":true,"reply":"enabled deploy for role admin"}`; `{"error":"unknown role"}`; `{"error":"no skill ... in the library"}` |
| tools_disable | `{"op":"tools_disable","specs":"exec,shell"}` - the profile-wide engine baseline; `""` clears it | `{"ok":true,"reply":"tools.disable has 2 spec(s)"}`; `{"error":"no config file to edit"}` |
| grants | `{"op":"grants"}` - the scoped tool grants | `{"ok":true,"grants":["http:get:api.github.com"]}` |
| grant_add | `{"op":"grant_add","scope":"http:get:api.github.com"}` | `{"ok":true}`; `{"error":"..."}` |
| grant_rm | `{"op":"grant_rm","scope":"..."}` | `{"ok":true}` |
| profiles | `{"op":"profiles"}` - the profiles on disk, the configured roles and the linked identities | `{"ok":true,"profiles":{"active":"default","profiles":[...],"roles":[{"name","mode","allow":[...],"budget_daily_usd":null}],"tools_disable":[...],"identities":[{"channel","address","role","username"}]}}` |
| role_edit | `{"op":"role_edit","name":"member"}` - one role's definition; omit `name` for a blank draft | `{"ok":true,"role":{"editing":true,"name","mode","modes":[{"name","description"}],"allow":[...],"disable":[...],"workspace","budget_daily_usd","commands":[...]}}`; `{"error":"no such role in the config"}` |
| role_save | `{"op":"role_save","name":"guest","mode":"ask","allow":"read,grep","disable":"","workspace":"","budget":"","commands":"status,help"}` - `original` carries the pre-edit name (a rename is refused); empty `budget` means the profile budget | `{"ok":true,"reply":"role guest saved — workers pick it up with the next message"}`; `{"error":"role name must be [a-z0-9-], 1..=32"}` |
| role_delete | `{"op":"role_delete","name":"guest","force":"1"}` - refused while identities or crons reference it unless forced | `{"ok":true,"reply":"role guest deleted"}`; `{"error":"role guest is still bound to ..."}` |
| identity_link | `{"op":"identity_link","channel":"telegram","address":"12345","role":"member"}` | `{"ok":true,"reply":"linked telegram:12345 as role member"}`; `{"error":"role is not defined in the config"}`; `{"error":"... was already linked ..."}` |
| identity_unlink | `{"op":"identity_unlink","channel":"telegram","address":"12345"}` - a `web:` identity is refused (it is an account's login) | `{"ok":true,"reply":"unlinked telegram:12345"}`; `{"error":"no such identity"}` |
| identity_role | `{"op":"identity_role","channel":"telegram","address":"12345","role":"admin"}` | `{"ok":true}`; `{"error":"role \"...\" is not defined — add it to the config first"}` |
| history_view | `{"op":"history_view","q":"deploy"}` - the `/history` page's view: the last turns when `q` is absent or empty, full-text hits otherwise | `{"ok":true,"history":{"query":null,"recent":[{"id","at","question","answer"}],"hits":[],"error":null}}` |
| usage | `{"op":"usage"}` - the `/usage` page's data: the last 30 days bucketed by local day, user and model, the per-user totals and the profile cap | `{"ok":true,"usage":{"rows":[{"day","user","model","turns","tokens","cost"}],"users":[{"user","tokens","cost","quota_daily_usd"}],"cap_daily_usd":null,"today":"2026-12-11","today_cost":0.12}}` |
| audit | `{"op":"audit"}` - the most recent audit records, newest first | `{"ok":true,"audit":[{"seq","at","actor","username","role","action","subject"}]}` |
| intents | `{"op":"intents"}` - the most recent external-write intents | `{"ok":true,"intents":[{"id","tool","status","summary"}]}` |
| contacts | `{"op":"contacts"}` - the linked channel identities and the recent strangers | `{"ok":true,"contacts":{"linked":[{"channel","address","role","via"}],"strangers":[{"channel","address","last","count"}]}}` |
| badges | `{"op":"badges"}` - the live sidebar counts the admin pages show | `{"ok":true,"badges":{"approvals":1,"review":0,"queued":0}}` |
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
`command`, `users`, `groups` and the `user_*`/`group_*` mutations), and the
same at `POST /v1/op` for a program holding an app token (with the token's
user and `app:<user>` source); `notify` and `ask` are at `/api/notify` and
`/api/ask` with the bearer token. The panel's `/users` and `/groups` pages
render from `ops::users` and `ops::groups` and act through `ops::invite`,
`ops::user_edit`, `ops::user_state`, `ops::user_reset`, `ops::user_export`,
`ops::user_purge`, `ops::group_save` and `ops::group_delete`; `/kb` and
`/agents` render from `ops::knowledge` and `ops::agents` and act through
`ops::kb_*` and `ops::agent_*`. The `/config` page and the settings form on
`/status` render from `ops::config` and save through `ops::config_set`. The
`/status` and `/models` pages render from `ops::status_view` and
`ops::model` and switch through `ops::model_set`, `ops::model_mode`,
`ops::model_effort` and `ops::persona_set`. The `/queue`, `/tasks` and
`/approvals` pages render from `ops::queue`, `ops::tasks` and
`ops::approvals` and act through the `ops::queue_*`, `ops::task_*` and
`ops::approval_decide` functions. The `/memory` page renders from
`ops::memory` and acts through the `ops::memory_*` functions. The `/keys`,
`/extensions`, `/logs` and `/skills` pages render from `ops::keys`,
`ops::extensions`, `ops::logs` and `ops::skills` and act through the
`ops::keys_*`, `ops::mcp_*`, `ops::skill_toggle` and `ops::tools_disable`
functions. The `/profiles`, `/roles/*`, `/identities/*` and `/grants`
pages render from `ops::profiles`, `ops::role_edit` and `ops::grants` and
act through `ops::role_save`, `ops::role_delete`, `ops::identity_link`,
`ops::identity_unlink`, `ops::identity_role`, `ops::grant_add` and
`ops::grant_rm`. The `/history`, `/usage`, `/audit`, `/intents` and
`/contacts` pages render from the same view functions as the
`history_view`, `usage`, `audit`, `intents` and `contacts` operations.
`doctor` and `backup` stay local: they run the installed binary, so they
are not operations a remote client can trigger. The pages keep only the
markup.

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

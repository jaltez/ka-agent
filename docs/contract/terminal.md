# Terminal chat contract (plan 3.1, redesigned v0.11)

`ka-agent chat` on a TTY uses an inline terminal client: the transcript
scrolls above, one live area stays at the bottom, and the draft is edited in
place. The piped path (no TTY on either end) keeps the line reader, so
scripts and tests are unaffected.

The banner names `/help` and `/keys`; `/keys` prints the key table below,
so every binding is discoverable in-app.

## Layout

```
☥ Ka · no model · local session · /help · /keys · Ctrl-C stops a reply, Ctrl-D quits   ← banner (once)
» hello there                                                                 ← your submitted line
▸ running a command echo hi                                                   ← tool row while it runs
  ✓ bash 9ms                                                                  ← the row, settled
pong                                                                          ← the answer, rendered Markdown
· 1.2s · $0.0012 · 8 tok                                                      ← turn footer
⠋ ☥ Ka · ctx 12% · $0.0012 · plan 1/3                                          ← status line (live)
» draft                                                    
```

- The live area is the activity row (only while a tool runs), the status
  line, and the draft's soft-wrapped rows. Redraws are wrapped in
  synchronized-output markers (`ESC[?2026h/l`) and clear from the area's
  first row, so a shrink leaves no stale rows.
- Activity: `▸ <tool label> <detail>` steps to `▸ N tools running` for
  concurrent tools; `∴ thinking… <chars>` while reasoning streams before any
  answer text. Thinking text itself prints only with toggle (Ctrl-T) on.
- Status line: spinner while a turn runs, the persona name, `🕶 private`
  while the conversation is a private one (`/new private`), the model or
  context percentage, today's spend, `⏸ paused`/`⚠ degraded` while the
  session sits in that state, and `plan done/total` when the model
  published one (an empty plan shows nothing). Truncated to the terminal
  width with an ellipsis.
- Answers render through `ka_agent_core::markdown` (`Target::Ansi`): the
  same renderer, headings, fences, links and inline styles as the piped
  console. The streamed draft is a plain preview; the final text replaces it
  as the permanent block. Command replies render the same way; notes,
  notices, cross-channel inbound lines and session moves print as
  transcript rows (`· …`).
- `NO_COLOR` (set in the environment) turns the TUI's own dim/bold/red
  styling into plain text; layout and Markdown rendering are unchanged.

## Keys

| Key | Effect |
|---|---|
| Enter | submit (empty drafts are ignored) |
| Shift-Enter / Alt-Enter / Ctrl-J | newline inside the draft — typed newlines fold to a space; **pasted** text keeps its real newlines (shown as `⏎`, submitted verbatim) |
| ←/→, Home/End, Ctrl-A | cursor movement |
| Alt-b / Alt-f, Ctrl-←/→ | word movement |
| Backspace / Delete | delete |
| Ctrl-W | kill the word before the cursor |
| Ctrl-K / Ctrl-U | kill to end / to start |
| Ctrl-Y | yank the last kill back into the draft |
| ↑/↓ | history; the walk filters by the draft it started with, and ↓ past the newest entry restores that draft |
| Ctrl-R | incremental reverse search (Enter accepts the hit into the draft; Esc or Ctrl-G cancels) |
| Tab | complete `/command` names and aliases, `@path` in the workspace, or — for the word right after `/model ` — model selectors: vendors first (`vendor/`), then that vendor's full `vendor/model` ids with the recommended one flagged (≤ 10 candidates; a single match inserts, several print above the live area and each further Tab cycles through them) |
| Ctrl-C | a non-empty draft is cleared; on an empty draft a running turn is stopped; twice on an idle prompt (within 2 s) quits |
| Esc | while a turn runs, stop it (the same as `/stop` — the engine's retry notes name this key); idle, dismiss the completion list |
| Ctrl-D | quit on an empty draft (EOF) |
| Ctrl-L | clear the screen, keep the live area |
| Ctrl-O | toggle tool detail rows (the invocation while a tool runs, and a failed call's error excerpt when it settles) |
| Ctrl-T | toggle streamed thinking |
| Ctrl-E | expand the last finished tool — invocation, duration and the output the runtime surfaced — as a permanent block |
| Ctrl-G | edit the draft in `$VISUAL`/`$EDITOR` (raw mode suspended and the stdin reader paused, so the editor owns every keystroke) |
| Focus in/out (`ESC[?1004h`) | a reply finishing while unfocused rings the terminal bell and sends a desktop notification (`ESC]9;…`) |

Raw mode keeps output post-processing (`OPOST`) on so `\n` still starts at
column 0, enables bracketed paste and focus reporting, and restores the
terminal state on drop and on panic (including the panic hook).

A lone `ESC` is emitted after a 30 ms pause: an arrow key arrives whole and
decodes immediately, while `Esc` followed by `Enter` inside that pause is
read as `Alt-Enter` (a newline in the draft, folded to a space). Control
bytes with no binding (`Ctrl-\`, `Ctrl-]`, `Ctrl-^`, `Ctrl-_`, NUL) are
consumed and ignored instead of stalling the decoder.

## Approval and proposal cards

Cards print as permanent blocks above the live area with their shortcuts
on the last line: an approval card takes `y` allow, `n` deny, `s` allow for
this session and `a` always (the engine's fixed permission triple; any
other ask takes `y` for its first option and `n` to decline); a memory or
skill proposal takes `y` keep/install and `n` discard. The one-letter
answers resolve against the newest pending card of their own kind — `s`
and `a` on a proposal card are an ordinary message — and the full forms
`/y <id> [session|always]`, `/n <id>`, `/memory accept|reject <id>`,
`/skills accept|reject <id>` still work. Answering a card discharges it: a
later bare `y`/`n`/`s` is an ordinary
message to the model, never a command against an already-settled id.

A turn that ends in an error offering a retry (`retryable`, or the
class `rate_limit`, `network` or `overflow`) prints
`· /retry re-sends the question; nothing runs automatically` under the
`! [class] …` row; `/retry` re-submits the newest `error`/`interrupted`
turn's stored text (never automatically). In the daemon's journal that
row is one line per error report, `! [class] <turn> · <message>` inside
a turn — the id leads it, so every line of a turn can be followed back
to the turn — and `! [class] <message>` outside one (a scheduler error).

## Full-screen client (`ka-agent tui`)

The same keys and the same rows on the whole screen. It is the first
client built on the operator protocol alone: it reaches the agent only
through `attach` and `say`, and its operator panels through the same
operations on the admin socket (`ka_agent_channels::ops`), and takes the
inline client's parts instead of copying them.

- Fixed at the bottom: the draft (soft-wrapped, the `»` prompt) and, above
  it, the status line. Above them one row, in this order of precedence: the
  quit hint after a first Ctrl-C (it leaves by itself when the arming
  expires), the Tab completion candidates while a cycle runs, or the
  activity.
- The answer streaming in (a plain preview, dim) takes the rows it has
  come to; the transcript keeps the rest, its newest row right above, so a
  finished answer settles where it streamed.
- Transcript rows wrap at the terminal width and live inside the screen:
  Ctrl-L empties them (the session is untouched), and the terminal's own
  scrollback holds nothing.
- Ctrl-R takes the draft's row: `(reverse-i-search)`query': hit`. Ctrl-E
  and Ctrl-G answer as above; after the external editor the whole screen
  is painted again.
- Cards print as the same blocks, and a bare `y`/`n`/`s`/`a` answers the
  newest card as in the inline client.
- A resized terminal is followed without a key: an idle screen is laid out
  again four times a second and painted only when the size changed.
- Ctrl-P (or the local `/ops` command) opens the operator panels: a
  palette of `status`, `queue`, `approvals`, `tasks`, `memory`, `models`,
  `logs`, `usage` and `audit`, read through the same operations the web
  panel and `/v1/op` serve. A panel is modal: ↑/↓ (or `j`/`k`) select or
  scroll, `r` refreshes, `y`/`n`/`s` decide an approval (or accept/reject
  a memory candidate), `x` removes/cancels/forgets the selected row, `p`
  pauses or resumes a cron or trigger, `t` runs one now, `c` clears the
  queue and `u` undoes the last memory commit; Esc returns to the palette
  and `q` closes. On a reminder, `s` opens the snooze prompt: type a time in
  the `/remind` grammar (`30m`, `18:30`, `tomorrow 9am`), Enter submits and
  Esc cancels. The models panel cycles the mode with `m` and the effort
  with `e` (after the last level the effort returns to the model's own
  default). In the tasks panel a job that has a task contract ends with
  `· ⛨ <its clauses in one line>`. An open panel follows its own events
  (an approval, the queue depth, a reminder, a memory proposal) without a
  key. Each fetch is
  synchronous with the endpoint's 3 s cap; with no daemon running, the
  TUI's own local host serves the same socket.

Nothing the model wrote reaches the terminal as an escape. Every row is
cut into styled runs first: the renderer's weight and color codes are
kept, any other escape sequence (a clipboard write, a screen clear, a mode
change) and any control character is dropped, and the runs are then
written into screen cells. The unfocused notice (bell and `ESC]9;…`) is
built the same way.

```
┌ remember this? 1a2b                    ← a card, as the inline client prints it
│ likes tea
└ y keep · n discard
· 0.1s · $0.0000 · 6 tok                  ← turn footer, right above the status line
☥ Ka · scen/m · ctx 0% · $0.00            ← status line
» draft                                  ← the draft
```

## Wiring and files

`apps/ka-agent/src/term/`: `raw.rs` (termios guard), `keys.rs` (byte decoder
with split-read buffering, the ESC pause, the control-byte skip, and the
cooperative pause the external editor needs), `editor.rs` (chars, cursor,
wrapping, history, kill ring, the verbatim paste insert), `policy.rs` (the
key table: what each key does to the draft, its history and the quit
arming; it draws nothing, so both terminal clients take the same keys),
`complete.rs` (commands, `@paths`, and the `/model` selector table —
vendors and models in the picker's display order, built once at startup
from the models.dev registry cache, catalog fallback, no fetch — and the
Tab cycle over their candidates), `view.rs` (status line, activity,
redraw, Markdown flush, the absorb arms for every event the transcript
shows, the expanded tool), `cards.rs` (the card rows both clients print),
`paint.rs` (drawing ops plus the `NO_COLOR` styling switch), `mod.rs` (the
inline driver the chat loop polls beside `backend.next()`, and what both
clients do around an envelope and an external editor).
`apps/ka-agent/src/tui.rs` is the full-screen client built on those parts.
Only one reader owns stdin: the terminal when it is active, the line reader
otherwise — and while Ctrl-G's editor runs, neither does (the reader is
paused and drained).

## Verification

Unit tests cover the decoder (split reads, UTF-8, paste, modifyOtherKeys,
unbound control bytes, the ESC-pause flush), the editor (kills, yank,
wrapping by display width, pasted newlines, history walk and search,
newest-entry load, draft restore), the view (activity steps, status
truncation, tool rows, reply/note/notice/session arms, the empty-plan
guard, verbose tool rows), the completion of commands, paths and
`/model` selectors (vendor order, recommended flag, prefix filtering,
first-argument-only), the reverse-search state machine, the paint
`NO_COLOR` op map, and the chat's one-letter card answers (rewritten only
while the card is armed). The real binary is smoked in a tmux pane: banner,
draft, Enter, tool row, answer, footer — and the same session under
`script` with a piped stdin for the split-read path.

Both clients also run for real under a pseudo-terminal
(`apps/ka-agent/tests/pty_e2e.rs`, Linux only: `script` gives the binary a
24 by 80 screen, and what it wrote is rendered back into rows): the inline
client's banner, draft, kill ring, submission and Ctrl-C; the full-screen
client's first frame, the kill ring, where a settled turn ends, the quit
hint and its expiry, Tab, Ctrl-R, Ctrl-G, and that an answer carrying a
clipboard write and a screen clear reaches the terminal without its ESC.

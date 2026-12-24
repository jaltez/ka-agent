//! Rendering for the inline terminal client: permanent output printed
//! above, a live area below ([in-progress line] + [activity] + [status] +
//! [editor rows]) redrawn inside synchronized-output markers.

use super::editor::Editor;
use ka_agent_runtime::AgentEvent;
use unicode_width::UnicodeWidthStr;

/// Everything the live area shows.
pub struct View {
    /// The assistant's partial answer (the last line printed so far is
    /// counted so the live line can be replaced).
    pub partial: String,
    /// `▸ tool detail`, `▸ N tools running`, `∴ thinking…`, `⋯ compacting`.
    pub activity: String,
    pub running: bool,
    pub tool_count: usize,
    pub thought_chars: usize,
    pub saw_answer: bool,
    /// Status-line inputs.
    pub name: String,
    pub model: String,
    pub effort: Option<String>,
    pub context_pct: Option<u8>,
    pub spent_today: f64,
    pub daily_cap: Option<f64>,
    pub queued: usize,
    pub plan: Option<(usize, usize)>,
    /// The session status (`Paused`/`Degraded` show a status-line badge).
    pub session: String,
    pub mode: String,
    /// Private (incognito) conversation — `🕶 private` in the status line.
    pub private: bool,
    /// The engine is rate-limited and retrying in-engine — `⏳ rate-limited`.
    pub throttled: bool,
    /// A delegate child of this session is running (its own tool row is
    /// open): `⧖ delegate running`, after the parent's turn is over too.
    pub delegate_running: bool,
    pub focused: bool,
    pub verbose: bool,
    pub width: usize,
    /// The most recent finished tool (Ctrl-E reprints it as a block).
    pub last_tool: Option<LastTool>,
    /// In-flight calls' invocations (`ToolFinished` no longer carries one).
    tool_details: std::collections::HashMap<String, String>,
    spinner: usize,
}

/// The last finished tool, everything the event wire carries about it.
#[derive(Clone)]
pub struct LastTool {
    pub tool: String,
    pub detail: String,
    pub ms: u64,
    pub ok: bool,
    /// The output excerpt the runtime surfaced: the first line for a
    /// failed call, a bounded excerpt for a successful one.
    pub error: Option<String>,
    /// A successful call's bounded output excerpt (Ctrl-E reprints it).
    pub output: Option<String>,
}

/// Ctrl-E: the last finished tool as rows for the transcript — its
/// invocation, duration and the output the runtime surfaced (a failed
/// call's error lines, a successful call's bounded output excerpt).
pub fn expand_tool(last: &LastTool, width: usize) -> Vec<String> {
    let mut rows = vec![format!(
        "· {} · {}ms · {}",
        last.tool,
        last.ms,
        if last.ok { "ok" } else { "failed" }
    )];
    if !last.detail.is_empty() {
        rows.push(format!(
            "  ▸ {}",
            truncate_display(&last.detail, width.saturating_sub(4))
        ));
    }
    if let Some(error) = &last.error {
        rows.extend(error.lines().map(|line| format!("  {line}")));
    }
    if let Some(excerpt) = &last.output {
        rows.extend(excerpt.lines().take(20).map(|line| format!("  {line}")));
    }
    rows
}

const SPINNER: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

impl View {
    pub fn new(name: String, width: usize) -> Self {
        Self {
            partial: String::new(),
            activity: String::new(),
            running: false,
            tool_count: 0,
            thought_chars: 0,
            saw_answer: false,
            name,
            model: String::new(),
            effort: None,
            context_pct: None,
            spent_today: 0.0,
            daily_cap: None,
            queued: 0,
            plan: None,
            session: String::new(),
            mode: "ask".into(),
            private: false,
            throttled: false,
            delegate_running: false,
            focused: true,
            verbose: false,
            width,
            last_tool: None,
            tool_details: std::collections::HashMap::new(),
            spinner: 0,
        }
    }

    pub fn tick(&mut self) {
        self.spinner = (self.spinner + 1) % SPINNER.len();
    }

    /// The status line (dim, truncated to width).
    pub fn status_line(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let spin = if self.running {
            format!("{} ", SPINNER[self.spinner])
        } else {
            String::new()
        };
        parts.push(format!("{spin}☥ {}", self.name));
        if self.private {
            parts.push("🕶 private".into());
        }
        if !self.model.is_empty() {
            parts.push(self.model.clone());
        }
        if let Some(e) = &self.effort {
            parts.push(e.clone());
        }
        if let Some(pct) = self.context_pct {
            parts.push(format!("ctx {pct}%"));
        }
        if self.throttled {
            parts.push("⏳ rate-limited".into());
        }
        if self.delegate_running {
            parts.push("⧖ delegate running".into());
        }
        match (self.spent_today, self.daily_cap) {
            (spent, Some(cap)) => parts.push(format!("${spent:.2}/{cap:.2}")),
            (spent, None) => parts.push(format!("${spent:.2}")),
        }
        if self.queued > 0 {
            parts.push(format!("queued {}", self.queued));
        }
        match self.session.as_str() {
            "Paused" => parts.push("⏸ paused".into()),
            "Degraded" => parts.push("⚠ degraded".into()),
            _ => {}
        }
        if let Some((done, total)) = self.plan {
            parts.push(format!("plan {done}/{total}"));
        }
        if self.mode != "ask" {
            parts.push(format!("mode {}", self.mode));
        }
        let mut line = parts.join(" · ");
        if !self.focused {
            line.push_str(" · unfocused");
        }
        truncate_display(&line, self.width)
    }

    /// The activity line (empty when idle).
    pub fn activity_line(&self) -> String {
        if !self.running {
            return String::new();
        }
        if !self.activity.is_empty() {
            return truncate_display(&self.activity, self.width);
        }
        if !self.saw_answer && self.thought_chars > 0 {
            return format!("∴ thinking… {}", self.thought_chars);
        }
        String::new()
    }

    /// Redraw the live area: move to its first row from wherever the cursor
    /// was (`cursor_up`), clear down, print activity + status + the draft,
    /// and leave the cursor on the editor row. Returns the new `cursor_up`.
    pub fn redraw(&self, editor: &Editor, cursor_up: usize) -> usize {
        let ops = self.redraw_ops(editor, cursor_up);
        super::paint::emit(&ops);
        self.cursor_up(editor, cursor_up)
    }

    /// The redraw as drawing commands (platform-neutral; tested on Unix as
    /// the exact ANSI bytes the console has always printed).
    pub fn redraw_ops(&self, editor: &Editor, cursor_up: usize) -> Vec<super::paint::Op> {
        use super::paint::Op;
        let mut ops = vec![Op::SyncBegin];
        if cursor_up > 0 {
            ops.push(Op::Up(cursor_up));
        }
        ops.push(Op::Cr);
        ops.push(Op::ClearDown);
        let activity = self.activity_line();
        if !activity.is_empty() {
            ops.push(Op::Dim(activity));
            ops.push(Op::Text("\r\n".into()));
        }
        // The status line is always present (spinner only while running).
        ops.push(Op::Dim(self.status_line()));
        ops.push(Op::Text("\r\n".into()));
        // The draft, soft-wrapped; the last row holds the cursor.
        let (rows, (crow, ccol)) = editor.layout(self.width);
        for (i, (s, e)) in rows.iter().enumerate() {
            let text: String = editor_text_range(editor, *s, *e);
            if i == rows.len() - 1 {
                ops.push(Op::Bold("»".into()));
                ops.push(Op::Text(format!(" {text}")));
            } else {
                ops.push(Op::Text(format!("  {text}\r\n")));
            }
        }
        // From the last printed row up to the cursor's row (they differ only
        // when the draft wraps).
        let up = rows.len().saturating_sub(1 + crow);
        if up > 0 {
            ops.push(Op::Up(up));
        }
        ops.push(Op::Cr);
        ops.push(Op::Right(2 + ccol));
        ops.push(Op::SyncEnd);
        ops
    }

    /// The Ctrl-L visual clear as drawing commands: wipe the whole screen,
    /// home the cursor, then the full live-area repaint from row 0 (the
    /// cursor is already home, so no `Up` is needed). Purely visual — the
    /// caller touches no session or queue state.
    pub fn clear_screen_ops(&self, editor: &Editor) -> Vec<super::paint::Op> {
        let mut ops = vec![super::paint::Op::ClearScreen];
        ops.extend(self.redraw_ops(editor, 0));
        ops
    }

    /// Rows between the live area's first row and the cursor: the editor
    /// rows above the cursor's row plus the activity and status rows, so
    /// the next redraw starts at the top.
    pub fn cursor_up(&self, editor: &Editor, _cursor_up: usize) -> usize {
        let (rows, (crow, _)) = editor.layout(self.width);
        let above = rows.len().saturating_sub(1 + crow);
        above + usize::from(!self.activity_line().is_empty()) + 1
    }
}

/// The text of one layout row (public so the view and tests agree). A
/// newline displays as `⏎` (one column — see `Editor::layout`), never as a
/// real row break inside the live area.
fn editor_text_range(editor: &Editor, start: usize, end: usize) -> String {
    // The editor's chars are private; go through the text once.
    editor
        .text()
        .chars()
        .skip(start)
        .take(end - start)
        .map(|c| if c == '\n' { '⏎' } else { c })
        .collect()
}

/// Truncate to `width` display columns.
pub fn truncate_display(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for c in s.chars() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w + 1 > width {
            out.push('…');
            break;
        }
        out.push(c);
        used += w;
    }
    out
}

/// A one-line human label for a tool event (pure; unit-tested).
pub fn tool_line(tool: &str, detail: &str) -> String {
    let detail = truncate_display(detail, 60);
    if detail.is_empty() {
        format!("▸ {}", ka_agent_core::labels::tool_label(tool, ""))
    } else {
        format!(
            "▸ {} {detail}",
            ka_agent_core::labels::tool_label(tool, &detail)
        )
    }
}

/// Permanent line for a finished tool.
pub fn tool_done_line(tool: &str, ms: u64) -> String {
    format!("  ✓ {tool} {ms}ms")
}

/// Permanent line for a failed tool.
pub fn tool_failed_line(tool: &str, error: &str) -> String {
    let first = error.lines().next().unwrap_or("");
    format!("  ✗ {tool} · {}", truncate_display(first, 60))
}

/// Feed one event into the view state; returns the permanent lines to print
/// (the caller prints them above the live area).
/// Take the streamed answer and render it as permanent Markdown rows, with
/// the same line renderer the piped path uses.
fn render_markdown_take(partial: &mut String) -> Vec<String> {
    use ka_agent_core::markdown::{
        Target, fence_lang, render_code_line, render_fence_open, render_line,
    };
    let text = std::mem::take(partial);
    if text.trim().is_empty() {
        return Vec::new();
    }
    let target = Target::Ansi;
    let mut out = Vec::new();
    let mut in_fence = false;
    for line in text.trim_end().lines() {
        if in_fence {
            if line.trim() == "```" {
                in_fence = false;
                out.push(super::paint::dim("──"));
            } else {
                out.push(render_code_line(line, target));
            }
        } else if let Some(rest) = line.trim_start().strip_prefix("```") {
            in_fence = true;
            out.push(render_fence_open(fence_lang(rest)));
        } else {
            out.push(render_line(line, target));
        }
    }
    out.push(String::new());
    out
}

/// Feed one event into the view state; returns the permanent lines to print
/// (the caller prints them above the live area). `thinking` is the Ctrl-T
/// toggle; tool detail rows read `view.verbose` (Ctrl-O).
pub fn absorb(view: &mut View, ev: &AgentEvent, thinking: bool) -> Vec<String> {
    match ev {
        AgentEvent::TurnStarted { .. } => {
            view.running = true;
            view.saw_answer = false;
            view.thought_chars = 0;
            view.tool_count = 0;
            view.activity.clear();
            view.partial.clear();
            view.tool_details.clear();
        }
        AgentEvent::TurnFinished {
            stop,
            cost_usd,
            tokens,
            ms,
            ..
        } => {
            view.running = false;
            view.activity.clear();
            // The streamed draft becomes a permanent block, then the footer.
            let mut out = render_markdown_take(&mut view.partial);
            out.push(super::paint::dim(&format!(
                "· {:.1}s · ${cost_usd:.4} · {} tok{}",
                *ms as f64 / 1000.0,
                tokens,
                if stop == "done" {
                    String::new()
                } else {
                    format!(" · {stop}")
                }
            )));
            return out;
        }
        AgentEvent::Delta { text } => {
            view.saw_answer = true;
            view.activity.clear();
            view.partial.push_str(text);
        }
        AgentEvent::Thought { text } => {
            view.thought_chars += text.chars().count();
            if thinking {
                return vec![super::paint::dim(text.trim_end())];
            }
        }
        AgentEvent::ToolStarted { tool, id, detail } => {
            view.tool_count += 1;
            view.saw_answer = false;
            if tool == "delegate" {
                view.delegate_running = true;
            }
            view.activity = if view.tool_count > 1 {
                format!("▸ {} tools running", view.tool_count)
            } else {
                tool_line(tool, detail)
            };
            view.tool_details.insert(id.clone(), detail.clone());
            if view.verbose {
                return vec![super::paint::dim(&tool_line(tool, detail))];
            }
        }
        AgentEvent::ToolFinished {
            tool,
            id,
            ok,
            ms,
            error,
            output,
        } => {
            view.tool_count = view.tool_count.saturating_sub(1);
            view.activity = if view.tool_count > 0 {
                format!("▸ {} tools running", view.tool_count)
            } else {
                String::new()
            };
            if tool == "delegate" {
                view.delegate_running = false;
            }
            let detail = view.tool_details.remove(id).unwrap_or_default();
            let mut out = vec![if *ok {
                tool_done_line(tool, *ms)
            } else {
                tool_failed_line(tool, error.as_deref().unwrap_or("failed"))
            }];
            if view.verbose {
                if let Some(err) = error {
                    for line in err.lines().take(20) {
                        out.push(super::paint::dim(&format!("  {line}")));
                    }
                } else if let Some(excerpt) = output {
                    for line in excerpt.lines().take(20) {
                        out.push(super::paint::dim(&format!("  {line}")));
                    }
                }
            }
            view.last_tool = Some(LastTool {
                tool: tool.clone(),
                detail,
                ms: *ms,
                ok: *ok,
                error: error.clone(),
                output: output.clone(),
            });
            return out;
        }
        AgentEvent::Plan { items } => {
            // The engine publishes an empty list before it has a plan:
            // only a real plan lights the meter.
            let done = items.iter().filter(|i| i.state == "done").count();
            view.plan = (!items.is_empty()).then_some((done, items.len()));
        }
        AgentEvent::Context { used, window } => {
            if *window > 0 {
                view.context_pct = Some(((*used as f64 / *window as f64) * 100.0) as u8);
            }
        }
        AgentEvent::Compacting { done } => {
            if *done {
                view.activity.clear();
            } else {
                view.activity = "⋯ compacting context".into();
            }
        }
        AgentEvent::Queue { depth } => view.queued = *depth as usize,
        AgentEvent::Settings {
            model,
            mode,
            effort,
            private,
        } => {
            if let Some(m) = model {
                view.model = m.clone();
            }
            if let Some(m) = mode {
                view.mode = m.clone();
            }
            view.effort = effort.clone();
            if let Some(p) = private {
                view.private = *p;
            }
        }
        // The attach greeting carries the authoritative session report —
        // the privacy marker must not wait for the next Settings event.
        AgentEvent::Hello { report } => {
            view.private = report.private;
            view.throttled = report.throttled_since_ms.is_some();
        }
        // A router reply (every `/command`) renders like an answer.
        AgentEvent::Reply { text } => {
            let mut partial = text.clone();
            return render_markdown_take(&mut partial);
        }
        AgentEvent::Note { text } => return vec![super::paint::dim(&format!("· {text}"))],
        AgentEvent::Notice { text } => return vec![format!("· {text}")],
        AgentEvent::Inbound { source, text } => {
            // The console's own echo is the submitted-line print; other
            // channels' messages join the transcript with their origin.
            if source != "console" {
                return vec![format!("» you ({source}): {text}")];
            }
        }
        // Only states that need the operator: a settled turn is already
        // announced by its footer. Paused/Degraded also light the badge.
        AgentEvent::Session { status } => {
            view.session = status.clone();
            // An idle session has no delegate left to wait for.
            if status == "Idle" {
                view.delegate_running = false;
            }
            return match status.as_str() {
                "Paused" => {
                    vec!["· ⏸ paused — /resume to continue (budget or provider key)".into()]
                }
                "Degraded" => {
                    vec!["· ⚠ degraded — the worker keeps crashing; /new starts fresh".into()]
                }
                _ => Vec::new(),
            };
        }
        AgentEvent::ApprovalSettled { id, status } => {
            return vec![format!("· approval {id} → {status}")];
        }
        AgentEvent::CronFinished { id, status } => {
            return vec![super::paint::dim(&format!("· cron {id} → {status}"))];
        }
        AgentEvent::File { path, caption, .. } => {
            let cap = if caption.is_empty() {
                String::new()
            } else {
                format!(" — {caption}")
            };
            return vec![format!("📎 {path}{cap}")];
        }
        AgentEvent::Reminder { text, .. } => return vec![format!("⏰ {text}")],
        AgentEvent::Error {
            class,
            message,
            retryable,
        } => {
            let mut rows = vec![super::paint::red(&format!("! [{class}] {message}"))];
            // A retryable failure names the way back (F2): /retry re-sends
            // the interrupted question; nothing re-runs on its own.
            if *retryable {
                rows.push(super::paint::dim(
                    "· /retry re-sends the question; nothing runs automatically",
                ));
            }
            return rows;
        }
        _ => {}
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use ka_agent_runtime::AgentEvent;

    #[test]
    fn status_line_truncates_and_shows_plan_and_mode() {
        let mut v = View::new("Ka".into(), 120);
        v.model = "zai/glm-5.3".into();
        v.context_pct = Some(42);
        v.spent_today = 0.4;
        v.daily_cap = Some(3.0);
        v.queued = 2;
        v.plan = Some((1, 3));
        v.mode = "readonly".into();
        let line = v.status_line();
        assert!(line.contains("☥ Ka"), "{line}");
        assert!(line.contains("ctx 42%"), "{line}");
        assert!(line.contains("$0.40/3.00"), "{line}");
        assert!(line.contains("queued 2"), "{line}");
        assert!(line.contains("plan 1/3"), "{line}");
        assert!(line.contains("mode readonly"), "{line}");

        v.width = 20;
        let short = v.status_line();
        assert!(short.width() <= 20, "{short}");
        assert!(short.ends_with('…'), "{short}");
    }

    /// A delegate child outlives the turn that started it: its tool row
    /// keeps the status line saying so (and the activity line live) until
    /// the child reports.
    #[test]
    fn a_running_delegate_shows_in_the_status_line_after_the_turn() {
        let mut v = View::new("Ka".into(), 120);
        absorb(
            &mut v,
            &AgentEvent::TurnStarted {
                turn: "t1".into(),
                source: "console".into(),
            },
            false,
        );
        absorb(
            &mut v,
            &AgentEvent::ToolStarted {
                id: "delegate:run_1".into(),
                tool: "delegate".into(),
                detail: "write the note".into(),
            },
            false,
        );
        absorb(
            &mut v,
            &AgentEvent::TurnFinished {
                stop: "done".into(),
                cost_usd: 0.0,
                tokens: 0,
                ms: 10,
                text: "delegating".into(),
            },
            false,
        );
        let line = v.status_line();
        assert!(line.contains("⧖ delegate running"), "{line}");
        absorb(
            &mut v,
            &AgentEvent::ToolFinished {
                id: "delegate:run_1".into(),
                tool: "delegate".into(),
                ok: true,
                ms: 9000,
                error: None,
                output: None,
            },
            false,
        );
        let line = v.status_line();
        assert!(!line.contains("delegate running"), "{line}");
    }

    #[test]
    fn activity_steps_through_tools_and_thinking() {
        let mut v = View::new("Ka".into(), 80);
        let started = |tool: &str, detail: &str| AgentEvent::ToolStarted {
            id: "c1".into(),
            tool: tool.into(),
            detail: detail.into(),
        };
        absorb(
            &mut v,
            &AgentEvent::TurnStarted {
                turn: "t".into(),
                source: "console".into(),
            },
            false,
        );
        absorb(&mut v, &started("bash", "cargo test"), false);
        assert!(
            v.activity_line().contains("running a command"),
            "{}",
            v.activity_line()
        );
        absorb(&mut v, &started("read", "a.rs"), false);
        assert!(
            v.activity_line().contains("2 tools running"),
            "{}",
            v.activity_line()
        );
        let finished = |tool: &str| AgentEvent::ToolFinished {
            id: "c1".into(),
            tool: tool.into(),
            ok: true,
            ms: 12,
            error: None,
            output: None,
        };
        let done = absorb(&mut v, &finished("bash"), false);
        assert!(done[0].contains("✓ bash 12ms"), "{:?}", done);
        absorb(&mut v, &finished("read"), false);
        assert!(v.activity_line().is_empty(), "{}", v.activity_line());
        // Thinking shows until answer text arrives.
        absorb(
            &mut v,
            &AgentEvent::Thought {
                text: "pondering".into(),
            },
            false,
        );
        assert!(
            v.activity_line().contains("thinking…"),
            "{}",
            v.activity_line()
        );
        absorb(
            &mut v,
            &AgentEvent::Delta {
                text: "answer".into(),
            },
            false,
        );
        assert!(v.activity_line().is_empty(), "{}", v.activity_line());
    }

    #[test]
    fn tool_failed_line_keeps_the_first_error_line() {
        assert_eq!(tool_failed_line("edit", "boom\nstack"), "  ✗ edit · boom");
        assert!(tool_line("web_fetch", "https://example.com/x").contains("reading"));
    }

    #[test]
    fn truncate_keeps_every_line_within_width() {
        // The ellipsis needs a column of its own: a character that would land
        // exactly in the last column yields to the mark, because the live
        // area's row math assumes no line exceeds `width`.
        assert_eq!(truncate_display("abcdXY", 5), "abcd…");
        // Nothing is truncated when the text fits, exact fit included.
        assert_eq!(truncate_display("abcdX", 5), "abcdX");
        assert_eq!(truncate_display("abcd", 5), "abcd");
        // Wide characters count two columns.
        assert_eq!(truncate_display("你好世界", 5), "你好…");
        assert!(truncate_display("你好世界", 5).width() <= 5);
    }

    /// A1: the transcript no longer drops replies, notes, notices,
    /// cross-channel inbound, session moves and settled approvals/crons.
    #[test]
    fn replies_notes_notices_and_session_moves_print() {
        let mut v = View::new("Ka".into(), 80);
        let reply = absorb(
            &mut v,
            &AgentEvent::Reply {
                text: "plain reply".into(),
            },
            false,
        );
        assert_eq!(reply, vec!["plain reply".to_string(), String::new()]);

        assert_eq!(
            absorb(
                &mut v,
                &AgentEvent::Note {
                    text: "retrying".into()
                },
                false
            ),
            vec![crate::term::paint::dim("· retrying")]
        );
        assert_eq!(
            absorb(
                &mut v,
                &AgentEvent::Notice {
                    text: "web UI disabled".into()
                },
                false
            ),
            vec!["· web UI disabled".to_string()]
        );
        assert_eq!(
            absorb(
                &mut v,
                &AgentEvent::Inbound {
                    source: "telegram:1".into(),
                    text: "from the phone".into(),
                },
                false
            ),
            vec!["» you (telegram:1): from the phone".to_string()]
        );
        // The console's own inbound is the submitted-line echo, not news.
        assert!(
            absorb(
                &mut v,
                &AgentEvent::Inbound {
                    source: "console".into(),
                    text: "typed here".into(),
                },
                false
            )
            .is_empty()
        );

        let paused = absorb(
            &mut v,
            &AgentEvent::Session {
                status: "Paused".into(),
            },
            false,
        );
        assert_eq!(paused.len(), 1);
        assert!(paused[0].contains("⏸ paused — /resume"), "{}", paused[0]);
        assert!(v.status_line().contains("⏸ paused"), "{}", v.status_line());
        // Resuming clears the badge.
        absorb(
            &mut v,
            &AgentEvent::Session {
                status: "Idle".into(),
            },
            false,
        );
        assert!(!v.status_line().contains("paused"), "{}", v.status_line());

        assert_eq!(
            absorb(
                &mut v,
                &AgentEvent::ApprovalSettled {
                    id: "ap1".into(),
                    status: "allowed".into(),
                },
                false
            ),
            vec!["· approval ap1 → allowed".to_string()]
        );
        assert_eq!(
            absorb(
                &mut v,
                &AgentEvent::CronFinished {
                    id: "cron2".into(),
                    status: "ok".into(),
                },
                false
            ),
            vec![crate::term::paint::dim("· cron cron2 → ok")]
        );
    }

    /// A6: the rate-limit throttle shows in the status line while set.
    #[test]
    fn throttled_shows_the_rate_limit_badge() {
        let mut v = View::new("Ka".into(), 200);
        assert!(!v.status_line().contains("rate-limited"));
        v.throttled = true;
        assert!(
            v.status_line().contains("⏳ rate-limited"),
            "{}",
            v.status_line()
        );
        // Cleared on the next settled turn's Hello.
        let report = Box::new(ka_agent_runtime::StatusReport {
            session_id: "sess_t-00-00000000".into(),
            persona: "Ka".into(),
            awake_since_ms: 0,
            status: "Idle".into(),
            strand_id: None,
            model: Some("zai/glm-5.3".into()),
            mode: "ask".into(),
            worker_running: true,
            idle_timeout_secs: 900,
            spent_usd: 0.0,
            spent_tokens: 0,
            limit_usd: None,
            limit_tokens: None,
            queue: 0,
            pending_approvals: 0,
            crashes: 0,
            unconfirmed_chunks: 0,
            next_task: None,
            timezone: "UTC".into(),
            capabilities: Default::default(),
            memory: None,
            live_model: None,
            update_available: None,
            channels: Vec::new(),
            private: false,
            throttled_since_ms: None,
            last_recap: None,
            audit_chain: None,
        });
        absorb(&mut v, &AgentEvent::Hello { report }, false);
        assert!(
            !v.status_line().contains("rate-limited"),
            "{}",
            v.status_line()
        );
    }

    /// A8: the engine's empty initial plan must not light `plan 0/0`.
    #[test]
    fn empty_plans_do_not_light_the_meter() {
        let mut v = View::new("Ka".into(), 120);
        absorb(&mut v, &AgentEvent::Plan { items: vec![] }, false);
        assert!(v.plan.is_none(), "empty plan stored");
        assert!(!v.status_line().contains("plan"), "{}", v.status_line());

        let items = |state: &str| {
            vec![ka_agent_runtime::PlanItem {
                text: "one".into(),
                state: state.into(),
            }]
        };
        absorb(
            &mut v,
            &AgentEvent::Plan {
                items: items("pending"),
            },
            false,
        );
        assert!(v.status_line().contains("plan 0/1"), "{}", v.status_line());
        absorb(
            &mut v,
            &AgentEvent::Plan {
                items: items("done"),
            },
            false,
        );
        assert!(v.status_line().contains("plan 1/1"), "{}", v.status_line());
        // A cleared plan takes the meter with it.
        absorb(&mut v, &AgentEvent::Plan { items: vec![] }, false);
        assert!(v.plan.is_none());
    }

    /// A6: Ctrl-O prints tool invocation rows while the detail toggle is
    /// on, keeps a failed call's excerpt and stores the last tool for
    /// Ctrl-E.
    #[test]
    fn verbose_tool_rows_and_the_stored_last_tool() {
        let mut v = View::new("Ka".into(), 120);
        v.verbose = true;
        let started = absorb(
            &mut v,
            &AgentEvent::ToolStarted {
                id: "c1".into(),
                tool: "bash".into(),
                detail: "echo hi".into(),
            },
            false,
        );
        assert_eq!(
            started,
            vec![crate::term::paint::dim(&tool_line("bash", "echo hi"))]
        );

        let failed = absorb(
            &mut v,
            &AgentEvent::ToolFinished {
                id: "c1".into(),
                tool: "bash".into(),
                ok: false,
                ms: 7,
                error: Some("boom\nstack".into()),
                output: None,
            },
            false,
        );
        assert_eq!(failed[0], "  ✗ bash · boom", "{:?}", failed);
        assert_eq!(failed[1], crate::term::paint::dim("  boom"), "{:?}", failed);
        let last = v.last_tool.as_ref().cloned();
        assert_eq!(last.as_ref().map(|l| l.detail.as_str()), Some("echo hi"));
        assert_eq!(
            last.as_ref().and_then(|l| l.error.clone()),
            Some("boom\nstack".to_string())
        );
        assert_eq!(last.as_ref().map(|l| l.ok), Some(false));

        // Toggle off: only the settled row prints.
        v.verbose = false;
        absorb(
            &mut v,
            &AgentEvent::ToolStarted {
                id: "c2".into(),
                tool: "read".into(),
                detail: "a.rs".into(),
            },
            false,
        );
        let quiet = absorb(
            &mut v,
            &AgentEvent::ToolFinished {
                id: "c2".into(),
                tool: "read".into(),
                ok: true,
                ms: 3,
                error: None,
                // A successful call's output is carried but not printed
                // unless verbose is on.
                output: Some("file body".into()),
            },
            false,
        );
        assert_eq!(quiet, vec!["  ✓ read 3ms".to_string()]);
        assert_eq!(
            v.last_tool.as_ref().and_then(|l| l.output.clone()),
            Some("file body".to_string())
        );
    }

    /// Ctrl-E: the stored tool expands to its invocation, its duration and
    /// what the runtime surfaced — a failure's error lines, a success's
    /// output.
    #[test]
    fn expand_tool_lists_the_stored_tool_and_what_it_surfaced() {
        let failed = LastTool {
            tool: "bash".into(),
            detail: "echo hi".into(),
            ms: 7,
            ok: false,
            error: Some("boom\nstack".into()),
            output: None,
        };
        assert_eq!(
            expand_tool(&failed, 40),
            ["· bash · 7ms · failed", "  ▸ echo hi", "  boom", "  stack"]
        );

        let quiet = LastTool {
            ok: true,
            error: None,
            output: Some("file body".into()),
            ..failed
        };
        assert_eq!(
            expand_tool(&quiet, 40),
            ["· bash · 7ms · ok", "  ▸ echo hi", "  file body"]
        );

        // The invocation is cut to the width less its indent, and an empty
        // one prints no row.
        let long = LastTool {
            detail: "x".repeat(60),
            ..quiet
        };
        let rows = expand_tool(&long, 24);
        assert!(rows[1].starts_with("  ▸ "), "{rows:?}");
        assert!(rows[1].chars().count() <= 24, "{rows:?}");
        assert_eq!(
            expand_tool(
                &LastTool {
                    detail: String::new(),
                    ..long
                },
                24
            )
            .len(),
            2
        );
    }
}

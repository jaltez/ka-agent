//! `ka-agent tui`: the full-screen client, the first client built on the
//! operator protocol alone. It reaches the agent through the `attach`
//! stream and `say`, and nothing in-process (`ka_agent_channels::ops`). It
//! shares the inline client's parts instead of copying them, so both
//! terminal clients take the same keys and say the same things: the key
//! table (`term::policy`), the editor and its history, the completion
//! cycle, the key decoder, and the rendering of events into rows
//! (`term::view`).
//!
//! Nothing reaches the terminal as the model wrote it. A row becomes
//! styled runs, every escape sequence but the renderer's own weight and
//! color codes is dropped, and the runs are written into screen cells.

use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use crossterm::execute;
use ka_agent_runtime::AgentEvent;
use ka_agent_runtime::Envelope;
use ka_agent_runtime::paths::Paths;
use ratatui_core::buffer::Buffer;
use ratatui_core::layout::{Position, Rect};
use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::terminal::{Frame, Terminal};
use ratatui_crossterm::CrosstermBackend;
use serde_json::json;
use unicode_width::UnicodeWidthChar as _;

use crate::chat::Backend as Session;
use crate::chat::Incoming;
use crate::chat::{self, PendingCard};
use crate::term;
use crate::term::cards;
use crate::term::complete;
use crate::term::editor::{Editor, History};
use crate::term::keys::{self, Key};
use crate::term::policy::{self, Step};
use crate::term::view::{self, View};

/// Runs of text that share a style: one screen row once it is wrapped.
type Spans = Vec<(String, Style)>;

/// The prompt of the draft's first row; the rows after it indent to match.
const PROMPT: &str = "» ";

/// How often a running turn repaints, for its spinner.
const TICK: Duration = Duration::from_millis(100);

/// How often an idle screen is laid out again, so a resized terminal is
/// followed without a key.
const RESIZE: Duration = Duration::from_millis(250);

/// How long the loop waits when nothing is armed: it never does.
const IDLE: Duration = Duration::from_secs(3600);

/// The asking that follows a first Ctrl-C on an idle prompt.
const QUIT_HINT: &str = "(press Ctrl-C again to quit)";

/// The reverse search's prompt, as the inline client prints it.
const SEARCH: &str = "(reverse-i-search)`";

/// The reverse search while it runs: the query typed so far, and the first
/// history line that matches it.
#[derive(Debug, PartialEq, Eq)]
struct Search {
    query: String,
    hit: String,
}

/// Weight and color as the renderer's codes set them: what a run shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ink {
    color: Color,
    weight: Modifier,
}

impl Ink {
    /// What a cell shows with no code applied.
    const PLAIN: Self = Self {
        color: Color::Reset,
        weight: Modifier::empty(),
    };

    fn style(self) -> Style {
        // The default color is no color code at all.
        if self.color == Color::Reset {
            Style::new().add_modifier(self.weight)
        } else {
            Style::new().fg(self.color).add_modifier(self.weight)
        }
    }

    fn with(self, weight: Modifier) -> Self {
        Self {
            weight: self.weight | weight,
            ..self
        }
    }

    fn without(self, weight: Modifier) -> Self {
        Self {
            weight: self.weight & !weight,
            ..self
        }
    }
}

fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

fn columns(c: char) -> usize {
    c.width().unwrap_or(0)
}

/// The prompt's width in columns: what the draft's later rows indent by.
fn prompt_width() -> usize {
    PROMPT.chars().map(columns).sum()
}

/// Styled runs from a row as the inline client prints it. The only escapes
/// kept are the renderer's weight and color codes; any other escape
/// sequence, and any control character, is dropped, so nothing here can
/// drive the terminal.
fn styled(text: &str) -> Spans {
    let mut spans = Spans::new();
    let (mut run, mut ink) = (String::new(), Ink::PLAIN);
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            '\x1b' => {
                let (after, now) = escape(rest, ink);
                rest = after;
                let now = now.unwrap_or(ink);
                if now != ink {
                    if !run.is_empty() {
                        spans.push((std::mem::take(&mut run), ink.style()));
                    }
                    ink = now;
                }
            }
            '\t' => run.push_str("    "),
            c if c.is_control() => {}
            c => run.push(c),
        }
    }
    if !run.is_empty() {
        spans.push((run, ink.style()));
    }
    spans
}

/// The escape sequence that follows its `ESC`: what comes after it, and
/// the weight and color a code leaves. Anything else is dropped whole.
fn escape(text: &str, ink: Ink) -> (&str, Option<Ink>) {
    let bytes = text.as_bytes();
    match bytes.first() {
        // A control sequence: its parameters, then one final byte.
        Some(b'[') => {
            let end = bytes[1..]
                .iter()
                .position(|b| (0x40..=0x7e).contains(b))
                .map_or(bytes.len(), |at| at + 2);
            let colored = (bytes[end - 1] == b'm').then(|| sgr(&text[1..end - 1], ink));
            (&text[end..], colored)
        }
        // An operating-system command (a notification, a clipboard write):
        // it ends at BEL or at `ESC \`.
        Some(b']') => {
            let end = bytes[1..]
                .iter()
                .position(|b| *b == 0x7 || *b == 0x1b)
                .map_or(bytes.len(), |at| at + 1);
            let end = match bytes.get(end) {
                Some(0x7) => end + 1,
                // `ESC \` closes it; a bare ESC already opens the next one.
                Some(0x1b) if bytes.get(end + 1) == Some(&b'\\') => end + 2,
                _ => end,
            };
            (&text[end..], None)
        }
        // Anything else is two or three bytes: a charset choice, the
        // cursor stack.
        Some(_) => {
            let mut end = 0;
            while bytes.get(end).is_some_and(|b| (0x20..=0x2f).contains(b)) {
                end += 1;
            }
            (&text[(end + usize::from(end < bytes.len()))..], None)
        }
        None => (text, None),
    }
}

/// The SGR codes the shared renderer and the paint helpers emit.
fn sgr(params: &str, ink: Ink) -> Ink {
    params
        .split(';')
        .filter(|p| !p.is_empty())
        .fold(ink, |ink, p| match p.parse::<u8>() {
            Ok(0) => Ink::PLAIN,
            Ok(1) => ink.with(Modifier::BOLD),
            Ok(2) => ink.with(Modifier::DIM),
            Ok(4) => ink.with(Modifier::UNDERLINED),
            Ok(22) => ink.without(Modifier::BOLD | Modifier::DIM),
            Ok(24) => ink.without(Modifier::UNDERLINED),
            Ok(31) => Ink {
                color: Color::Red,
                ..ink
            },
            Ok(36) => Ink {
                color: Color::Cyan,
                ..ink
            },
            Ok(39) => Ink {
                color: Color::Reset,
                ..ink
            },
            _ => ink,
        })
}

/// A row's lines, styled: a row that carries line breaks is several rows.
fn lines_of(text: &str) -> impl Iterator<Item = Spans> {
    text.split('\n').map(styled)
}

/// The same runs, all dim: a hint, a preview, a line of chrome.
fn dimmed(spans: Spans) -> Spans {
    spans.into_iter().map(|(text, _)| (text, dim())).collect()
}

/// Append text to a row, joining it to the run before when both share a
/// style.
fn push(row: &mut Spans, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some((last, last_style)) = row.last_mut()
        && *last_style == style
    {
        last.push_str(text);
    } else {
        row.push((text.to_string(), style));
    }
}

/// Cut styled runs into rows of at most `width` columns: at whitespace
/// when a word does not fit, and inside a word only when the word alone is
/// wider than a row.
fn wrap(spans: &[(String, Style)], width: usize) -> Vec<Spans> {
    let mut rows = Vec::new();
    let mut row = Spans::new();
    let mut col = 0;
    for (text, style) in spans {
        // Tokens alternate between a word and the spaces around it.
        let mut token = String::new();
        let mut spaces = false;
        for c in text.chars() {
            let is_space = c == ' ';
            if token.is_empty() {
                spaces = is_space;
            } else if spaces != is_space {
                col = place(&mut rows, &mut row, col, &token, spaces, *style, width);
                token.clear();
                spaces = is_space;
            }
            token.push(c);
        }
        col = place(&mut rows, &mut row, col, &token, spaces, *style, width);
    }
    rows.push(row);
    rows
}

/// Put one token on the row, starting a new row when it does not fit. The
/// column after it.
fn place(
    rows: &mut Vec<Spans>,
    row: &mut Spans,
    col: usize,
    token: &str,
    spaces: bool,
    style: Style,
    width: usize,
) -> usize {
    let width = width.max(1);
    let taken: usize = token.chars().map(columns).sum();
    if col + taken <= width {
        push(row, token, style);
        return col + taken;
    }
    let col = if col > 0 {
        rows.push(std::mem::take(row));
        0
    } else {
        col
    };
    if spaces {
        // Spaces past the edge are where the row broke; nothing carries
        // over, and a row of nothing but spaces stays empty.
        return col;
    }
    // A word wider than a whole row is cut at each edge it meets.
    let mut cut = String::new();
    let mut cut_width = 0;
    for c in token.chars() {
        if cut_width + columns(c) > width {
            push(row, &cut, style);
            rows.push(std::mem::take(row));
            cut.clear();
            cut_width = 0;
        }
        cut.push(c);
        cut_width += columns(c);
    }
    push(row, &cut, style);
    cut_width
}

/// Write one row into the cells from `x`, stopping at `right`.
fn draw_row(buffer: &mut Buffer, x: u16, y: u16, right: u16, row: &[(String, Style)]) {
    let mut x = x;
    for (text, style) in row {
        for c in text.chars() {
            let w = columns(c) as u16;
            if w == 0 {
                // A combining mark belongs to the cell before it.
                if x > 0 {
                    let joined = format!("{}{c}", buffer[(x - 1, y)].symbol());
                    buffer[(x - 1, y)].set_symbol(&joined);
                }
                continue;
            }
            if x + w > right {
                return;
            }
            let cell = &mut buffer[(x, y)];
            cell.set_symbol(c.encode_utf8(&mut [0u8; 4]));
            cell.set_style(*style);
            // The cells after a wide symbol are skipped when it is drawn.
            for i in 1..w {
                buffer[(x + i, y)].reset();
            }
            x += w;
        }
    }
}

/// Everything on screen, as the inline client would print it.
struct Screen {
    /// The transcript: one entry per permanent row.
    transcript: Vec<Spans>,
    /// The transcript wrapped at `wrapped_at` columns, up to `wrapped_from`.
    wrapped: Vec<Spans>,
    wrapped_from: usize,
    wrapped_at: usize,
    view: View,
    /// Ctrl-T: streamed thinking joins the transcript.
    thinking: bool,
    /// The completion candidates while a Tab cycle runs, on the row above
    /// the status line.
    hint: Option<String>,
    /// The reverse search while it runs: its prompt takes the draft's row.
    search: Option<Search>,
}

impl Screen {
    fn new(name: String) -> Self {
        Self {
            transcript: Vec::new(),
            wrapped: Vec::new(),
            wrapped_from: 0,
            wrapped_at: 0,
            view: View::new(name, 80),
            thinking: false,
            hint: None,
            search: None,
        }
    }

    /// One envelope: the rows the inline client prints permanently, the
    /// card it may carry included.
    fn show(&mut self, env: &Envelope) {
        for row in view::absorb(&mut self.view, &env.ev, self.thinking)
            .into_iter()
            .chain(cards::lines(env))
        {
            self.transcript.extend(lines_of(&row));
        }
    }

    /// The transcript wrapped for `width` columns, wrapping only what
    /// changed since the last ask.
    fn rows(&mut self, width: usize) -> &[Spans] {
        if self.wrapped_at != width {
            self.wrapped.clear();
            self.wrapped_from = 0;
            self.wrapped_at = width;
        }
        while self.wrapped_from < self.transcript.len() {
            let row = &self.transcript[self.wrapped_from];
            let mut wrapped = wrap(row, width);
            self.wrapped.append(&mut wrapped);
            self.wrapped_from += 1;
        }
        &self.wrapped
    }

    /// The line the operator submitted, as the inline client prints it.
    fn said(&mut self, line: &str) {
        for (i, spans) in lines_of(&line.replace('\n', "⏎")).enumerate() {
            let mut row = vec![(if i == 0 { PROMPT } else { "  " }.to_string(), dim())];
            row.extend(dimmed(spans));
            self.transcript.push(row);
        }
    }

    fn note(&mut self, text: &str) {
        self.transcript.extend(
            text.split('\n')
                .map(|line| dimmed(styled(&format!("· {line}")))),
        );
    }

    /// Rows as they come, dim and without a bullet: an expanded tool.
    fn plain(&mut self, text: &str) {
        self.transcript.extend(lines_of(text).map(dimmed));
    }

    fn clear(&mut self) {
        self.transcript.clear();
        self.wrapped.clear();
        self.wrapped_from = 0;
    }
}

/// The draft's rows, and where the cursor is on them (its row, and its
/// column from the screen's left edge).
type Draft = (Vec<Spans>, (usize, usize));

/// The draft: the prompt, then its rows; a pasted newline shows as it does
/// in the inline client.
fn draft_rows(editor: &Editor, width: usize) -> Draft {
    let (ranges, (row, col)) = editor.layout(width.saturating_sub(prompt_width()).max(1));
    let chars: Vec<char> = editor.text().chars().collect();
    let rows = ranges
        .iter()
        .enumerate()
        .map(|(i, (start, end))| {
            let text: String = chars[*start..*end]
                .iter()
                .map(|c| if *c == '\n' { '⏎' } else { *c })
                .collect();
            let prompt = if i == 0 { PROMPT } else { "  " };
            vec![(prompt.to_string(), bold()), (text, Style::new())]
        })
        .collect();
    (rows, (row, prompt_width() + col))
}

/// The reverse search on the draft's row: the prompt, the query, and the
/// first history line that matches it; the cursor after the query.
fn search_row(search: &Search) -> Draft {
    let row = vec![
        (SEARCH.to_string(), dim()),
        (search.query.clone(), Style::new()),
        ("': ".to_string(), dim()),
        (search.hit.clone(), Style::new()),
    ];
    let col = columns_of(SEARCH) + columns_of(&search.query);
    (vec![row], (0, col))
}

fn columns_of(text: &str) -> usize {
    text.chars().map(columns).sum()
}

/// Where everything sits on one frame.
#[derive(Debug, PartialEq, Eq)]
struct Layout {
    /// The newest transcript rows, flush with the bottom of their space.
    transcript: Rect,
    /// The end of the answer streaming in, while a turn runs.
    preview: Rect,
    /// The quit hint, the completion candidates, or what the agent is doing.
    note: Rect,
    status: Rect,
    draft: Rect,
    cursor: Position,
}

/// The frame, decided before anything is written.
struct Picture {
    /// The transcript rows on screen, the oldest first.
    transcript_from: usize,
    /// The streamed answer's rows on screen, the oldest first.
    preview: Vec<Spans>,
    /// The quit hint, the completion candidates, or what the agent is doing.
    note: Option<String>,
    draft: Vec<Spans>,
    place: Layout,
}

/// Decide the frame for `area`. Fixed at the bottom come the draft and the
/// status line, above them one row for the quit hint, the completion
/// candidates or the activity; the answer streaming in takes what it needs
/// of the rest, and the transcript keeps what is left, its newest row right
/// above: a finished answer settles where it streamed.
fn compose(screen: &mut Screen, editor: &Editor, quit_armed: bool, area: Rect) -> Picture {
    if screen.view.running {
        screen.view.tick();
    }
    let width = area.width as usize;
    screen.view.width = width;
    // While the reverse search runs, its prompt takes the draft's row.
    let (draft, (cursor_row, cursor_col)) = match &screen.search {
        Some(search) => search_row(search),
        None => draft_rows(editor, width),
    };
    let note = if quit_armed {
        Some(QUIT_HINT.to_string())
    } else {
        screen.hint.clone().or_else(|| {
            let activity = screen.view.activity_line();
            (!activity.is_empty()).then_some(activity)
        })
    };
    let preview = if screen.view.running && !screen.view.partial.is_empty() {
        screen
            .view
            .partial
            .split('\n')
            .flat_map(|line| wrap(&dimmed(styled(line)), width))
            .collect()
    } else {
        Vec::new()
    };
    let transcript = screen.rows(width).len();

    let draft_h = u16::try_from(draft.len())
        .unwrap_or(u16::MAX)
        .min(area.height);
    let status_h = u16::from(area.height > draft_h);
    let note_h = u16::from(note.is_some() && area.height > draft_h + status_h);
    let bottom = area.y + area.height;
    let draft_at = bottom - draft_h;
    let status_at = draft_at - status_h;
    let note_at = status_at - note_h;
    let above = note_at.saturating_sub(area.y);
    let preview_h = u16::try_from(preview.len()).unwrap_or(u16::MAX).min(above);
    let transcript_h = (above - preview_h).min(u16::try_from(transcript).unwrap_or(u16::MAX));

    let cursor = Position::new(
        (area.x + cursor_col as u16).min(area.x + area.width),
        draft_at + (cursor_row as u16).min(draft_h.saturating_sub(1)),
    );
    Picture {
        transcript_from: transcript.saturating_sub(transcript_h as usize),
        preview,
        note,
        draft,
        place: Layout {
            transcript: Rect::new(
                area.x,
                note_at - preview_h - transcript_h,
                area.width,
                transcript_h,
            ),
            preview: Rect::new(area.x, note_at - preview_h, area.width, preview_h),
            note: Rect::new(area.x, note_at, area.width, note_h),
            status: Rect::new(area.x, status_at, area.width, status_h),
            draft: Rect::new(area.x, draft_at, area.width, draft_h),
            cursor,
        },
    }
}

/// An operator surface over the chat: the palette, or one panel.
#[derive(Debug)]
enum Overlay {
    Palette { at: usize },
    Panel(Box<Panel>),
}

/// One operator panel: its rows, its selectable items and the keys it takes.
#[derive(Debug)]
struct Panel {
    kind: PanelKind,
    title: String,
    /// Read-only rows below the items (a status report, a log tail, a table).
    lines: Vec<String>,
    items: Vec<PanelItem>,
    at: usize,
    /// First read-only line shown; ↑/↓ scroll a panel with no items.
    offset: usize,
    /// The models panel's cycle lists (mode and effort).
    choices: Option<Choices>,
    /// The snooze prompt's text while it is open.
    prompt: Option<String>,
    footer: String,
    error: Option<String>,
}

/// The models panel's cycle lists and current values.
#[derive(Debug, Clone)]
struct Choices {
    modes: Vec<String>,
    mode: String,
    efforts: Vec<String>,
    effort: Option<String>,
}

/// The next mode in the panel's cycle (wrapping), or the first when the
/// current one is not in the list.
fn next_mode(choices: &Choices) -> String {
    if choices.modes.is_empty() {
        return choices.mode.clone();
    }
    match choices.modes.iter().position(|m| *m == choices.mode) {
        Some(i) => choices.modes[(i + 1) % choices.modes.len()].clone(),
        None => choices.modes[0].clone(),
    }
}

/// The next effort in the panel's cycle; after the last level it clears
/// back to the model's own default (`""`).
fn next_effort(choices: &Choices) -> String {
    let current = choices.effort.clone().unwrap_or_default();
    if choices.efforts.is_empty() {
        return current;
    }
    match choices.efforts.iter().position(|e| *e == current) {
        Some(i) if i + 1 < choices.efforts.len() => choices.efforts[i + 1].clone(),
        Some(_) => String::new(),
        None => choices.efforts[0].clone(),
    }
}

/// One selectable row: the operation id, the row as shown, and what the
/// keys do to it.
#[derive(Clone, Debug)]
struct PanelItem {
    id: String,
    row: String,
    action: ItemAction,
    /// What the pause key will do next.
    paused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ItemAction {
    QueueRemove,
    Approval,
    MemoryCandidate,
    MemoryEntry,
    TaskCron,
    TaskTrigger,
    TaskReminder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PanelKind {
    Status,
    Queue,
    Approvals,
    Tasks,
    Memory,
    Models,
    Logs,
    Usage,
    Audit,
}

/// The palette's entries, in order.
const PANELS: [(&str, PanelKind); 9] = [
    ("status", PanelKind::Status),
    ("queue", PanelKind::Queue),
    ("approvals", PanelKind::Approvals),
    ("tasks", PanelKind::Tasks),
    ("memory", PanelKind::Memory),
    ("models", PanelKind::Models),
    ("logs", PanelKind::Logs),
    ("usage", PanelKind::Usage),
    ("audit", PanelKind::Audit),
];

/// One admin request from a panel. A sync request on a healthy host is a
/// few milliseconds; the 3 s cap keeps a wedged one from freezing the
/// client for longer.
fn panel_request(paths: &Paths, req: &serde_json::Value) -> Result<serde_json::Value, String> {
    crate::admin::request(paths, req).map_err(|e| e.to_string())
}

/// Fetch one panel from the running host: the daemon, or the TUI's own
/// local host, which serves the same admin socket.
fn open_panel(paths: &Paths, kind: PanelKind) -> Panel {
    let (title, op, footer) = match kind {
        PanelKind::Status => ("status", "status", "r refresh · Esc palette · q close"),
        PanelKind::Queue => (
            "queue",
            "queue",
            "↑↓ select · x remove · c clear · r refresh · Esc palette · q close",
        ),
        PanelKind::Approvals => (
            "approvals",
            "approvals",
            "↑↓ select · y allow · n deny · s session · r refresh · Esc palette · q close",
        ),
        PanelKind::Tasks => (
            "tasks",
            "tasks",
            "↑↓ select · p pause/resume · t run now · s snooze · x remove · r refresh · Esc palette · q close",
        ),
        PanelKind::Memory => (
            "memory",
            "memory",
            "↑↓ select · y accept · n reject · x forget · u undo · r refresh · Esc palette · q close",
        ),
        PanelKind::Models => (
            "models",
            "model",
            "m mode · e effort · r refresh · Esc palette · q close",
        ),
        PanelKind::Logs => (
            "logs",
            "logs",
            "↑↓ scroll · r refresh · Esc palette · q close",
        ),
        PanelKind::Usage => (
            "usage",
            "usage",
            "↑↓ scroll · r refresh · Esc palette · q close",
        ),
        PanelKind::Audit => (
            "audit",
            "audit",
            "↑↓ scroll · r refresh · Esc palette · q close",
        ),
    };
    let mut panel = Panel {
        kind,
        title: title.into(),
        lines: Vec::new(),
        items: Vec::new(),
        at: 0,
        offset: 0,
        choices: None,
        prompt: None,
        footer: footer.into(),
        error: None,
    };
    match panel_request(paths, &json!({ "op": op })) {
        Ok(v) => fill_panel(&mut panel, &v),
        Err(e) => panel.error = Some(e),
    }
    panel
}

/// Turn one operation's reply into the panel's rows.
fn fill_panel(panel: &mut Panel, v: &serde_json::Value) {
    if v["ok"] != json!(true) {
        panel.error = Some(
            v["error"]
                .as_str()
                .unwrap_or("the host refused the request")
                .to_string(),
        );
        return;
    }
    panel.offset = 0;
    panel.choices = None;
    match panel.kind {
        PanelKind::Status => {
            let r = &v["report"];
            let text = |k: &str| r[k].as_str().unwrap_or("").to_string();
            let model = r["model"].as_str().unwrap_or("(none)");
            let budget = match r["limit_usd"].as_f64() {
                Some(cap) => format!(
                    "${:.4} of ${cap:.2}",
                    r["spent_usd"].as_f64().unwrap_or(0.0)
                ),
                None => format!("${:.4}", r["spent_usd"].as_f64().unwrap_or(0.0)),
            };
            panel.lines = vec![
                format!("state      {}", text("status")),
                format!("mode       {}", text("mode")),
                format!("model      {model}"),
                format!("persona    {}", text("persona")),
                format!(
                    "worker     {}",
                    if r["worker_running"].as_bool().unwrap_or(false) {
                        "running"
                    } else {
                        "stopped"
                    }
                ),
                format!("queue      {} waiting", r["queue"].as_i64().unwrap_or(0)),
                format!(
                    "approvals  {} pending",
                    r["pending_approvals"].as_i64().unwrap_or(0)
                ),
                format!("today      {budget}"),
                format!("session    {}", text("session_id")),
            ];
        }
        PanelKind::Queue => {
            let items = v["queue"].as_array().cloned().unwrap_or_default();
            if items.is_empty() {
                panel.lines = vec!["the queue is empty".into()];
            }
            panel.items = items
                .iter()
                .map(|q| PanelItem {
                    id: q["id"].as_str().unwrap_or("").to_string(),
                    row: format!(
                        "{}  {}  {}",
                        q["id"]
                            .as_str()
                            .map(ka_agent_core::ids::short_id)
                            .unwrap_or_default(),
                        q["source"].as_str().unwrap_or(""),
                        q["text"].as_str().unwrap_or("")
                    ),
                    action: ItemAction::QueueRemove,
                    paused: false,
                })
                .collect();
        }
        PanelKind::Approvals => {
            let items = v["approvals"].as_array().cloned().unwrap_or_default();
            if items.is_empty() {
                panel.lines = vec!["nothing waiting — no engine is blocked on an ask".into()];
            }
            panel.items = items
                .iter()
                .map(|a| PanelItem {
                    id: a["id"].as_str().unwrap_or("").to_string(),
                    row: format!(
                        "{}{}",
                        a["question"].as_str().unwrap_or(""),
                        if a["escalated"].as_bool().unwrap_or(false) {
                            "  (escalated)"
                        } else {
                            ""
                        }
                    ),
                    action: ItemAction::Approval,
                    paused: false,
                })
                .collect();
        }
        PanelKind::Tasks => {
            let mut items = Vec::new();
            for t in v["tasks"].as_array().cloned().unwrap_or_default() {
                let kind = t["kind"].as_str().unwrap_or("");
                items.push(PanelItem {
                    id: t["id"].as_str().unwrap_or("").to_string(),
                    row: format!(
                        "{}  {}  {}{}",
                        t["label"].as_str().unwrap_or(kind),
                        t["next"].as_str().unwrap_or("-"),
                        t["title"].as_str().unwrap_or(""),
                        t["contract"]
                            .as_str()
                            .map(|c| format!(" · ⛨ {c}"))
                            .unwrap_or_default()
                    ),
                    action: if kind == "reminder" {
                        ItemAction::TaskReminder
                    } else {
                        ItemAction::TaskCron
                    },
                    paused: t["paused"].as_bool().unwrap_or(false),
                });
            }
            for t in v["triggers"].as_array().cloned().unwrap_or_default() {
                items.push(PanelItem {
                    id: t["id"].as_str().unwrap_or("").to_string(),
                    row: format!(
                        "{}  {}  {}{}",
                        t["kind"].as_str().unwrap_or("trigger"),
                        t["next"].as_str().unwrap_or("-"),
                        t["title"].as_str().unwrap_or(""),
                        t["contract"]
                            .as_str()
                            .map(|c| format!(" · ⛨ {c}"))
                            .unwrap_or_default()
                    ),
                    action: ItemAction::TaskTrigger,
                    paused: t["paused"].as_bool().unwrap_or(false),
                });
            }
            if items.is_empty() {
                panel.lines = vec!["nothing scheduled".into()];
            }
            panel.items = items;
        }
        PanelKind::Memory => {
            let mut items = Vec::new();
            for c in v["candidates"].as_array().cloned().unwrap_or_default() {
                items.push(PanelItem {
                    id: c["id"].as_str().unwrap_or("").to_string(),
                    row: format!(
                        "candidate  {} ({})  {}",
                        c["source"].as_str().unwrap_or(""),
                        c["role"].as_str().unwrap_or(""),
                        c["text"].as_str().unwrap_or("")
                    ),
                    action: ItemAction::MemoryCandidate,
                    paused: false,
                });
            }
            for e in v["entries"].as_array().cloned().unwrap_or_default() {
                items.push(PanelItem {
                    id: e["id"].as_str().unwrap_or("").to_string(),
                    row: format!(
                        "entry  {}  {}",
                        e["file"].as_str().unwrap_or(""),
                        e["text"].as_str().unwrap_or("")
                    ),
                    action: ItemAction::MemoryEntry,
                    paused: false,
                });
            }
            let mut lines = vec![format!(
                "memory     {}B / {}B{}",
                v["total_bytes"].as_u64().unwrap_or(0),
                v["budget_bytes"].as_u64().unwrap_or(0),
                if v["truncated"].as_bool().unwrap_or(false) {
                    " (truncated)"
                } else {
                    ""
                }
            )];
            let log = v["log"].as_array().cloned().unwrap_or_default();
            for c in log.iter().take(5) {
                lines.push(format!(
                    "commit     {} {}",
                    c["hash"]
                        .as_str()
                        .map(ka_agent_core::ids::short_id)
                        .unwrap_or_default(),
                    c["subject"].as_str().unwrap_or("")
                ));
            }
            if items.is_empty() {
                lines.insert(0, "no candidates, no accepted entries".into());
            }
            panel.lines = lines;
            panel.items = items;
        }
        PanelKind::Models => {
            let m = &v["model"];
            let key = match m["key"]["state"].as_str() {
                Some("missing") => format!("missing {}", m["key"]["env"].as_str().unwrap_or("")),
                Some(state) => state.to_string(),
                None => "-".into(),
            };
            let first = m["persona"]
                .as_str()
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            panel.lines = vec![
                format!("model      {}", m["model"].as_str().unwrap_or("(none)")),
                format!("key        {key}"),
                format!("mode       {}", m["mode"].as_str().unwrap_or("")),
                format!(
                    "effort     {}",
                    m["effort"].as_str().unwrap_or("model default")
                ),
                format!(
                    "providers  {}",
                    m["providers"].as_array().map(|a| a.len()).unwrap_or(0)
                ),
                format!("persona    {first}"),
            ];
            panel.choices = Some(Choices {
                modes: m["modes"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|x| x["name"].as_str().map(str::to_string))
                    .collect(),
                mode: m["mode"].as_str().unwrap_or("").to_string(),
                efforts: m["efforts"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect(),
                effort: m["effort"].as_str().map(str::to_string),
            });
        }
        PanelKind::Logs => {
            let logs = &v["logs"];
            let mut lines = vec![format!(
                "{} · {} lines",
                logs["path"].as_str().unwrap_or(""),
                logs["total_lines"].as_u64().unwrap_or(0)
            )];
            lines.extend(
                logs["tail"]
                    .as_str()
                    .unwrap_or("")
                    .lines()
                    .map(str::to_string),
            );
            panel.lines = lines;
        }
        PanelKind::Usage => {
            let usage = &v["usage"];
            let cap = usage["cap_daily_usd"].as_f64();
            let today = usage["today_cost"].as_f64().unwrap_or(0.0);
            panel.lines.push(match cap {
                Some(c) => format!("today      ${today:.4} of ${c:.2}"),
                None => format!("today      ${today:.4} (no cap)"),
            });
            for u in usage["users"].as_array().cloned().unwrap_or_default() {
                panel.lines.push(format!(
                    "user       {:<16} {} tok  ${:.4}  {}",
                    u["user"].as_str().unwrap_or(""),
                    u["tokens"].as_u64().unwrap_or(0),
                    u["cost"].as_f64().unwrap_or(0.0),
                    u["quota_daily_usd"]
                        .as_f64()
                        .map(|q| format!("${q:.2}/day"))
                        .unwrap_or_else(|| "role/profile".into())
                ));
            }
            panel.lines.push(String::new());
            let rows = usage["rows"].as_array().cloned().unwrap_or_default();
            for r in rows.iter().rev().take(30) {
                panel.lines.push(format!(
                    "{}  {:<14} {:<20} {:>3}t  ${:.4}",
                    r["day"].as_str().unwrap_or(""),
                    r["user"].as_str().unwrap_or(""),
                    r["model"].as_str().unwrap_or(""),
                    r["turns"].as_u64().unwrap_or(0),
                    r["cost"].as_f64().unwrap_or(0.0)
                ));
            }
        }
        PanelKind::Audit => {
            for r in v["audit"].as_array().cloned().unwrap_or_default() {
                panel.lines.push(format!(
                    "{}  {}  {}  {}",
                    r["at"].as_str().unwrap_or(""),
                    r["actor"].as_str().unwrap_or(""),
                    r["action"].as_str().unwrap_or(""),
                    r["subject"].as_str().unwrap_or("")
                ));
            }
            if panel.lines.is_empty() {
                panel.lines.push("no audit records".into());
            }
        }
    }
    if panel.at >= panel.items.len() {
        panel.at = 0;
    }
}

/// Apply one key to a panel: selection, refresh, or its mutation.
fn panel_key(paths: &Paths, panel: &mut Panel, key: &Key) {
    let item = panel.items.get(panel.at).cloned();
    let refresh = match key {
        Key::Up | Key::Char('k') => {
            if panel.items.is_empty() {
                if panel.offset > 0 {
                    panel.offset -= 1;
                }
            } else if panel.at > 0 {
                panel.at -= 1;
            }
            false
        }
        Key::Down | Key::Char('j') => {
            if panel.items.is_empty() {
                if panel.offset + 1 < panel.lines.len() {
                    panel.offset += 1;
                }
            } else if panel.at + 1 < panel.items.len() {
                panel.at += 1;
            }
            false
        }
        Key::Char('r') => true,
        Key::Char('c') if panel.kind == PanelKind::Queue => {
            let _ = panel_request(paths, &json!({ "op": "queue_clear" }));
            true
        }
        Key::Char('u') if panel.kind == PanelKind::Memory => {
            let _ = panel_request(paths, &json!({ "op": "memory_undo" }));
            true
        }
        Key::Char('y') => decide(paths, item.as_ref(), "y"),
        Key::Char('n') => decide(paths, item.as_ref(), "n"),
        Key::Char('s') => match item.as_ref().map(|i| i.action) {
            Some(ItemAction::TaskReminder) => {
                panel.prompt = Some(String::new());
                false
            }
            _ => decide(paths, item.as_ref(), "session"),
        },
        Key::Char('m') => match &panel.choices {
            Some(choices) => {
                let next = next_mode(choices);
                let _ = panel_request(paths, &json!({ "op": "model_mode", "mode": next }));
                true
            }
            None => false,
        },
        Key::Char('e') => match &panel.choices {
            Some(choices) => {
                let next = next_effort(choices);
                let _ = panel_request(paths, &json!({ "op": "model_effort", "level": next }));
                true
            }
            None => false,
        },
        Key::Char('x') => remove_item(paths, item.as_ref()),
        Key::Char('p') => pause_item(paths, item.as_ref()),
        Key::Char('t') => run_item(paths, item.as_ref()),
        _ => false,
    };
    if refresh {
        let kind = panel.kind;
        *panel = open_panel(paths, kind);
    }
}

/// Submit the open snooze prompt: `task_snooze` for the selected reminder,
/// then the panel is the host's again (a refusal shows in its error row).
fn submit_snooze(paths: &Paths, panel: &mut Panel) {
    let Some(when) = panel.prompt.take() else {
        return;
    };
    let Some(item) = panel.items.get(panel.at).cloned() else {
        return;
    };
    let reply = panel_request(
        paths,
        &json!({ "op": "task_snooze", "id": item.id.as_str(), "when": when }),
    );
    let kind = panel.kind;
    let mut fresh = open_panel(paths, kind);
    if let Ok(v) = reply
        && v["ok"] != json!(true)
    {
        fresh.error = Some(match v["error"].as_str() {
            Some(e) => e.to_string(),
            None => format!("snooze: {}", v["outcome"].as_str().unwrap_or("not applied")),
        });
    }
    *panel = fresh;
}

/// The y/n/s keys: an approval decision, or a memory review decision.
fn decide(paths: &Paths, item: Option<&PanelItem>, decision: &str) -> bool {
    let Some(item) = item else { return false };
    let req = match (item.action, decision) {
        (ItemAction::Approval, _) => json!({
            "op": "approval_decide",
            "id": item.id.as_str(),
            "decision": decision,
        }),
        (ItemAction::MemoryCandidate, "y") => json!({
            "op": "memory_candidate",
            "id": item.id.as_str(),
            "decision": "y",
        }),
        (ItemAction::MemoryCandidate, "n") => json!({
            "op": "memory_candidate",
            "id": item.id.as_str(),
            "decision": "n",
        }),
        _ => return false,
    };
    let _ = panel_request(paths, &req);
    true
}

/// The x key: drop the selected row from its list.
fn remove_item(paths: &Paths, item: Option<&PanelItem>) -> bool {
    let Some(item) = item else { return false };
    let req = match item.action {
        ItemAction::QueueRemove => {
            json!({ "op": "queue_remove", "id": item.id.as_str() })
        }
        ItemAction::MemoryEntry => {
            json!({ "op": "memory_forget", "id": item.id.as_str() })
        }
        ItemAction::TaskCron => json!({
            "op": "task_cron",
            "id": item.id.as_str(),
            "action": "remove",
        }),
        ItemAction::TaskTrigger => json!({
            "op": "task_trigger",
            "id": item.id.as_str(),
            "action": "remove",
        }),
        ItemAction::TaskReminder => json!({ "op": "task_cancel", "id": item.id.as_str() }),
        _ => return false,
    };
    let _ = panel_request(paths, &req);
    true
}

/// The p key: pause or resume a cron or trigger.
fn pause_item(paths: &Paths, item: Option<&PanelItem>) -> bool {
    let Some(item) = item else { return false };
    let action = if item.paused { "resume" } else { "pause" };
    let req = match item.action {
        ItemAction::TaskCron => json!({
            "op": "task_cron",
            "id": item.id.as_str(),
            "action": action,
        }),
        ItemAction::TaskTrigger => json!({
            "op": "task_trigger",
            "id": item.id.as_str(),
            "action": action,
        }),
        _ => return false,
    };
    let _ = panel_request(paths, &req);
    true
}

/// The t key: arm a cron or trigger for the next tick.
fn run_item(paths: &Paths, item: Option<&PanelItem>) -> bool {
    let Some(item) = item else { return false };
    let req = match item.action {
        ItemAction::TaskCron => json!({
            "op": "task_cron",
            "id": item.id.as_str(),
            "action": "trigger",
        }),
        ItemAction::TaskTrigger => json!({
            "op": "task_trigger",
            "id": item.id.as_str(),
            "action": "trigger",
        }),
        _ => return false,
    };
    let _ = panel_request(paths, &req);
    true
}

/// Paint the overlay over the whole frame: the chat is modal while a panel
/// is open, so every cell is rewritten. Returns the cursor's row.
fn draw_overlay(buffer: &mut Buffer, area: Rect, overlay: &Overlay) -> Position {
    buffer.reset();
    let right = area.right();
    let mut y = area.y;
    let line = |buffer: &mut Buffer, y: &mut u16, spans: &[(String, Style)]| {
        if *y < area.bottom() {
            draw_row(buffer, area.x, *y, right, spans);
            *y += 1;
        }
    };
    match overlay {
        Overlay::Palette { at } => {
            line(buffer, &mut y, &[(String::from("operator panels"), bold())]);
            line(buffer, &mut y, &[(String::new(), dim())]);
            for (i, (name, _)) in PANELS.iter().enumerate() {
                let (mark, style) = if i == *at {
                    ("▸ ", Style::new().add_modifier(Modifier::REVERSED))
                } else {
                    ("  ", Style::new())
                };
                line(buffer, &mut y, &[(format!("{mark}{name}"), style)]);
            }
            line(buffer, &mut y, &[(String::new(), dim())]);
            line(
                buffer,
                &mut y,
                &[(String::from("↑↓ move · Enter open · q close"), dim())],
            );
            Position::new(0, area.y + 2 + *at as u16)
        }
        Overlay::Panel(panel) => {
            line(buffer, &mut y, &[(panel.title.clone(), bold())]);
            if let Some(e) = &panel.error {
                line(
                    buffer,
                    &mut y,
                    &[(format!("! {e}"), Style::new().fg(Color::Red))],
                );
            }
            for (i, item) in panel.items.iter().enumerate() {
                let style = if i == panel.at {
                    Style::new().add_modifier(Modifier::REVERSED)
                } else {
                    Style::new()
                };
                line(buffer, &mut y, &[(item.row.clone(), style)]);
            }
            for row in panel.lines.iter().skip(panel.offset) {
                line(buffer, &mut y, &[(row.clone(), Style::new())]);
            }
            if area.height == 0 {
                return Position::new(0, area.y);
            }
            match &panel.prompt {
                Some(text) => {
                    let row = area.bottom().saturating_sub(2);
                    if area.height >= 2 {
                        draw_row(
                            buffer,
                            area.x,
                            row,
                            right,
                            &[(format!("snooze when › {text}"), Style::new())],
                        );
                    }
                    draw_row(
                        buffer,
                        area.x,
                        area.bottom() - 1,
                        right,
                        &[(String::from("Enter snooze · Esc cancel"), dim())],
                    );
                    let prefix: usize = "snooze when › ".chars().map(columns).sum();
                    let typed: usize = text.chars().map(columns).sum();
                    Position::new(((prefix + typed) as u16).min(right.saturating_sub(1)), row)
                }
                None => {
                    draw_row(
                        buffer,
                        area.x,
                        area.bottom() - 1,
                        right,
                        &[(panel.footer.clone(), dim())],
                    );
                    Position::new(
                        0,
                        (area.y + 1 + panel.at as u16).min(area.bottom().saturating_sub(1)),
                    )
                }
            }
        }
    }
}

/// Paint one frame.
fn draw(
    screen: &mut Screen,
    editor: &Editor,
    quit_armed: bool,
    overlay: Option<&Overlay>,
    frame: &mut Frame<'_>,
) {
    let mut picture = compose(screen, editor, quit_armed, frame.area());
    let place = &picture.place;
    let right = place.transcript.right();
    let status = dimmed(styled(&screen.view.status_line()));
    let buffer = frame.buffer_mut();
    let transcript = screen.rows(place.transcript.width as usize);
    for (i, row) in transcript[picture.transcript_from..].iter().enumerate() {
        draw_row(
            buffer,
            place.transcript.x,
            place.transcript.y + i as u16,
            right,
            row,
        );
    }
    let shown_from = picture
        .preview
        .len()
        .saturating_sub(place.preview.height as usize);
    for (i, row) in picture.preview[shown_from..].iter().enumerate() {
        draw_row(
            buffer,
            place.preview.x,
            place.preview.y + i as u16,
            right,
            row,
        );
    }
    if let Some(note) = picture.note.take() {
        draw_row(
            buffer,
            place.note.x,
            place.note.y,
            right,
            &dimmed(styled(&note)),
        );
    }
    if place.status.height > 0 {
        draw_row(buffer, place.status.x, place.status.y, right, &status);
    }
    for (i, row) in picture.draft.iter().enumerate() {
        draw_row(buffer, place.draft.x, place.draft.y + i as u16, right, row);
    }
    if let Some(overlay) = overlay {
        let area = frame.area();
        let position = draw_overlay(frame.buffer_mut(), area, overlay);
        frame.set_cursor_position(position);
        return;
    }
    frame.set_cursor_position(place.cursor);
}

/// Raw mode and the alternate screen, with the two reports the key decoder
/// reads (bracketed paste and focus).
fn enter_screen() -> bool {
    let mut stdout = std::io::stdout();
    if crossterm::terminal::enable_raw_mode().is_err() {
        return false;
    }
    if execute!(
        stdout,
        crossterm::terminal::EnterAlternateScreen,
        crossterm::event::EnableBracketedPaste,
        crossterm::event::EnableFocusChange
    )
    .is_err()
    {
        let _ = crossterm::terminal::disable_raw_mode();
        return false;
    }
    true
}

/// The way back. Also run from the panic hook, before the message prints.
fn leave_screen() {
    let mut stdout = std::io::stdout();
    let _ = execute!(
        stdout,
        crossterm::event::DisableFocusChange,
        crossterm::event::DisableBracketedPaste,
        crossterm::terminal::LeaveAlternateScreen
    );
    let _ = crossterm::terminal::disable_raw_mode();
}

/// Why the loop ended.
#[derive(Debug, PartialEq, Eq)]
enum Left {
    Quit,
    /// The daemon closed the stream, or the keys ended.
    Closed,
    /// Nothing more can be drawn, the agent stopped taking lines, or the
    /// terminal could not be taken back from an external editor.
    Failed,
}

/// The screen as ratatui draws it. A fresh one paints every cell of its
/// first frame: that is what an emptied screen needs.
fn screen_terminal() -> std::io::Result<Terminal<CrosstermBackend<std::io::Stdout>>> {
    Terminal::new(CrosstermBackend::new(std::io::stdout()))
}

/// `ka-agent tui`: the full-screen client. A terminal on both ends, please.
pub async fn tui(config: PathBuf, scenario: Option<PathBuf>) -> std::process::ExitCode {
    if !term::raw::is_tty() {
        eprintln!("ka-agent tui needs a terminal");
        return std::process::ExitCode::FAILURE;
    }
    let paths = Paths::new(Paths::default_root());
    let mut backend = match Session::open(&paths, &config, scenario).await {
        Ok(backend) => backend,
        Err(code) => return code,
    };
    let attached = backend.is_attached();
    let (workspace, models, commands) = chat::completion_context(&backend, &paths, &config);
    if !enter_screen() {
        backend.close();
        eprintln!("ka-agent tui cannot take over this terminal");
        return std::process::ExitCode::FAILURE;
    }
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        leave_screen();
        previous_hook(info);
    }));
    let mut terminal = match screen_terminal() {
        Ok(terminal) => terminal,
        Err(e) => {
            leave_screen();
            backend.close();
            eprintln!("ka-agent tui cannot draw on this terminal: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };

    let (mut keys, keys_pause) = keys::spawn_reader();
    let mut screen = Screen::new(chat::persona_name());
    let mut editor = Editor::default();
    let mut history = History::load(term::history_path());
    let mut cycle = complete::Cycle::default();
    let mut search: Option<String> = None;
    let mut pending_card: Option<PendingCard> = None;
    let mut quit_armed = None;
    let mut busy = false;
    // The palette or one operator panel, drawn over the chat.
    let mut overlay: Option<Overlay> = None;
    // Why the loop failed, said once the screen is given back.
    let mut why: Option<String> = None;
    // The terminal's size when the screen was last painted, and whether
    // the idle tick alone woke this pass.
    let (mut painted_at, mut idle_tick) = (None, false);
    let left = loop {
        // While the reverse search runs, its prompt shows the query typed
        // so far and the first history line that matches it.
        screen.search = search.as_ref().map(|query| Search {
            query: query.clone(),
            hit: history.search(query).first().cloned().unwrap_or_default(),
        });
        // Every pass paints first: the first frame never waits for an
        // event, and whatever the last one changed is on screen before
        // the next is read. The idle tick paints a resized terminal alone.
        let size = terminal_size::terminal_size();
        if !idle_tick || size != painted_at {
            if let Err(e) = terminal.draw(|frame| {
                draw(
                    &mut screen,
                    &editor,
                    quit_armed.is_some(),
                    overlay.as_ref(),
                    frame,
                )
            }) {
                why = Some(format!("cannot draw on this terminal: {e}"));
                break Left::Failed;
            }
            painted_at = size;
        }
        idle_tick = false;
        // The quit hint leaves with the arming; nothing else changes on
        // its own between events.
        let hint_gone = match policy::armed_until(&quit_armed) {
            Some(until) => tokio::time::sleep_until(tokio::time::Instant::from_std(until)),
            None => tokio::time::sleep(IDLE),
        };
        tokio::select! {
            incoming = backend.next() => match incoming {
                Incoming::Event(env) => {
                    match &env.ev {
                        AgentEvent::TurnStarted { .. } => busy = true,
                        AgentEvent::Session { status }
                            if matches!(status.as_str(), "Idle" | "Paused" | "Degraded") => {
                            busy = false;
                        }
                        _ => {}
                    }
                    chat::track_card(&mut pending_card, &env.ev);
                    screen.show(&env);
                    // An open panel follows its own events (the queue and
                    // the approval cards are the ones that move).
                    let refresh = match &overlay {
                        Some(Overlay::Panel(panel)) => matches!(
                            (panel.kind, &env.ev),
                            (
                                PanelKind::Approvals,
                                AgentEvent::Approval { .. } | AgentEvent::ApprovalSettled { .. }
                            ) | (PanelKind::Queue, AgentEvent::Queue { .. })
                                | (PanelKind::Tasks, AgentEvent::Reminder { .. })
                                | (PanelKind::Memory, AgentEvent::MemoryProposal { .. })
                        ),
                        _ => false,
                    };
                    if refresh
                        && let Some(Overlay::Panel(panel)) = &mut overlay
                    {
                        let kind = panel.kind;
                        **panel = open_panel(&paths, kind);
                    }
                    // A bell and a desktop notification go out between
                    // frames, on their own.
                    if let Some(notice) = term::attend(&mut editor, &screen.view, &env.ev) {
                        let mut stdout = std::io::stdout();
                        let _ = stdout.write_all(notice.as_bytes());
                        let _ = stdout.flush();
                    }
                }
                Incoming::Lagged(n) => screen.note(&format!("(missed {n} events)")),
                Incoming::Closed => break Left::Closed,
            },
            key = keys.recv() => {
                let Some(key) = key else {
                    break Left::Closed;
                };
                if let Key::Focus(focused) = key {
                    screen.view.focused = focused;
                    continue;
                }
                // A panel owns every key until it closes: it is modal.
                if overlay.is_some() {
                    let mut close = false;
                    let mut next: Option<Overlay> = None;
                    if let Some(active) = overlay.as_mut() {
                        match active {
                            Overlay::Palette { at } => match &key {
                                Key::Up | Key::Char('k') => {
                                    if *at > 0 {
                                        *at -= 1;
                                    }
                                }
                                Key::Down | Key::Char('j') => {
                                    if *at + 1 < PANELS.len() {
                                        *at += 1;
                                    }
                                }
                                Key::Enter => {
                                    next = Some(Overlay::Panel(Box::new(open_panel(
                                        &paths,
                                        PANELS[*at].1,
                                    ))));
                                }
                                Key::Esc | Key::Char('q') | Key::Interrupt => close = true,
                                _ => {}
                            },
                            Overlay::Panel(panel) => {
                                if panel.prompt.is_some() {
                                    // The prompt owns the text keys; only
                                    // Enter, Esc and editing leave it.
                                    match &key {
                                        Key::Enter => submit_snooze(&paths, panel.as_mut()),
                                        Key::Esc | Key::Interrupt => panel.prompt = None,
                                        Key::Backspace => {
                                            if let Some(text) = &mut panel.prompt {
                                                text.pop();
                                            }
                                        }
                                        Key::Char(c) => {
                                            if let Some(text) = &mut panel.prompt {
                                                text.push(*c);
                                            }
                                        }
                                        _ => {}
                                    }
                                } else {
                                    match &key {
                                        Key::Esc => next = Some(Overlay::Palette { at: 0 }),
                                        Key::Char('q') | Key::Interrupt => close = true,
                                        other => panel_key(&paths, panel.as_mut(), other),
                                    }
                                }
                            }
                        }
                    }
                    if close {
                        overlay = None;
                    } else if let Some(o) = next {
                        overlay = Some(o);
                    }
                    continue;
                }
                // Ctrl-P opens the palette from anywhere in the client.
                if matches!(key, Key::Ctrl('p')) {
                    overlay = Some(Overlay::Palette { at: 0 });
                    continue;
                }
                // The reverse search takes the keys until it ends.
                if search.is_some() {
                    policy::search_key(&mut search, &history, &mut editor, key);
                    continue;
                }
                // Any key but Tab ends a completion cycle.
                if !matches!(key, Key::Tab) {
                    cycle.end();
                    screen.hint = None;
                }
                match policy::step(&mut editor, &mut history, &mut quit_armed, &key, busy) {
                    Step::Submit(typed) => {
                        // A local command: the panels are the client's, not
                        // the model's.
                        if matches!(typed.trim(), "/ops" | "/panels") {
                            screen.said(&typed);
                            overlay = Some(Overlay::Palette { at: 0 });
                            continue;
                        }
                        screen.said(&typed);
                        let (text, answered) =
                            chat::resolve_submission(&typed, pending_card.as_ref());
                        if answered {
                            pending_card = None;
                        }
                        if matches!(text.trim(), "/quit" | "/q" | "/exit") {
                            break Left::Quit;
                        }
                        if !text.starts_with('/') {
                            busy = true;
                        }
                        if let Err(e) = backend.say(&text).await {
                            why = Some(e.to_string());
                            break Left::Failed;
                        }
                    }
                    Step::Interrupt => {
                        let _ = backend.say("/stop").await;
                        busy = false;
                    }
                    Step::Quit => break Left::Quit,
                    // The hint is drawn while the quit stays armed.
                    Step::QuitArmed => {}
                    Step::ClearScreen => screen.clear(),
                    Step::ToggleTools => {
                        screen.view.verbose = !screen.view.verbose;
                        screen.note(&format!(
                            "tool details {}",
                            if screen.view.verbose { "on" } else { "off" }
                        ));
                    }
                    Step::ToggleThinking => {
                        screen.thinking = !screen.thinking;
                        screen.note(&format!(
                            "thinking {}",
                            if screen.thinking { "shown" } else { "hidden" }
                        ));
                    }
                    Step::ExpandTool => match &screen.view.last_tool {
                        Some(last) => {
                            let width = screen.view.width;
                            for row in view::expand_tool(last, width) {
                                screen.plain(&row);
                            }
                        }
                        None => screen.note("no tool yet"),
                    },
                    Step::Complete => {
                        let width = screen.view.width;
                        screen.hint = cycle.tab(&mut editor, &workspace, &models, &commands, width);
                    }
                    Step::Search => search = Some(String::new()),
                    Step::ExternalEditor => {
                        // The editor owns the terminal until it exits.
                        let mut back = false;
                        let text = term::edit_in_editor(
                            &keys_pause,
                            &editor.text(),
                            &mut |away| {
                                if away {
                                    leave_screen();
                                } else {
                                    back = enter_screen();
                                }
                            },
                        );
                        // Whatever the reader swallowed around the switch is stale.
                        while keys.try_recv().is_ok() {}
                        // The screen came back blank: a fresh terminal
                        // paints all of it on the next frame.
                        terminal = match (back, screen_terminal()) {
                            (true, Ok(terminal)) => terminal,
                            (false, _) => {
                                why = Some("cannot take the terminal back from the editor".into());
                                break Left::Failed;
                            }
                            (_, Err(e)) => {
                                why = Some(format!("cannot draw on this terminal: {e}"));
                                break Left::Failed;
                            }
                        };
                        if let Some(text) = text {
                            editor.set(&text);
                        }
                    }
                    Step::Edited | Step::Ignored => {}
                }
            }
            // A running turn repaints for its spinner; an idle one only to
            // follow a resized terminal.
            _ = tokio::time::sleep(TICK), if screen.view.running => {}
            _ = tokio::time::sleep(RESIZE), if !screen.view.running => idle_tick = true,
            _ = hint_gone => quit_armed = None,
        }
    };

    backend.close();
    leave_screen();
    if let Some(why) = why {
        eprintln!("ka-agent tui: {why}");
    }
    let name = chat::persona_name();
    if left == Left::Closed && attached {
        println!("· the background service closed the connection");
    }
    if left == Left::Failed {
        return std::process::ExitCode::FAILURE;
    }
    if attached {
        println!("{name} keeps watch in the background.");
    } else {
        println!("{name} rests.");
    }
    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use ratatui_core::backend::TestBackend;

    /// The text of one screen row, without the blanks that pad it.
    fn row(buffer: &Buffer, y: u16) -> String {
        (0..buffer.area().width)
            .map(|x| buffer[(x, y)].symbol().to_string())
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    /// Paint one frame on a `width` by `height` screen.
    fn frame(
        width: u16,
        height: u16,
        screen: &mut Screen,
        editor: &Editor,
        quit_armed: bool,
    ) -> (Vec<String>, Layout, Buffer) {
        frame_with(width, height, screen, editor, quit_armed, None)
    }

    /// The same, with an operator overlay drawn over the chat.
    fn frame_with(
        width: u16,
        height: u16,
        screen: &mut Screen,
        editor: &Editor,
        quit_armed: bool,
        overlay: Option<&Overlay>,
    ) -> (Vec<String>, Layout, Buffer) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let area = Rect::new(0, 0, width, height);
        let place = compose(screen, editor, quit_armed, area).place;
        terminal
            .draw(|frame| draw(screen, editor, quit_armed, overlay, frame))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let rows = (0..height).map(|y| row(&buffer, y)).collect();
        (rows, place, buffer)
    }

    fn fresh() -> (Screen, Editor) {
        (Screen::new("Ka".into()), Editor::default())
    }

    #[test]
    fn the_palette_lists_the_panels() {
        let (mut screen, editor) = fresh();
        let overlay = Overlay::Palette { at: 1 };
        let (rows, _, _) = frame_with(40, 8, &mut screen, &editor, false, Some(&overlay));
        assert_eq!(rows[0], "operator panels", "{rows:?}");
        assert_eq!(rows[2], "  status", "{rows:?}");
        assert_eq!(rows[3], "▸ queue", "{rows:?}");
        assert_eq!(rows[4], "  approvals", "{rows:?}");
    }

    #[test]
    fn a_panel_shows_its_items_lines_and_footer() {
        let (mut screen, editor) = fresh();
        let overlay = Overlay::Panel(Box::new(Panel {
            kind: PanelKind::Approvals,
            title: "approvals".into(),
            lines: vec!["nothing waiting".into()],
            items: vec![PanelItem {
                id: "approval_1".into(),
                row: "deploy the site?".into(),
                action: ItemAction::Approval,
                paused: false,
            }],
            at: 0,
            offset: 0,
            choices: None,
            prompt: None,
            footer: "y allow · n deny".into(),
            error: None,
        }));
        let (rows, _, _) = frame_with(40, 6, &mut screen, &editor, false, Some(&overlay));
        assert_eq!(rows[0], "approvals", "{rows:?}");
        assert_eq!(rows[1], "deploy the site?", "{rows:?}");
        assert_eq!(rows[2], "nothing waiting", "{rows:?}");
        assert_eq!(rows[5], "y allow · n deny", "{rows:?}");
    }

    #[test]
    fn an_empty_panel_says_so() {
        let mut panel = Panel {
            kind: PanelKind::Queue,
            title: "queue".into(),
            lines: Vec::new(),
            items: Vec::new(),
            at: 0,
            offset: 0,
            choices: None,
            prompt: None,
            footer: String::new(),
            error: None,
        };
        fill_panel(&mut panel, &json!({"ok": true, "queue": []}));
        assert_eq!(panel.lines, vec!["the queue is empty".to_string()]);
        let mut refused = Panel {
            kind: PanelKind::Status,
            title: "status".into(),
            lines: Vec::new(),
            items: Vec::new(),
            at: 0,
            offset: 0,
            choices: None,
            prompt: None,
            footer: String::new(),
            error: None,
        };
        fill_panel(&mut refused, &json!({"error": "the host is not running"}));
        assert_eq!(refused.error.as_deref(), Some("the host is not running"));
    }

    /// An empty panel of one kind, for a fill test.
    fn empty(kind: PanelKind) -> Panel {
        Panel {
            kind,
            title: String::new(),
            lines: Vec::new(),
            items: Vec::new(),
            at: 0,
            offset: 0,
            choices: None,
            prompt: None,
            footer: String::new(),
            error: None,
        }
    }

    #[test]
    fn the_tasks_panel_lists_schedules_and_triggers() {
        let mut panel = empty(PanelKind::Tasks);
        fill_panel(
            &mut panel,
            &json!({"ok": true,
                "tasks": [{"id": "task_1", "kind": "cron", "label": "cron · watcher",
                           "next": "in 5m", "title": "build", "paused": true,
                           "contract": "allow a.rs · confirm bash"}],
                "triggers": [{"id": "task_2", "kind": "webhook", "next": "on delivery",
                              "title": "ci", "paused": false}]}),
        );
        assert_eq!(panel.items.len(), 2, "{panel:?}");
        assert_eq!(panel.items[0].action, ItemAction::TaskCron);
        assert!(panel.items[0].paused);
        assert_eq!(panel.items[1].action, ItemAction::TaskTrigger);
        assert!(panel.items[0].row.contains("cron · watcher"));
        assert_eq!(
            panel.items[0].row,
            "cron · watcher  in 5m  build · ⛨ allow a.rs · confirm bash"
        );
        assert_eq!(panel.items[1].row, "webhook  on delivery  ci");
    }

    #[test]
    fn the_memory_panel_lists_candidates_and_entries() {
        let mut panel = empty(PanelKind::Memory);
        fill_panel(
            &mut panel,
            &json!({"ok": true, "total_bytes": 10, "budget_bytes": 100, "truncated": false,
                "candidates": [{"id": "c1", "source": "web", "role": "admin", "text": "one"}],
                "entries": [{"id": "e1", "file": "facts", "text": "two", "source": "web"}],
                "log": [{"hash": "abcdef0123", "subject": "memory: add", "at": "now"}]}),
        );
        assert_eq!(panel.items.len(), 2, "{panel:?}");
        assert_eq!(panel.items[0].action, ItemAction::MemoryCandidate);
        assert_eq!(panel.items[1].action, ItemAction::MemoryEntry);
        assert!(panel.lines[0].contains("10B / 100B"), "{panel:?}");
        assert!(panel.lines[1].contains("memory: add"), "{panel:?}");
    }

    #[test]
    fn the_models_panel_shows_the_session_choices() {
        let mut panel = empty(PanelKind::Models);
        fill_panel(
            &mut panel,
            &json!({"ok": true, "model": {"model": "zai/glm", "key": {"state": "present"},
                "mode": "ask", "effort": "low",
                "providers": [{"name": "zai"}], "persona": "# Ka\nbe kind"}}),
        );
        assert!(panel.lines[0].contains("zai/glm"), "{panel:?}");
        assert!(panel.lines[4].contains('1'), "{panel:?}");
        assert!(panel.lines[5].contains("# Ka"), "{panel:?}");
    }

    /// The models panel's lists, for a cycle test.
    fn choices(mode: &str, effort: Option<&str>) -> Choices {
        Choices {
            modes: vec!["ask".into(), "allow".into(), "readonly".into()],
            mode: mode.into(),
            efforts: vec!["off".into(), "low".into()],
            effort: effort.map(str::to_string),
        }
    }

    #[test]
    fn the_mode_and_effort_cycles_wrap() {
        assert_eq!(next_mode(&choices("allow", None)), "readonly");
        assert_eq!(next_mode(&choices("readonly", None)), "ask");
        // A mode outside the list (a legacy spelling) starts the cycle.
        assert_eq!(next_mode(&choices("guarded", None)), "ask");
        assert_eq!(next_effort(&choices("ask", None)), "off");
        assert_eq!(next_effort(&choices("ask", Some("off"))), "low");
        // After the last level it clears to the model's own default.
        assert_eq!(next_effort(&choices("ask", Some("low"))), "");
    }

    #[test]
    fn the_snooze_prompt_takes_the_bottom_rows() {
        let (mut screen, editor) = fresh();
        let mut panel = empty(PanelKind::Tasks);
        panel.items = vec![PanelItem {
            id: "task_1".into(),
            row: "reminder  in 30m  call the bank".into(),
            action: ItemAction::TaskReminder,
            paused: false,
        }];
        panel.prompt = Some("10m".into());
        let overlay = Overlay::Panel(Box::new(panel));
        let (rows, _, _) = frame_with(40, 6, &mut screen, &editor, false, Some(&overlay));
        assert_eq!(rows[4], "snooze when › 10m", "{rows:?}");
        assert_eq!(rows[5], "Enter snooze · Esc cancel", "{rows:?}");
    }

    #[test]
    fn a_fresh_screen_shows_the_status_line_and_an_empty_draft() {
        let (mut screen, editor) = fresh();
        let (rows, place, buffer) = frame(40, 6, &mut screen, &editor, false);
        assert_eq!(rows[4], "☥ Ka · $0.00", "{rows:?}");
        assert_eq!(rows[5], "»", "{rows:?}");
        assert!(rows[..4].iter().all(String::is_empty), "{rows:?}");
        assert!(
            buffer[(0, 5)].modifier.contains(Modifier::BOLD),
            "the prompt is bold"
        );
        assert_eq!(place.cursor, Position::new(2, 5));
    }

    #[test]
    fn the_transcript_keeps_its_newest_rows_above_the_live_area() {
        let (mut screen, editor) = fresh();
        for n in 0..30 {
            screen.note(&format!("note {n}"));
        }
        let (rows, place, buffer) = frame(40, 8, &mut screen, &editor, false);
        assert_eq!(place.transcript.height, 6, "{place:?}");
        assert_eq!(rows[0], "· note 24", "{rows:?}");
        assert_eq!(rows[5], "· note 29", "{rows:?}");
        assert_eq!(rows[6], "☥ Ka · $0.00", "{rows:?}");
        assert_eq!(rows[7], "»", "{rows:?}");
        assert!(
            buffer[(0, 0)].modifier.contains(Modifier::DIM),
            "notes are dim"
        );
    }

    #[test]
    fn long_rows_wrap_and_a_long_draft_takes_more_rows() {
        let (mut screen, mut editor) = fresh();
        editor.set("one two three four five six");
        screen.note("the quick brown fox jumps over the lazy dog again and again");
        let (rows, place, _) = frame(14, 10, &mut screen, &editor, false);
        // Transcript rows wrap at spaces, and end right above the status
        // line.
        assert_eq!(rows[0], "", "{rows:?}");
        assert_eq!(rows[1], "· the quick", "{rows:?}");
        assert_eq!(rows[2], "brown fox", "{rows:?}");
        assert_eq!(rows[3], "jumps over the", "{rows:?}");
        assert_eq!(rows[4], "lazy dog again", "{rows:?}");
        assert_eq!(rows[5], "and again", "{rows:?}");
        assert_eq!(rows[6], "☥ Ka · $0.00", "{rows:?}");
        // The draft wraps by columns, as the inline client's does.
        assert_eq!(place.draft.height, 3, "{place:?}");
        assert_eq!(rows[7], "» one two thre", "{rows:?}");
        assert_eq!(rows[8], "  e four five", "{rows:?}");
        assert_eq!(rows[9], "  six", "{rows:?}");
        assert_eq!(place.cursor, Position::new(5, 9), "{place:?}");
    }

    #[test]
    fn a_running_turn_shows_the_streamed_answer_and_what_the_agent_is_doing() {
        let (mut screen, editor) = fresh();
        screen.view.running = true;
        screen.view.partial = "line one\nline two of the answer".into();
        screen.view.activity = "▸ bash echo hi".into();
        let (rows, place, buffer) = frame(20, 9, &mut screen, &editor, false);
        // The answer takes the rows it has come to, ending right above the
        // activity; the transcript has no rows yet.
        assert_eq!(place.preview.height, 3, "{place:?}");
        assert_eq!(place.transcript.height, 0, "{place:?}");
        assert_eq!(rows[3], "line one", "{rows:?}");
        assert_eq!(rows[4], "line two of the", "{rows:?}");
        assert_eq!(rows[5], "answer", "{rows:?}");
        assert_eq!(rows[6], "▸ bash echo hi", "{rows:?}");
        assert!(rows[7].contains("☥ Ka"), "the status line: {rows:?}");
        assert_ne!(rows[7].chars().next(), Some('☥'), "a spinner leads it");
        assert!(
            buffer[(0, 3)].modifier.contains(Modifier::DIM),
            "the answer is dim until it settles"
        );
        assert_eq!(rows[8], "»", "{rows:?}");
    }

    #[test]
    fn a_long_answer_streams_into_the_whole_space_and_the_transcript_stays_above_it() {
        let (mut screen, editor) = fresh();
        for n in 0..50 {
            screen.note(&format!("note {n}"));
        }
        screen.view.running = true;
        screen.view.partial = "first\nsecond\nthird".into();
        let (rows, place, _) = frame(40, 8, &mut screen, &editor, false);
        // Six rows above the status line: three for the answer, and the
        // transcript's newest three right above them.
        assert_eq!(place.preview.height, 3, "{place:?}");
        assert_eq!(place.transcript.height, 3, "{place:?}");
        assert_eq!(rows[0], "· note 47", "{rows:?}");
        assert_eq!(rows[2], "· note 49", "{rows:?}");
        assert_eq!(rows[3], "first", "{rows:?}");
        assert_eq!(rows[5], "third", "{rows:?}");

        // An answer longer than the space scrolls the transcript out; its
        // end stays in view.
        screen.view.partial = "1\n2\n3\n4\n5\n6\n7\n8".into();
        let (rows, place, _) = frame(40, 8, &mut screen, &editor, false);
        assert_eq!(place.transcript.height, 0, "{place:?}");
        assert_eq!(rows[0], "3", "{rows:?}");
        assert_eq!(rows[5], "8", "{rows:?}");
    }

    #[test]
    fn an_armed_quit_takes_the_row_above_the_status_line() {
        let (mut screen, mut editor) = fresh();
        editor.set("draft");
        let (rows, place, _) = frame(40, 5, &mut screen, &editor, true);
        assert_eq!(rows[2], QUIT_HINT, "{rows:?}");
        assert_eq!(rows[4], "» draft", "{rows:?}");
        assert_eq!(place.note.height, 1, "{place:?}");
        assert_eq!(place.cursor, Position::new(7, 4), "{place:?}");
    }

    #[test]
    fn completion_candidates_take_that_row_until_the_cycle_ends() {
        let (mut screen, editor) = fresh();
        screen.view.running = true;
        screen.view.activity = "▸ a tool running".into();
        screen.hint = Some("/skill (one turn)  /skills".into());
        let (rows, _, _) = frame(40, 3, &mut screen, &editor, false);
        assert_eq!(rows[0], "/skill (one turn)  /skills", "{rows:?}");
        // Once the cycle ends the activity has the row again.
        screen.hint = None;
        let (rows, _, _) = frame(40, 3, &mut screen, &editor, false);
        assert_eq!(rows[0], "▸ a tool running", "{rows:?}");
    }

    #[test]
    fn the_reverse_search_takes_the_draft_row_with_its_prompt_and_first_hit() {
        let (mut screen, mut editor) = fresh();
        editor.set("a draft that hides meanwhile");
        screen.search = Some(Search {
            query: "ter".into(),
            hit: "hello from a terminal".into(),
        });
        let (rows, place, _) = frame(60, 3, &mut screen, &editor, false);
        assert_eq!(
            rows[2], "(reverse-i-search)`ter': hello from a terminal",
            "{rows:?}"
        );
        assert_eq!(place.draft.height, 1, "{place:?}");
        assert_eq!(place.cursor, Position::new(22, 2), "{place:?}");

        // A narrow screen cuts the prompt at its edge, where the cursor waits.
        let (rows, place, _) = frame(20, 3, &mut screen, &editor, false);
        assert_eq!(rows[2], "(reverse-i-search)`t", "{rows:?}");
        assert_eq!(place.cursor, Position::new(20, 2), "{place:?}");
    }

    #[test]
    fn a_card_is_shown_as_its_rows() {
        let (mut screen, editor) = fresh();
        let card = Envelope::new(
            1,
            AgentEvent::MemoryProposal {
                id: "m1".into(),
                text: "likes tea".into(),
            },
        );
        screen.show(&card);
        let (rows, _, _) = frame(40, 6, &mut screen, &editor, false);
        assert!(rows[1].starts_with("┌ remember this? "), "{rows:?}");
        assert_eq!(rows[2], "│ likes tea", "{rows:?}");
        assert_eq!(rows[3], "└ y keep · n discard", "{rows:?}");
    }

    #[test]
    fn styled_keeps_the_renderers_codes_and_drops_every_other_escape() {
        let spans = styled(
            "\x1b[2m· note\x1b[0m plain \x1b[1;4mhead\x1b[22;24m \x1b[36mcode\x1b[39m\x1b[31mbad\x1b[0m",
        );
        let joined: String = spans.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(joined, "· note plain head codebad");
        let styles: Vec<Style> = spans.iter().map(|(_, s)| *s).collect();
        assert_eq!(styles[0], dim());
        assert_eq!(styles[1], Style::new());
        assert_eq!(styles[2], bold().add_modifier(Modifier::UNDERLINED));
        assert_eq!(styles[3], Style::new());
        assert_eq!(styles[4], Style::new().fg(Color::Cyan));
        assert_eq!(styles[5], Style::new().fg(Color::Red));
        assert_eq!(spans.len(), 6);

        // A clipboard write, a title, a screen clear, a cursor mode, a
        // charset choice, the cursor stack and bare control bytes: all
        // dropped, the text around them kept.
        let spans = styled(
            "a\x1b]52;c;ZXZpbA==\x07b\x1b]0;title\x1b\\c\x1b[2Jd\x1b[?25le\x1b(Bf\x1b7g\x07h\x1b[3~i",
        );
        assert_eq!(spans, vec![("abcdefghi".to_string(), Style::new())]);
        // A lone ESC ends the text.
        assert_eq!(styled("ok\x1b"), vec![("ok".to_string(), Style::new())]);
        assert_eq!(styled("\x1b"), Vec::new());
    }

    #[test]
    fn wrap_breaks_at_spaces_and_only_cuts_a_word_wider_than_the_row() {
        let plain = |t: &str| vec![(t.to_string(), Style::new())];
        assert_eq!(
            wrap(&plain("one two three four"), 7),
            vec![plain("one two"), plain("three "), plain("four")]
        );
        let bold_word = vec![("abcdefghij".to_string(), bold())];
        assert_eq!(
            wrap(&bold_word, 4),
            vec![
                vec![("abcd".into(), bold())],
                vec![("efgh".into(), bold())],
                vec![("ij".into(), bold())]
            ]
        );
        assert_eq!(wrap(&[], 10), vec![Spans::new()]);
        // A wide character takes two columns.
        assert_eq!(
            wrap(&plain("日本語のテキスト"), 6),
            vec![plain("日本語"), plain("のテキ"), plain("スト")]
        );
    }

    #[test]
    fn a_row_with_line_breaks_is_several_transcript_rows() {
        let (mut screen, editor) = fresh();
        screen.note("first\nsecond");
        screen.said("pasted\nlines");
        screen.plain("  a\n  b");
        // Five rows in four of space: the newest stay, right above the
        // status line.
        let (rows, place, _) = frame(40, 6, &mut screen, &editor, false);
        assert_eq!(place.transcript.height, 4, "{place:?}");
        assert_eq!(rows[0], "· second", "{rows:?}");
        assert_eq!(rows[1], "» pasted⏎lines", "{rows:?}");
        assert_eq!(rows[2], "  a", "{rows:?}");
        assert_eq!(rows[3], "  b", "{rows:?}");
    }
}

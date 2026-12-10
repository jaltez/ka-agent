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

/// Paint one frame.
fn draw(screen: &mut Screen, editor: &Editor, quit_armed: bool, frame: &mut Frame<'_>) {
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
    let (workspace, models) = chat::completion_context(&backend, &paths, &config);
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
            if let Err(e) =
                terminal.draw(|frame| draw(&mut screen, &editor, quit_armed.is_some(), frame))
            {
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
                        screen.hint = cycle.tab(&mut editor, &workspace, &models, width);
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
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let area = Rect::new(0, 0, width, height);
        let place = compose(screen, editor, quit_armed, area).place;
        terminal
            .draw(|frame| draw(screen, editor, quit_armed, frame))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let rows = (0..height).map(|y| row(&buffer, y)).collect();
        (rows, place, buffer)
    }

    fn fresh() -> (Screen, Editor) {
        (Screen::new("Ka".into()), Editor::default())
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

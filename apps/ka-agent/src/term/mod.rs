//! The inline terminal client (plan 3.1): raw mode + a real line editor +
//! a live status line, drawn above a single shared Markdown renderer. Only
//! used when stdin and stdout are TTYs; the piped path stays line-based.

pub mod cards;
pub mod complete;
pub mod editor;
pub mod keys;
pub mod paint;
pub mod policy;
pub mod raw;
pub mod view;

use std::time::Instant;

use editor::{Editor, History};
use keys::Key;
use policy::Step;
use view::View;

/// Where the draft's history lives.
pub(crate) fn history_path() -> std::path::PathBuf {
    ka_agent_runtime::paths::Paths::new(ka_agent_runtime::paths::Paths::default_root())
        .root()
        .join("chat_history")
}

/// One resolved input step for the chat loop.
pub enum Action {
    /// The operator submitted this line.
    Submit(String),
    /// Ctrl-C on an empty draft while a turn runs: stop the reply.
    Interrupt,
    /// Ctrl-D on an empty draft.
    Eof,
}

/// The live terminal: editor + view + history.
pub struct Terminal {
    _raw: raw::RawMode,
    key_rx: tokio::sync::mpsc::Receiver<Key>,
    /// Pauses the stdin reader while an external editor runs (Ctrl-G).
    keys_pause: keys::Pause,
    pub editor: Editor,
    history: History,
    pub view: View,
    /// Quit armed by one Ctrl-C (a second within 2 s exits).
    quit_armed: Option<Instant>,
    /// The Tab completion cycle in progress.
    cycle: complete::Cycle,
    /// Ctrl-R query while the reverse search runs.
    search: Option<String>,
    pub verbosity: bool,
    /// Where `@path` completion and the editor's cwd resolve.
    workspace: std::path::PathBuf,
    /// The `/model` completion table (vendors and their selectors),
    /// built once at construction.
    models: complete::Models,
    /// The commands Tab offers: the table filtered by what the local
    /// surface's role may run.
    commands: complete::Commands,
    width: usize,
    /// Rows between the live area's first row and the cursor (0 = the
    /// cursor is on the first row): the next redraw moves up exactly this
    /// far before clearing, so no stale rows remain.
    cursor_up: usize,
}

impl Terminal {
    /// Enter the terminal. `None` when the session is not a TTY or raw mode
    /// cannot be enabled (the caller falls back to the line path).
    /// `models` is the precomputed `/model` completion table and
    /// `commands` the precomputed command table.
    pub fn start(
        workspace: std::path::PathBuf,
        name: String,
        model: String,
        models: complete::Models,
        commands: complete::Commands,
    ) -> Option<Self> {
        if !raw::is_tty() {
            return None;
        }
        let raw = raw::enter()?;
        let width = terminal_size_width();
        let mut view = View::new(name, width);
        view.model = model;
        let (key_rx, keys_pause) = keys::spawn_reader();
        let mut term = Self {
            _raw: raw,
            key_rx,
            keys_pause,
            editor: Editor::default(),
            history: History::load(history_path()),
            view,
            quit_armed: None,
            cycle: complete::Cycle::default(),
            search: None,
            verbosity: false,
            workspace,
            models,
            commands,
            width,
            cursor_up: 0,
        };
        term.resize();
        term.draw();
        Some(term)
    }

    fn resize(&mut self) {
        self.width = terminal_size_width();
        self.view.width = self.width;
    }

    pub fn draw(&mut self) {
        if self.view.running {
            self.view.tick();
        }
        self.cursor_up = self.view.redraw(&self.editor, self.cursor_up);
    }

    /// Move to the live area's first row and clear it down: the caller then
    /// prints permanent lines from there, and the next `draw` starts fresh.
    pub fn begin_permanent(&mut self) {
        use std::io::Write as _;
        let mut out = String::new();
        for _ in 0..self.cursor_up {
            out.push_str("\x1b[1A");
        }
        out.push_str("\r\x1b[J");
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
        self.cursor_up = 0;
    }

    /// Next resolved input step; editing keys are handled here, redrawing
    /// as needed. `busy` = a turn is running (Ctrl-C stops it).
    pub async fn next_action(&mut self, busy: bool) -> Option<Action> {
        loop {
            if self.search.is_some() {
                self.draw_search();
            }
            let key = self.key_rx.recv().await?;
            // A focus event only repaints.
            if let Key::Focus(focused) = key {
                self.view.focused = focused;
                self.draw();
                continue;
            }
            self.resize();
            // Ctrl-R runs as a state machine (never a blocking recv —
            // the async runtime owns this thread).
            if self.search.is_some() {
                if !policy::search_key(&mut self.search, &self.history, &mut self.editor, key) {
                    self.draw();
                }
                continue;
            }
            // Any key but Tab ends a completion cycle.
            if !matches!(key, Key::Tab) {
                self.cycle.end();
            }
            match policy::step(
                &mut self.editor,
                &mut self.history,
                &mut self.quit_armed,
                &key,
                busy,
            ) {
                Step::Submit(line) => {
                    // The submitted line enters the transcript permanently.
                    self.begin_permanent();
                    println!(
                        "{}{}",
                        paint::bold("»"),
                        paint::dim(&format!(" {}", line.trim_end()))
                    );
                    self.draw();
                    return Some(Action::Submit(line));
                }
                Step::Interrupt => {
                    self.draw();
                    return Some(Action::Interrupt);
                }
                Step::Quit => {
                    println!();
                    return Some(Action::Eof);
                }
                Step::QuitArmed => {
                    print!("\r\n{}", paint::dim("(press Ctrl-C again to quit)"));
                }
                Step::ClearScreen => {
                    self.clear_visual();
                    continue;
                }
                Step::ToggleTools => {
                    self.view.verbose = !self.view.verbose;
                    self.announce(&format!(
                        "tool details {}",
                        if self.view.verbose { "on" } else { "off" }
                    ));
                }
                Step::ToggleThinking => {
                    self.verbosity = !self.verbosity;
                    self.announce(&format!(
                        "thinking {}",
                        if self.verbosity { "shown" } else { "hidden" }
                    ));
                }
                Step::ExpandTool => self.expand_tool(),
                Step::Complete => {
                    // The candidates print above the live area, so they
                    // survive the redraw instead of being erased by it.
                    let workspace = self.workspace.clone();
                    if let Some(row) = self.cycle.tab(
                        &mut self.editor,
                        &workspace,
                        &self.models,
                        &self.commands,
                        self.width,
                    ) {
                        self.begin_permanent();
                        println!("{}", paint::dim(&row));
                    }
                }
                Step::Search => {
                    // Incremental reverse search over the history: the
                    // `search_key` state machine takes the next keys.
                    self.search = Some(String::new());
                    self.editor.searching = true;
                }
                Step::ExternalEditor => self.edit_in_editor(),
                Step::Edited | Step::Ignored => {}
            }
            self.draw();
        }
    }

    /// One dim line above the live area (survives the next redraw).
    fn announce(&mut self, text: &str) {
        self.begin_permanent();
        println!("{}", paint::dim(&format!("· {text}")));
    }

    /// Ctrl-L: wipe the whole screen and repaint the live area from the
    /// home row, inside the sync wrapper. Only drawing state changes
    /// (`cursor_up`); no session, history, or queue state is touched.
    fn clear_visual(&mut self) {
        self.cycle.end();
        let ops = self.view.clear_screen_ops(&self.editor);
        paint::emit(&ops);
        self.cursor_up = self.view.cursor_up(&self.editor, 0);
    }

    /// The Ctrl-R prompt: `(reverse-i-search)`query': match` on the
    /// cursor's row (the live area redraws over it when the search ends).
    fn draw_search(&self) {
        let Some(query) = &self.search else {
            return;
        };
        let shown = self
            .history
            .search(query)
            .first()
            .cloned()
            .unwrap_or_default();
        print!(
            "\r{} {}\x1b[K",
            paint::dim(&format!("(reverse-i-search)`{query}':")),
            shown
        );
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
    }

    /// Ctrl-E: reprint the last finished tool.
    fn expand_tool(&mut self) {
        let Some(last) = self.view.last_tool.as_ref() else {
            self.announce("no tool yet");
            return;
        };
        let rows = view::expand_tool(last, self.width);
        self.begin_permanent();
        for row in rows {
            println!("{}", paint::dim(&row));
        }
    }

    /// Ctrl-G: edit the draft in $VISUAL/$EDITOR (raw mode suspended and
    /// the stdin reader paused, so the editor owns every keystroke).
    fn edit_in_editor(&mut self) {
        let mut suspended = None;
        let text = edit_in_editor(&self.keys_pause, &self.editor.text(), &mut |away| {
            if away {
                suspended = Some(raw::Suspended::begin());
            } else if let Some(suspended) = suspended.take() {
                suspended.end();
            }
        });
        // Whatever the reader swallowed around the switch is stale.
        while self.key_rx.try_recv().is_ok() {}
        if let Some(text) = text {
            self.editor.set(&text);
        }
        self.draw();
    }
}

/// Run `$VISUAL`/`$EDITOR` on the draft and return what it left in the
/// file. `terminal(true)` gives the terminal to the editor and
/// `terminal(false)` takes it back; the stdin reader is paused meanwhile,
/// so the editor owns every keystroke.
pub fn edit_in_editor(
    keys_pause: &keys::Pause,
    draft: &str,
    terminal: &mut dyn FnMut(bool),
) -> Option<String> {
    let path = std::env::temp_dir().join(format!("ka-draft-{}.md", std::process::id()));
    let _ = std::fs::write(&path, draft);
    keys_pause.set(true);
    terminal(true);
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| {
            if cfg!(windows) {
                "notepad".to_string()
            } else {
                "vi".to_string()
            }
        });
    let _ = std::process::Command::new(&editor).arg(&path).status();
    terminal(false);
    keys_pause.set(false);
    let text = std::fs::read_to_string(&path)
        .ok()
        .map(|text| text.trim_end().to_string());
    let _ = std::fs::remove_file(&path);
    text
}

/// Terminal width (falls back to 80).
fn terminal_size_width() -> usize {
    raw::width()
}

/// Feed one envelope into the view and print its permanent lines above the
/// live area — cards included, so an approval card is a permanent block
/// (never overwritten by the redraw its arrival triggers).
pub fn show_event(term: &mut Terminal, env: &ka_agent_runtime::Envelope) {
    let lines = view::absorb(&mut term.view, &env.ev, term.verbosity);
    // Print permanent output where the live area was: replace the area, then
    // redraw it below the new lines.
    term.begin_permanent();
    for line in lines {
        println!("{line}");
    }
    for line in cards::lines(env) {
        println!("{line}");
    }
    if let Some(notice) = attend(&mut term.editor, &term.view, &env.ev) {
        print!("{notice}");
    }
    term.draw();
}

/// What an envelope asks of the terminal itself, beyond its transcript
/// rows. A reply that re-proposes a checkpointed turn (`/rewind`) puts its
/// text in an empty draft, to be edited and resent instead of retyped. A
/// card or a long reply that lands while the terminal is unfocused asks for
/// the bell and a desktop notification: the string to print, carrying
/// nothing of the model's but its words.
pub fn attend(
    editor: &mut Editor,
    view: &View,
    ev: &ka_agent_runtime::AgentEvent,
) -> Option<String> {
    use ka_agent_runtime::AgentEvent;
    match ev {
        AgentEvent::Approval { question, .. }
        | AgentEvent::MemoryProposal { text: question, .. }
            if !view.focused =>
        {
            Some(notice(&format!("{}: {}", view.name, question)))
        }
        AgentEvent::TurnFinished { ms, .. } if *ms > 10_000 && !view.focused => {
            Some(notice(&format!("{}: reply ready", view.name)))
        }
        AgentEvent::Reply { text } => {
            if let Some(rest) = text.split_once("re-propose: ").map(|(_, t)| t)
                && !rest.trim().is_empty()
                && editor.text().trim().is_empty()
            {
                editor.set(rest.trim());
            }
            None
        }
        _ => None,
    }
}

/// A bell and a desktop notification carrying `text`, without the control
/// characters that would end the notification early.
fn notice(text: &str) -> String {
    let words: String = text.chars().filter(|c| !c.is_control()).collect();
    format!("\x07\x1b]9;{words}\x07")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    /// A9: Ctrl-L is a true visual clear — the handler's op list starts
    /// with `Op::ClearScreen` followed by exactly the ops `redraw_ops`
    /// yields for the live view (activity + status + draft, sync-wrapped),
    /// and the ANSI render wipes the screen before the repaint. The ops
    /// builder takes only `(&View, &Editor)`, so no session, history, or
    /// queue state is reachable from the Ctrl-L path.
    #[test]
    fn ctrl_l_clears_screen_then_repaints_live_area() {
        let mut view = view::View::new("Ka".into(), 80);
        view.model = "zai/glm-5.3".into();
        view.running = true;
        view.activity = "running a command".into();
        let mut editor = Editor::default();
        editor.insert_str("draft");

        let ops = view.clear_screen_ops(&editor);
        let mut expected = vec![paint::Op::ClearScreen];
        expected.extend(view.redraw_ops(&editor, 0));
        assert_eq!(ops, expected);

        let ansi = paint::to_ansi(&ops);
        assert!(ansi.starts_with("\x1b[2J\x1b[H\x1b[?2026h"), "{ansi:?}");
        assert!(ansi.contains("running a command"), "{ansi:?}");
        assert!(ansi.contains("\x1b[1m»\x1b[0m draft"), "{ansi:?}");
        assert!(ansi.ends_with("\x1b[?2026l"), "{ansi:?}");

        // The repaint matches a fresh draw (cursor_up 0), so the cursor-up
        // bookkeeping restarts from a painted screen, not a blank one.
        assert_eq!(view.cursor_up(&editor, 0), 2);
    }

    #[test]
    fn an_unfocused_terminal_is_notified_and_a_reproposed_reply_refills_an_empty_draft() {
        let (mut view, mut editor) = (View::new("Ka".into(), 40), Editor::default());
        let mut card = ka_agent_runtime::AgentEvent::MemoryProposal {
            id: "m1".into(),
            text: "likes tea\x1b[2J\x07".into(),
        };
        assert_eq!(attend(&mut editor, &view, &card), None, "focused: nothing");
        view.focused = false;
        // The notification carries the words, never a control character.
        assert_eq!(
            attend(&mut editor, &view, &card),
            Some("\x07\x1b]9;Ka: likes tea[2J\x07".to_string())
        );
        let done = ka_agent_runtime::AgentEvent::TurnFinished {
            stop: "done".into(),
            cost_usd: 0.0,
            tokens: 3,
            ms: 10_001,
            text: String::new(),
        };
        assert_eq!(
            attend(&mut editor, &view, &done),
            Some("\x07\x1b]9;Ka: reply ready\x07".to_string())
        );
        view.focused = true;

        // `/rewind`: the re-proposed text goes into an empty draft, and
        // never over one with words in it.
        card = ka_agent_runtime::AgentEvent::Reply {
            text: "re-propose: run the tests?".into(),
        };
        assert_eq!(attend(&mut editor, &view, &card), None);
        assert_eq!(editor.text(), "run the tests?");
        editor.set("mine");
        assert_eq!(attend(&mut editor, &view, &card), None);
        assert_eq!(editor.text(), "mine");
    }
}

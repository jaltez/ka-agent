//! What a key does to the draft: the key table both terminal clients share
//! (`docs/contract/terminal.md`). It knows the editor, its history and the
//! quit arming, and it draws nothing: the inline client and the full-screen
//! client each turn the [`Step`] it reports into their own drawing.

use std::time::{Duration, Instant};

use super::editor::{Editor, History};
use super::keys::Key;

/// How long a first Ctrl-C keeps the quit armed.
const QUIT_ARM: Duration = Duration::from_secs(2);

/// What one key did.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// The draft changed: repaint it.
    Edited,
    /// The draft was submitted and is empty now.
    Submit(String),
    /// Stop the running turn.
    Interrupt,
    /// Leave the chat.
    Quit,
    /// A first Ctrl-C on an idle, empty prompt: the next one quits.
    QuitArmed,
    /// Ctrl-L: wipe what is on screen; the session is untouched.
    ClearScreen,
    /// Ctrl-E: show the last finished tool.
    ExpandTool,
    /// Ctrl-O: tool detail rows on or off.
    ToggleTools,
    /// Ctrl-T: streamed thinking on or off.
    ToggleThinking,
    /// Tab: complete the word at the cursor.
    Complete,
    /// Ctrl-R: reverse search through the history.
    Search,
    /// Ctrl-G: edit the draft in `$EDITOR`.
    ExternalEditor,
    /// Nothing to do.
    Ignored,
}

/// Apply one key. `busy` says whether a turn is running (Esc and Ctrl-C
/// stop it). A client clears its completion list on every key but Tab, so
/// an idle Esc only asks for a repaint.
pub fn step(
    editor: &mut Editor,
    history: &mut History,
    quit_armed: &mut Option<Instant>,
    key: &Key,
    busy: bool,
) -> Step {
    match key {
        Key::Enter => {
            let line = editor.text();
            if line.trim().is_empty() {
                editor.clear();
                return Step::Edited;
            }
            history.push(&line);
            editor.clear();
            *quit_armed = None;
            Step::Submit(line)
        }
        Key::Char(c) => {
            editor.insert(*c);
            Step::Edited
        }
        Key::Newline => {
            // A typed newline folds to a space (one-line input); pasted
            // newlines survive verbatim in the draft.
            editor.insert(' ');
            Step::Edited
        }
        Key::Backspace => {
            editor.backspace();
            Step::Edited
        }
        Key::Delete => {
            editor.delete();
            Step::Edited
        }
        Key::Left => {
            editor.left();
            Step::Edited
        }
        Key::Right => {
            editor.right();
            Step::Edited
        }
        Key::Up => {
            if let Some(line) = history.prev(&editor.text()) {
                editor.set(&line);
            }
            Step::Edited
        }
        Key::Down => {
            if let Some(line) = history.next() {
                editor.set(&line);
            }
            Step::Edited
        }
        Key::Home => {
            editor.home();
            Step::Edited
        }
        Key::End => {
            editor.end();
            Step::Edited
        }
        Key::WordLeft => {
            editor.word_left();
            Step::Edited
        }
        Key::WordRight => {
            editor.word_right();
            Step::Edited
        }
        Key::Tab => Step::Complete,
        Key::BackTab => Step::Ignored,
        Key::Esc => {
            // While a turn runs, Esc stops it (the engine's own retry
            // notes say so).
            if busy { Step::Interrupt } else { Step::Edited }
        }
        Key::Paste(text) => {
            editor.insert_str(text);
            Step::Edited
        }
        Key::Ctrl('a') => {
            editor.home();
            Step::Edited
        }
        Key::Ctrl('e') => Step::ExpandTool,
        Key::Ctrl('k') => {
            editor.kill_to_end();
            Step::Edited
        }
        Key::Ctrl('u') => {
            editor.kill_to_start();
            Step::Edited
        }
        Key::Ctrl('w') => {
            editor.kill_word();
            Step::Edited
        }
        Key::Ctrl('y') => {
            editor.yank();
            Step::Edited
        }
        Key::Ctrl('l') => Step::ClearScreen,
        Key::Ctrl('o') => Step::ToggleTools,
        Key::Ctrl('t') => Step::ToggleThinking,
        Key::Ctrl('r') => Step::Search,
        Key::Ctrl('g') => Step::ExternalEditor,
        Key::Interrupt => {
            // Ctrl-C: a non-empty draft is cleared, an empty one stops the
            // running turn, and twice on an idle prompt quits.
            if !editor.is_empty() {
                editor.clear();
                Step::Edited
            } else if busy {
                Step::Interrupt
            } else {
                match quit_armed.take() {
                    Some(at) if at.elapsed() < QUIT_ARM => Step::Quit,
                    _ => {
                        *quit_armed = Some(Instant::now());
                        Step::QuitArmed
                    }
                }
            }
        }
        Key::Eof => {
            if editor.is_empty() {
                Step::Quit
            } else {
                Step::Ignored
            }
        }
        Key::Ctrl(_) | Key::Focus(_) => Step::Ignored,
    }
}

/// When the arming ends. A client that shows the asking repaints then, so
/// the hint never outlives the window in which the second press quits.
pub fn armed_until(quit_armed: &Option<Instant>) -> Option<Instant> {
    quit_armed.map(|at| at + QUIT_ARM)
}

/// One key inside the Ctrl-R search: `true` while it keeps running. Enter
/// accepts the current hit into the draft, Esc / Ctrl-G / Ctrl-C cancel,
/// and backspacing the query away ends the search.
pub fn search_key(
    search: &mut Option<String>,
    history: &History,
    editor: &mut Editor,
    key: Key,
) -> bool {
    let Some(query) = search.as_mut() else {
        return false;
    };
    match key {
        Key::Char(c) => query.push(c),
        Key::Backspace => {
            query.pop();
        }
        Key::Enter => {
            if let Some(line) = history.search(query).into_iter().next() {
                editor.set(&line);
            }
            *search = None;
            return false;
        }
        Key::Esc | Key::Ctrl('g') | Key::Interrupt => {
            *search = None;
            return false;
        }
        _ => {}
    }
    if query.is_empty() {
        *search = None;
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// A history of its own: the tests run in parallel and each one
    /// pushes to its file.
    fn history() -> History {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        History::load(std::env::temp_dir().join(format!(
            "ka-policy-test-{}-{}.jsonl",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )))
    }

    fn press(
        editor: &mut Editor,
        history: &mut History,
        quit_armed: &mut Option<Instant>,
        key: Key,
        busy: bool,
    ) -> Step {
        step(editor, history, quit_armed, &key, busy)
    }

    fn type_text(editor: &mut Editor, text: &str) {
        for c in text.chars() {
            editor.insert(c);
        }
    }

    #[test]
    fn enter_submits_the_draft_and_remembers_it() {
        let (mut editor, mut history, mut armed) = (Editor::default(), history(), None);
        type_text(&mut editor, "hello");
        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Enter, false),
            Step::Submit("hello".into())
        );
        assert!(editor.is_empty(), "the draft is gone once submitted");
        // Up recalls what was submitted.
        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Up, false),
            Step::Edited
        );
        assert_eq!(editor.text(), "hello");
        // Down past the newest entry restores the empty draft.
        press(&mut editor, &mut history, &mut armed, Key::Down, false);
        assert!(editor.is_empty());
    }

    #[test]
    fn enter_on_a_blank_draft_submits_nothing() {
        let (mut editor, mut history, mut armed) = (Editor::default(), history(), None);
        type_text(&mut editor, "   ");
        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Enter, false),
            Step::Edited
        );
        assert!(editor.is_empty());
        press(&mut editor, &mut history, &mut armed, Key::Up, false);
        assert!(editor.is_empty(), "a blank line never enters the history");
    }

    #[test]
    fn ctrl_c_clears_a_draft_stops_a_turn_and_quits_twice() {
        let (mut editor, mut history, mut armed) = (Editor::default(), history(), None);
        type_text(&mut editor, "draft");
        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Interrupt, false),
            Step::Edited
        );
        assert!(
            editor.is_empty(),
            "a non-empty draft is cleared, not a quit"
        );

        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Interrupt, true),
            Step::Interrupt,
            "an empty draft stops the running turn"
        );

        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Interrupt, false),
            Step::QuitArmed
        );
        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Interrupt, false),
            Step::Quit
        );
        assert!(armed.is_none(), "the quit fired");

        // An arming older than the window does not count.
        armed = Instant::now().checked_sub(QUIT_ARM + Duration::from_secs(1));
        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Interrupt, false),
            Step::QuitArmed
        );
    }

    #[test]
    fn a_submission_disarms_the_quit() {
        let (mut editor, mut history, mut armed) = (Editor::default(), history(), None);
        press(&mut editor, &mut history, &mut armed, Key::Interrupt, false);
        type_text(&mut editor, "hi");
        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Enter, false),
            Step::Submit("hi".into())
        );
        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Interrupt, false),
            Step::QuitArmed,
            "Ctrl-C after a submission arms again instead of quitting"
        );
    }

    #[test]
    fn esc_stops_a_running_turn_and_ctrl_d_leaves_only_an_empty_draft() {
        let (mut editor, mut history, mut armed) = (Editor::default(), history(), None);
        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Esc, true),
            Step::Interrupt
        );
        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Esc, false),
            Step::Edited
        );
        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Eof, false),
            Step::Quit
        );
        type_text(&mut editor, "x");
        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Eof, false),
            Step::Ignored
        );
    }

    #[test]
    fn the_editing_keys_edit_the_draft() {
        let (mut editor, mut history, mut armed) = (Editor::default(), history(), None);
        type_text(&mut editor, "one two");
        press(&mut editor, &mut history, &mut armed, Key::Home, false);
        press(&mut editor, &mut history, &mut armed, Key::WordRight, false);
        press(&mut editor, &mut history, &mut armed, Key::Ctrl('k'), false);
        assert_eq!(editor.text(), "one", "Ctrl-K kills to the end");
        assert_eq!(
            press(&mut editor, &mut history, &mut armed, Key::Ctrl('y'), false),
            Step::Edited
        );
        assert_eq!(editor.text(), "one two", "Ctrl-Y yanks the kill back");
        press(&mut editor, &mut history, &mut armed, Key::Ctrl('w'), false);
        assert_eq!(
            editor.text(),
            "one ",
            "Ctrl-W kills the word before the cursor"
        );
        press(&mut editor, &mut history, &mut armed, Key::Ctrl('u'), false);
        assert!(editor.is_empty(), "Ctrl-U kills to the start");
        press(
            &mut editor,
            &mut history,
            &mut armed,
            Key::Paste("a\nb".into()),
            false,
        );
        assert_eq!(editor.text(), "a\nb", "a paste keeps its newlines");
        press(&mut editor, &mut history, &mut armed, Key::Newline, false);
        assert_eq!(editor.text(), "a\nb ", "a typed newline folds to a space");
    }

    #[test]
    fn the_rest_is_a_request_the_client_carries_out() {
        let (mut editor, mut history, mut armed) = (Editor::default(), history(), None);
        for (key, want) in [
            (Key::Ctrl('e'), Step::ExpandTool),
            (Key::Ctrl('l'), Step::ClearScreen),
            (Key::Ctrl('o'), Step::ToggleTools),
            (Key::Ctrl('t'), Step::ToggleThinking),
            (Key::Tab, Step::Complete),
            (Key::Ctrl('r'), Step::Search),
            (Key::Ctrl('g'), Step::ExternalEditor),
            (Key::BackTab, Step::Ignored),
            (Key::Ctrl('\\'), Step::Ignored),
        ] {
            assert_eq!(
                press(&mut editor, &mut history, &mut armed, key.clone(), false),
                want,
                "{key:?}"
            );
        }
    }

    /// The reverse-search state machine: Enter takes the hit into the
    /// draft, Esc / Ctrl-G / Ctrl-C cancel, backspacing the query away ends
    /// the search.
    #[test]
    fn reverse_search_state_machine() {
        let mut history = history();
        history.push("hello there");
        history.push("bye now");

        // `hel` + Enter: the hit lands in the draft, the search ends.
        let (mut editor, mut search) = (Editor::default(), Some(String::new()));
        for c in "hel".chars() {
            assert!(search_key(&mut search, &history, &mut editor, Key::Char(c)));
        }
        assert!(!search_key(&mut search, &history, &mut editor, Key::Enter));
        assert_eq!(editor.text(), "hello there");
        assert!(search.is_none());

        // Esc cancels: the draft keeps whatever it held.
        editor.set("draft");
        let mut search = Some(String::new());
        assert!(search_key(
            &mut search,
            &history,
            &mut editor,
            Key::Char('b')
        ));
        assert!(!search_key(&mut search, &history, &mut editor, Key::Esc));
        assert_eq!(editor.text(), "draft");

        // Backspacing the query away exits the search.
        let mut search = Some(String::new());
        assert!(search_key(
            &mut search,
            &history,
            &mut editor,
            Key::Char('x')
        ));
        assert!(!search_key(
            &mut search,
            &history,
            &mut editor,
            Key::Backspace
        ));
        assert!(search.is_none());

        // Ctrl-G and Ctrl-C cancel too.
        for key in [Key::Ctrl('g'), Key::Interrupt] {
            let mut search = Some(String::new());
            assert!(search_key(
                &mut search,
                &history,
                &mut editor,
                Key::Char('b')
            ));
            assert!(!search_key(&mut search, &history, &mut editor, key.clone()));
            assert!(search.is_none());
        }
    }
}

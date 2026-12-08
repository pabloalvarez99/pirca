//! A line editor for a terminal.
//!
//! [`Editor::read`] shows a prompt and returns the line a person typed. In between it handles
//! the keys people expect from a shell: moving and deleting by character, word and line,
//! history with search, completion, pasted text, and lines that go on over several lines.
//!
//! The parts that decide what a key does and what the screen should show know nothing about
//! terminals, and are tested without one. Only this file reads and writes the terminal.

pub mod buffer;
pub mod history;
pub mod keys;
pub mod screen;
pub mod width;

use crate::sys;
use buffer::Buffer;
use history::History;
use keys::{Decoder, Key};
use screen::Screen;
use std::io::{self, Write};
use std::ops::Range;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

/// What the editor needs to know about the language being typed.
pub trait Assist {
    /// True when `text` can be run as it stands. When it cannot, Enter starts a new line.
    fn is_complete(&self, text: &str) -> bool;
    /// What could stand in place of the word that ends at `cursor`.
    fn complete(&mut self, text: &str, cursor: usize) -> Completion;
}

pub struct Completion {
    /// The bytes of the text that a candidate replaces.
    pub range: Range<usize>,
    pub candidates: Vec<Candidate>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// What goes into the text, quoted as the text around it needs.
    pub text: String,
    /// What a list of candidates shows for it.
    pub label: String,
    /// True when nothing more can follow in the same word, as after a file name. A space is
    /// then added. After a directory it is not, because the path may go on.
    pub finished: bool,
}

/// What `read` returns.
#[derive(Debug, PartialEq, Eq)]
pub enum Input {
    Line(String),
    /// Ctrl-C: the line was given up.
    Interrupted,
    /// Ctrl-D on an empty line, or the terminal is gone.
    End,
    /// A signal asked the program to stop.
    Killed(i32),
}

/// What a key did, for the part that owns the terminal to act on.
#[derive(Debug, PartialEq, Eq)]
enum Effect {
    Nothing,
    Redraw,
    Bell,
    /// Clear the screen and draw the line at its top.
    Clear,
    /// Show these below the line.
    List(Vec<String>),
    Submit,
    Interrupt,
    End,
}

struct Search {
    query: String,
    /// The history entry shown, when the query matches one.
    found: Option<usize>,
    /// What the line was before the search, to give back if the search is given up.
    before: Buffer,
}

/// The line being edited, and what each key does to it.
#[derive(Default)]
struct Line {
    buffer: Buffer,
    search: Option<Search>,
}

fn common_prefix<'a>(mut texts: impl Iterator<Item = &'a str>) -> &'a str {
    let Some(mut prefix) = texts.next() else {
        return "";
    };
    for text in texts {
        let same = prefix
            .char_indices()
            .zip(text.chars())
            .find(|((_, a), b)| a != b)
            .map_or(prefix.len().min(text.len()), |((index, _), _)| index);
        prefix = &prefix[..same];
    }
    prefix
}

impl Line {
    fn key(
        &mut self,
        key: Key,
        history: &mut History,
        killed: &mut String,
        assist: &mut dyn Assist,
    ) -> Effect {
        if self.search.is_some() {
            return self.search_key(key, history, killed, assist);
        }
        let buffer = &mut self.buffer;
        match key {
            Key::Char(ch) => buffer.insert(ch.encode_utf8(&mut [0; 4])),
            Key::Paste(text) => buffer.insert(&text),
            Key::AltEnter => buffer.insert("\n"),
            Key::Enter if assist.is_complete(buffer.text()) => return Effect::Submit,
            Key::Enter => {
                buffer.end();
                buffer.insert("\n");
            }
            Key::Tab => return self.complete(assist),
            Key::Backspace => {
                return if buffer.delete_back() {
                    Effect::Redraw
                } else {
                    Effect::Nothing
                }
            }
            Key::Ctrl('d') if buffer.is_empty() => return Effect::End,
            Key::Delete | Key::Ctrl('d') => {
                return if buffer.delete_forward() {
                    Effect::Redraw
                } else {
                    Effect::Nothing
                }
            }
            Key::Left | Key::Ctrl('b') => buffer.left(),
            Key::Right | Key::Ctrl('f') => buffer.right(),
            Key::Home | Key::Ctrl('a') => buffer.home(),
            Key::End | Key::Ctrl('e') => buffer.end(),
            Key::WordLeft | Key::Alt('b') => buffer.word_left(),
            Key::WordRight | Key::Alt('f') => buffer.word_right(),
            // Inside a text of several lines the arrows move between its lines first.
            Key::Up | Key::Ctrl('p') => {
                if !buffer.up() {
                    match history.older(buffer.text()) {
                        Some(entry) => buffer.set(entry),
                        None => return Effect::Bell,
                    }
                }
            }
            Key::Down | Key::Ctrl('n') => {
                if !buffer.down() {
                    match history.newer() {
                        Some(entry) => buffer.set(entry),
                        None => return Effect::Nothing,
                    }
                }
            }
            Key::Ctrl('k') => *killed = buffer.kill_to_end(),
            Key::Ctrl('u') => *killed = buffer.kill_to_start(),
            Key::Ctrl('w') | Key::AltBackspace => *killed = buffer.kill_word_back(),
            Key::Alt('d') => *killed = buffer.kill_word_forward(),
            Key::Ctrl('y') => buffer.insert(killed),
            Key::Ctrl('l') => return Effect::Clear,
            Key::Ctrl('c') => return Effect::Interrupt,
            Key::Ctrl('r') => {
                self.search = Some(Search {
                    query: String::new(),
                    found: None,
                    before: buffer.clone(),
                })
            }
            Key::Ctrl(_) | Key::Alt(_) | Key::Escape | Key::Unknown => return Effect::Nothing,
        }
        Effect::Redraw
    }

    fn search_key(
        &mut self,
        key: Key,
        history: &mut History,
        killed: &mut String,
        assist: &mut dyn Assist,
    ) -> Effect {
        let search = self.search.as_mut().expect("a search is going on");
        let newest = |query: &str| history.find(query, history.len()).map(|(index, _)| index);
        match key {
            Key::Char(ch) => {
                search.query.push(ch);
                search.found = newest(&search.query);
            }
            Key::Paste(text) => {
                search.query.push_str(&text);
                search.found = newest(&search.query);
            }
            Key::Backspace => {
                search.query.pop();
                search.found = newest(&search.query);
            }
            // The same key again looks further back.
            Key::Ctrl('r') => {
                match history.find(&search.query, search.found.unwrap_or(history.len())) {
                    Some((index, _)) => search.found = Some(index),
                    None => return Effect::Bell,
                }
            }
            Key::Ctrl('g') | Key::Escape => {
                self.buffer = self.search.take().expect("a search is going on").before;
                return Effect::Redraw;
            }
            // Any other key ends the search with what it found, and then does what it does.
            other => {
                let search = self.search.take().expect("a search is going on");
                self.buffer = match search.found {
                    Some(index) => {
                        Buffer::from(history.find("", index + 1).map_or("", |(_, entry)| entry))
                    }
                    None => search.before,
                };
                return self.key(other, history, killed, assist);
            }
        }
        Effect::Redraw
    }

    fn complete(&mut self, assist: &mut dyn Assist) -> Effect {
        let Completion { range, candidates } =
            assist.complete(self.buffer.text(), self.buffer.cursor());
        match candidates.as_slice() {
            [] => Effect::Bell,
            [only] => {
                let ending = if only.finished { " " } else { "" };
                self.buffer
                    .replace(range, &format!("{}{ending}", only.text));
                Effect::Redraw
            }
            several => {
                // Go as far as the candidates agree. When that is no further, show them.
                let common = common_prefix(several.iter().map(|candidate| candidate.text.as_str()));
                if common.len() > range.len() {
                    self.buffer.replace(range, common);
                    Effect::Redraw
                } else {
                    Effect::List(
                        several
                            .iter()
                            .map(|candidate| candidate.label.clone())
                            .collect(),
                    )
                }
            }
        }
    }

    /// The prompt and the text to show, and where the cursor is in that text.
    fn shown<'a>(&'a self, prompt: &'a str, history: &'a History) -> (String, &'a str, usize) {
        match &self.search {
            None => (prompt.to_string(), self.buffer.text(), self.buffer.cursor()),
            Some(search) => {
                let entry = match search.found {
                    Some(index) => history.find("", index + 1).map_or("", |(_, entry)| entry),
                    None => search.before.text(),
                };
                let state = if search.found.is_none() && !search.query.is_empty() {
                    "no match for"
                } else {
                    "search"
                };
                (format!("({state} '{}') ", search.query), entry, entry.len())
            }
        }
    }
}

/// Lays names out in columns, down then across, as `ls` does.
fn columns(names: &[String], width: usize) -> String {
    const MOST: usize = 120;
    let shown = &names[..names.len().min(MOST)];
    let widest = shown.iter().map(|name| width::of(name)).max().unwrap_or(0) + 2;
    let per_row = (width / widest).max(1);
    let rows = shown.len().div_ceil(per_row);
    let mut out = String::new();
    for row in 0..rows {
        for column in 0..per_row {
            let Some(name) = shown.get(column * rows + row) else {
                continue;
            };
            out.push_str(name);
            if shown.get((column + 1) * rows + row).is_some() {
                out.push_str(&" ".repeat(widest - width::of(name)));
            }
        }
        out.push_str("\r\n");
    }
    if names.len() > MOST {
        out.push_str(&format!("and {} more\r\n", names.len() - MOST));
    }
    out
}

pub struct Editor {
    history: History,
    killed: String,
    /// The terminal's settings as the editor found them. They are in force whenever no line
    /// is being read, so a command always starts on a terminal that behaves normally.
    cooked: sys::Termios,
    decoder: Decoder,
    /// Keys that arrived after the line they followed was complete. They belong to the next.
    ahead: Vec<Key>,
}

/// Puts the terminal back when a read ends, however it ends.
struct Raw<'a> {
    cooked: &'a sys::Termios,
}

impl Drop for Raw<'_> {
    fn drop(&mut self) {
        let _ = send("\x1b[?2004l");
        let _ = self.cooked.apply(io::stdin().as_fd());
    }
}

fn send(text: &str) -> io::Result<()> {
    io::stderr().write_all(text.as_bytes())
}

impl Editor {
    /// An editor on the terminal that standard input is.
    pub fn new(history: History) -> io::Result<Editor> {
        Ok(Editor {
            history,
            killed: String::new(),
            cooked: sys::Termios::read(io::stdin().as_fd())?,
            decoder: Decoder::default(),
            ahead: Vec::new(),
        })
    }

    /// Shows `prompt` and returns what the person typed. Lines of the text after the first
    /// start with `continuation`. `signals` is a signal descriptor: SIGINT gives the line up,
    /// SIGTERM and SIGHUP end the read, and any other signal redraws the line, which is what a
    /// change of the window's size calls for.
    pub fn read(
        &mut self,
        prompt: &str,
        continuation: &str,
        assist: &mut dyn Assist,
        signals: BorrowedFd,
    ) -> io::Result<Input> {
        let stdin = io::stdin();
        self.cooked.raw().apply(stdin.as_fd())?;
        let _raw = Raw {
            cooked: &self.cooked,
        };
        // With this on, the terminal marks pasted text, so that a paste is never run halfway.
        send("\x1b[?2004h")?;
        self.history.rewind();
        // A command can leave the cursor in the middle of a line, and a terminal does not say
        // where its cursor is. A mark and a row's worth of spaces settle it. From the first
        // column they fill the row exactly, and the row is then cleared. From anywhere else
        // they run over into the next row, where the prompt then starts, and the mark stays
        // behind to show that the output did not end its last line.
        send(&format!(
            "\x1b[7m%\x1b[0m{}\r\x1b[K",
            " ".repeat(terminal_width().saturating_sub(1))
        ))?;

        let mut line = Line::default();
        let mut screen = Screen::default();
        let mut bytes = [0u8; 4096];
        let mut keys = std::mem::take(&mut self.ahead);
        let mut redraw = true;
        loop {
            let mut pending = keys.drain(..);
            while let Some(key) = pending.next() {
                // The frame as it stands when the line is left, with the cursor at its end.
                let leave = |line: &Line, screen: &mut Screen, history: &History| {
                    let (prompt, text, _) = line.shown(prompt, history);
                    let frame =
                        screen::frame(&prompt, continuation, text, text.len(), terminal_width());
                    let below = if frame.ends_on_empty_row() {
                        ""
                    } else {
                        "\r\n"
                    };
                    format!("{}{below}", screen.draw(&frame))
                };
                match line.key(key, &mut self.history, &mut self.killed, assist) {
                    Effect::Nothing => {}
                    Effect::Redraw => redraw = true,
                    Effect::Bell => send("\x07")?,
                    Effect::Clear => {
                        send("\x1b[H\x1b[2J")?;
                        screen.forget();
                        redraw = true;
                    }
                    Effect::List(names) => {
                        send(&format!(
                            "{}{}",
                            leave(&line, &mut screen, &self.history),
                            columns(&names, terminal_width())
                        ))?;
                        screen.forget();
                        redraw = true;
                    }
                    Effect::Submit => {
                        send(&leave(&line, &mut screen, &self.history))?;
                        self.ahead = pending.collect();
                        let text = line.buffer.text().to_string();
                        self.history.add(&text);
                        return Ok(Input::Line(text));
                    }
                    Effect::Interrupt => {
                        let left = leave(&line, &mut screen, &self.history);
                        send(&format!("{}^C\r\n", left.trim_end_matches("\r\n")))?;
                        self.ahead = pending.collect();
                        return Ok(Input::Interrupted);
                    }
                    Effect::End => {
                        send("\r\n")?;
                        return Ok(Input::End);
                    }
                }
            }
            drop(pending);
            if redraw {
                let (prompt, text, cursor) = line.shown(prompt, &self.history);
                send(&screen.draw(&screen::frame(
                    &prompt,
                    continuation,
                    text,
                    cursor,
                    terminal_width(),
                )))?;
                redraw = false;
            }

            let mut fds = [
                sys::PollFd::readable(stdin.as_fd().as_raw_fd()),
                sys::PollFd::readable(signals.as_raw_fd()),
            ];
            // After ESC, a short wait tells the Escape key from the start of a longer sequence.
            sys::poll_fds(&mut fds, if self.decoder.is_waiting() { 50 } else { -1 })?;
            if fds[1].is_ready() {
                while let Some(signal) = sys::read_signal(signals)? {
                    match signal {
                        sys::SIGINT => keys.push(Key::Ctrl('c')),
                        sys::SIGTERM | sys::SIGHUP => {
                            send("\r\n")?;
                            return Ok(Input::Killed(signal));
                        }
                        _ => redraw = true,
                    }
                }
            }
            if fds[0].is_ready() {
                match sys::read_some(stdin.as_fd(), &mut bytes)? {
                    Some(0) => {
                        send("\r\n")?;
                        return Ok(Input::End);
                    }
                    Some(count) => bytes[..count]
                        .iter()
                        .for_each(|byte| self.decoder.feed(*byte, &mut keys)),
                    None => {}
                }
            } else if self.decoder.is_waiting() {
                self.decoder.flush(&mut keys);
            }
        }
    }
}

fn terminal_width() -> usize {
    sys::terminal_width(io::stderr().as_fd()).unwrap_or(80)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Completes from a fixed list of words, and wants every quote closed.
    struct Words(&'static [&'static str]);

    impl Assist for Words {
        fn is_complete(&self, text: &str) -> bool {
            text.matches('"').count().is_multiple_of(2)
        }

        fn complete(&mut self, text: &str, cursor: usize) -> Completion {
            let start = text[..cursor].rfind(' ').map_or(0, |index| index + 1);
            let word = &text[start..cursor];
            let candidates = self
                .0
                .iter()
                .filter(|name| name.starts_with(word))
                .map(|name| Candidate {
                    text: name.to_string(),
                    label: name.to_string(),
                    finished: !name.ends_with('/'),
                })
                .collect();
            Completion {
                range: start..cursor,
                candidates,
            }
        }
    }

    struct Typist {
        line: Line,
        history: History,
        killed: String,
        assist: Words,
    }

    impl Typist {
        fn new(history: &[&str]) -> Typist {
            let mut kept = History::in_memory();
            history.iter().for_each(|line| kept.add(line));
            Typist {
                line: Line::default(),
                history: kept,
                killed: String::new(),
                assist: Words(&["src/", "scripts/", "setup.py", "Makefile"]),
            }
        }

        fn key(&mut self, key: Key) -> Effect {
            self.line
                .key(key, &mut self.history, &mut self.killed, &mut self.assist)
        }

        fn keys(&mut self, keys: impl IntoIterator<Item = Key>) -> Effect {
            keys.into_iter()
                .map(|key| self.key(key))
                .last()
                .unwrap_or(Effect::Nothing)
        }

        fn typed(&mut self, text: &str) -> Effect {
            self.keys(text.chars().map(Key::Char))
        }

        /// The text with `|` where the cursor is.
        fn shows(&self) -> String {
            let (_, text, cursor) = self.line.shown("$ ", &self.history);
            format!("{}|{}", &text[..cursor], &text[cursor..])
        }
    }

    #[test]
    fn typing_moving_and_cutting() {
        let mut typist = Typist::new(&[]);
        typist.typed("echo hello world");
        typist.keys([Key::Ctrl('a'), Key::WordRight, Key::Right]);
        assert_eq!(typist.shows(), "echo |hello world");
        typist.key(Key::Ctrl('k'));
        assert_eq!(
            (typist.shows(), typist.killed.as_str()),
            ("echo |".to_string(), "hello world")
        );
        typist.typed("bye ");
        typist.key(Key::Ctrl('y'));
        assert_eq!(typist.shows(), "echo bye hello world|");
        typist.keys([Key::Ctrl('w'), Key::AltBackspace]);
        assert_eq!(typist.shows(), "echo bye |");
        assert_eq!(typist.key(Key::Enter), Effect::Submit);
    }

    #[test]
    fn enter_starts_a_new_line_while_the_text_is_not_complete() {
        let mut typist = Typist::new(&[]);
        typist.typed("echo \"one");
        assert_eq!(typist.key(Key::Enter), Effect::Redraw);
        typist.typed("two\"");
        assert_eq!(typist.shows(), "echo \"one\ntwo\"|");
        // Up and down move inside the text before they reach for the history.
        assert_eq!(typist.key(Key::Up), Effect::Redraw);
        assert_eq!(typist.shows(), "echo| \"one\ntwo\"");
        assert_eq!(typist.key(Key::Enter), Effect::Submit);
        // Alt and Enter break the line even where Enter alone would run it.
        let mut typist = Typist::new(&[]);
        typist.typed("ls");
        typist.key(Key::AltEnter);
        assert_eq!(typist.shows(), "ls\n|");
    }

    #[test]
    fn pasted_text_is_inserted_and_never_run() {
        let mut typist = Typist::new(&[]);
        assert_eq!(
            typist.key(Key::Paste("rm -rf build\nmake\n".into())),
            Effect::Redraw
        );
        assert_eq!(typist.shows(), "rm -rf build\nmake\n|");
    }

    #[test]
    fn the_arrows_walk_the_history_and_bring_the_draft_back() {
        let mut typist = Typist::new(&["make", "make test"]);
        typist.typed("git");
        typist.key(Key::Up);
        assert_eq!(typist.shows(), "make test|");
        typist.key(Key::Up);
        assert_eq!(typist.shows(), "make|");
        assert_eq!(typist.key(Key::Up), Effect::Bell);
        typist.keys([Key::Down, Key::Down]);
        assert_eq!(typist.shows(), "git|");
    }

    #[test]
    fn a_search_shows_the_newest_match_and_goes_further_back_on_request() {
        let mut typist = Typist::new(&["cargo build", "git status", "cargo test --all", "ls"]);
        typist.typed("draft");
        typist.key(Key::Ctrl('r'));
        typist.typed("car");
        assert_eq!(
            typist.line.shown("$ ", &typist.history).0,
            "(search 'car') "
        );
        assert_eq!(typist.shows(), "cargo test --all|");
        typist.key(Key::Ctrl('r'));
        assert_eq!(typist.shows(), "cargo build|");
        assert_eq!(
            typist.key(Key::Ctrl('r')),
            Effect::Bell,
            "nothing older matches"
        );
        // A key that is not part of the search ends it and then acts on what was found.
        typist.key(Key::Ctrl('a'));
        assert_eq!(typist.shows(), "|cargo build");

        // Giving the search up brings back what was being typed.
        let mut typist = Typist::new(&["cargo build"]);
        typist.typed("draft");
        typist.key(Key::Ctrl('r'));
        typist.typed("zzz");
        assert_eq!(
            typist.line.shown("$ ", &typist.history).0,
            "(no match for 'zzz') "
        );
        typist.key(Key::Escape);
        assert_eq!(typist.shows(), "draft|");

        // Enter runs what the search found.
        let mut typist = Typist::new(&["cargo build"]);
        typist.key(Key::Ctrl('r'));
        typist.typed("bui");
        assert_eq!(typist.key(Key::Enter), Effect::Submit);
        assert_eq!(typist.line.buffer.text(), "cargo build");
    }

    #[test]
    fn tab_completes_as_far_as_the_candidates_agree_and_then_lists_them() {
        let mut typist = Typist::new(&[]);
        typist.typed("cat M");
        assert_eq!(typist.key(Key::Tab), Effect::Redraw);
        assert_eq!(
            typist.shows(),
            "cat Makefile |",
            "a single finished candidate is followed by a space"
        );
        typist.typed("sr");
        typist.key(Key::Tab);
        assert_eq!(
            typist.shows(),
            "cat Makefile src/|",
            "a directory is not, because the path may go on"
        );

        let mut typist = Typist::new(&[]);
        typist.typed("ls s");
        assert_eq!(
            typist.key(Key::Tab),
            Effect::List(vec!["src/".into(), "scripts/".into(), "setup.py".into()])
        );
        assert_eq!(typist.shows(), "ls s|");
        typist.typed("c");
        typist.key(Key::Tab);
        assert_eq!(typist.shows(), "ls scripts/|");
        typist.typed("x");
        assert_eq!(typist.key(Key::Tab), Effect::Bell);
    }

    #[test]
    fn ctrl_d_ends_only_an_empty_line_and_ctrl_c_gives_the_line_up() {
        let mut typist = Typist::new(&[]);
        assert_eq!(typist.key(Key::Ctrl('d')), Effect::End);
        typist.typed("ab");
        typist.key(Key::Left);
        assert_eq!(typist.key(Key::Ctrl('d')), Effect::Redraw);
        assert_eq!(typist.shows(), "a|");
        assert_eq!(typist.key(Key::Ctrl('c')), Effect::Interrupt);
    }

    #[test]
    fn names_are_listed_in_columns_down_then_across() {
        let names: Vec<String> = ["a", "bb", "ccc", "d", "ee"]
            .iter()
            .map(|name| name.to_string())
            .collect();
        assert_eq!(columns(&names, 15), "a    ccc  ee\r\nbb   d\r\n");
        assert_eq!(columns(&names, 12), "a    d\r\nbb   ee\r\nccc\r\n");
        assert_eq!(columns(&names, 4), "a\r\nbb\r\nccc\r\nd\r\nee\r\n");
        assert_eq!(
            common_prefix(["src/main.rs", "src/math.rs", "src/ma"].into_iter()),
            "src/ma"
        );
        assert_eq!(common_prefix(["ñandú", "ñato"].into_iter()), "ña");
    }
}

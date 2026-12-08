//! Where text lands on a terminal, and what to send so that it lands there.
//!
//! A terminal does not report where its cursor is, so the editor works it out: it knows the
//! width, and it places every line break itself. It never leaves a line for the terminal to
//! wrap, because terminals differ on where the cursor is after a character fills the last
//! column.

use super::width::width;
use std::fmt::Write;

/// A prompt and a text, laid out for a terminal of some width.
#[derive(Debug)]
pub struct Frame {
    /// What to write, starting in the first column of the frame's first row.
    bytes: String,
    /// Row and column of the cursor. Rows count from the frame's first row.
    cursor: (usize, usize),
    /// Row and column where the writing ends.
    end: (usize, usize),
}

impl Frame {
    /// True when the writing ends at the start of a row with nothing on it, as it does after
    /// a line that filled the row before.
    pub fn ends_on_empty_row(&self) -> bool {
        self.end.0 > 0 && self.end.1 == 0
    }
}

struct Pen {
    out: String,
    row: usize,
    col: usize,
    width: usize,
}

impl Pen {
    fn line_break(&mut self) {
        self.out.push_str("\r\n");
        self.row += 1;
        self.col = 0;
    }

    /// Writes one character, on the next row when it does not fit on this one.
    fn cell(&mut self, ch: char) {
        let columns = width(ch);
        if columns > 0 && self.col > 0 && self.col + columns > self.width {
            self.line_break();
        }
        self.out.push(ch);
        self.col += columns;
    }

    /// Where the next character goes. A full row is ended first, so that the answer is never
    /// "past the last column".
    fn place(&mut self) -> (usize, usize) {
        if self.col >= self.width {
            self.line_break();
        }
        (self.row, self.col)
    }

    /// Writes prompt text. Colour sequences in it take no room.
    fn styled(&mut self, text: &str) {
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            if ch != '\x1b' {
                self.cell(ch);
                continue;
            }
            self.out.push(ch);
            // ESC [ parameters, then one final character.
            for ch in chars.by_ref() {
                self.out.push(ch);
                if ch != '[' && ('\x40'..='\x7e').contains(&ch) {
                    break;
                }
            }
        }
    }

    /// Writes one character of the text being edited. A control character is shown as a caret
    /// and a letter, because sent as it is the terminal would act on it.
    fn plain(&mut self, ch: char) {
        if ch.is_control() {
            self.cell('^');
            self.cell(if ch.is_ascii() {
                (ch as u8 ^ 0x40) as char
            } else {
                '?'
            });
        } else {
            self.cell(ch);
        }
    }
}

/// Lays out `prompt` followed by `text`. Each line of `text` after the first starts with
/// `continuation`. `cursor` is a byte offset into `text`.
pub fn frame(prompt: &str, continuation: &str, text: &str, cursor: usize, width: usize) -> Frame {
    // Two columns is the least that holds any character.
    let mut pen = Pen {
        out: String::new(),
        row: 0,
        col: 0,
        width: width.max(2),
    };
    pen.styled(prompt);
    let mut at = None;
    for (index, ch) in text.char_indices() {
        if index == cursor {
            at = Some(pen.place());
        }
        if ch == '\n' {
            pen.line_break();
            pen.styled(continuation);
        } else {
            pen.plain(ch);
        }
    }
    let end = pen.place();
    Frame {
        bytes: pen.out,
        cursor: at.unwrap_or(end),
        end,
    }
}

/// Remembers where the last frame left the cursor. That is all it takes to draw the next
/// frame over it.
#[derive(Default)]
pub struct Screen {
    /// How many rows below the frame's first row the cursor is.
    cursor_row: usize,
}

impl Screen {
    /// What to send so that `frame` replaces the frame drawn before.
    pub fn draw(&mut self, frame: &Frame) -> String {
        let mut out = String::from("\r");
        if self.cursor_row > 0 {
            let _ = write!(out, "\x1b[{}A", self.cursor_row);
        }
        out.push_str("\x1b[J");
        out.push_str(&frame.bytes);
        out.push('\r');
        if frame.end.0 > frame.cursor.0 {
            let _ = write!(out, "\x1b[{}A", frame.end.0 - frame.cursor.0);
        }
        if frame.cursor.1 > 0 {
            let _ = write!(out, "\x1b[{}C", frame.cursor.1);
        }
        self.cursor_row = frame.cursor.0;
        out
    }

    /// Forgets the frame. What is drawn next starts on the row the cursor is on.
    pub fn forget(&mut self) {
        self.cursor_row = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::vt::Vt;

    /// Draws a frame on an empty terminal and returns what the terminal shows.
    fn drawn(prompt: &str, text: &str, cursor: usize, width: usize) -> (String, (usize, usize)) {
        let mut terminal = Vt::new(width, 50);
        let frame = frame(prompt, "> ", text, cursor, width);
        terminal.feed(Screen::default().draw(&frame).as_bytes());
        assert_eq!(terminal.cursor(), frame.cursor, "the terminal's cursor is where the frame says, for {text:?} at {cursor} in {width} columns");
        (terminal.screen(), terminal.cursor())
    }

    #[test]
    fn a_short_line_stands_after_its_prompt() {
        assert_eq!(
            drawn("$ ", "echo hi", 7, 40),
            ("$ echo hi".to_string(), (0, 9))
        );
        assert_eq!(drawn("$ ", "echo hi", 0, 40).1, (0, 2));
        assert_eq!(drawn("$ ", "", 0, 40), ("$".to_string(), (0, 2)));
    }

    #[test]
    fn colour_in_the_prompt_takes_no_room() {
        assert_eq!(
            drawn("\x1b[1;32mpirca\x1b[0m:3 $ ", "ls", 2, 40),
            ("pirca:3 $ ls".to_string(), (0, 12))
        );
    }

    #[test]
    fn a_long_line_breaks_where_the_terminal_is_wide() {
        let (screen, cursor) = drawn("$ ", "abcdefghijkl", 12, 8);
        assert_eq!(screen, "$ abcdef\nghijkl");
        assert_eq!(cursor, (1, 6));
        // A line that fills the row exactly puts the cursor at the start of the next one.
        assert_eq!(
            drawn("$ ", "abcdef", 6, 8),
            ("$ abcdef".to_string(), (1, 0))
        );
        assert_eq!(
            drawn("$ ", "abcdefg", 6, 8).1,
            (1, 0),
            "the cursor before a character that starts a row is on that row"
        );
    }

    #[test]
    fn a_wide_character_moves_whole_to_the_next_row() {
        let (screen, cursor) = drawn("$ ", "abcde日本", 11, 8);
        assert_eq!(screen, "$ abcde\n日本");
        assert_eq!(cursor, (1, 4));
        assert_eq!(
            drawn("", "e\u{0301}x", 3, 8).1,
            (0, 1),
            "an accent that combines takes no column"
        );
    }

    #[test]
    fn lines_of_the_text_start_with_the_continuation_prompt() {
        let text = "for f in *; do\n  echo $f\ndone";
        let (screen, cursor) = drawn("$ ", text, text.len(), 40);
        assert_eq!(screen, "$ for f in *; do\n>   echo $f\n> done");
        assert_eq!(cursor, (2, 6));
        assert_eq!(drawn("$ ", text, 15, 40).1, (1, 2));
        // A line that fills its row is followed by one break, not two.
        assert_eq!(drawn("$ ", "abcdef\nxy", 9, 8).0, "$ abcdef\n> xy");
    }

    #[test]
    fn control_characters_are_shown_and_not_obeyed() {
        assert_eq!(drawn("$ ", "a\tb\x1b[2Jc\x7f", 9, 40).0, "$ a^Ib^[[2Jc^?");
    }

    /// The property the editor rests on: drawing a frame over any earlier frame leaves the
    /// screen exactly as drawing it on an empty screen does.
    #[test]
    fn drawing_over_an_old_frame_leaves_only_the_new_one() {
        const PIECES: &[&str] = &[
            "a",
            "bc",
            " ",
            "日",
            "ñ",
            "e\u{0301}",
            "\n",
            "long-word-",
            "🚀",
            "\t",
            "xyz ",
        ];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below as u64) as usize
        };
        for _ in 0..300 {
            let width = 4 + next(30);
            let mut screen = Screen::default();
            let mut terminal = Vt::new(width, 400);
            for _ in 0..6 {
                let text: String = (0..next(12)).map(|_| PIECES[next(PIECES.len())]).collect();
                let boundaries: Vec<usize> = text
                    .char_indices()
                    .map(|(index, _)| index)
                    .filter(|index| !text[*index..].starts_with('\u{0301}'))
                    .chain([text.len()])
                    .collect();
                let cursor = boundaries[next(boundaries.len())];
                let frame = frame("pirca:1 $ ", "> ", &text, cursor, width);
                terminal.feed(screen.draw(&frame).as_bytes());
                let mut clean = Vt::new(width, 400);
                clean.feed(Screen::default().draw(&frame).as_bytes());
                assert_eq!(
                    terminal.screen(),
                    clean.screen(),
                    "{text:?} in {width} columns"
                );
                assert_eq!(
                    terminal.cursor(),
                    frame.cursor,
                    "{text:?} at {cursor} in {width} columns"
                );
            }
        }
    }

    #[test]
    fn a_frame_at_the_bottom_of_the_screen_scrolls_and_is_still_redrawn_in_place() {
        let mut terminal = Vt::new(10, 4);
        terminal.feed(b"one\r\ntwo\r\nthree\r\n");
        let mut screen = Screen::default();
        terminal.feed(
            screen
                .draw(&frame("$ ", "> ", "aaaaaaaaaaaaaaaaaaaa", 20, 10))
                .as_bytes(),
        );
        assert_eq!(
            terminal.lines(),
            ["three", "$ aaaaaaaa", "aaaaaaaaaa", "aa"]
        );
        terminal.feed(screen.draw(&frame("$ ", "> ", "b", 1, 10)).as_bytes());
        assert_eq!(terminal.lines(), ["three", "$ b", "", ""]);
        assert_eq!(terminal.cursor(), (1, 3));
    }
}

//! A small terminal, enough to see what a line editor drew.
//!
//! It keeps a grid of characters and a cursor. It understands what pirca's editor sends: text,
//! carriage return, line feed, backspace, cursor movement and erasing. Colours and modes are
//! ignored. It wraps the way xterm does: a character written in the last column leaves the
//! cursor there, and the wrap happens when the next character arrives.
//!
//! The unit tests of the editor and the tests that drive `pirca shell` on a pseudo terminal
//! share this one file.

#![allow(dead_code)]

/// Marks the second cell of a character that takes two.
const CONTINUES: char = '\0';

pub struct Vt {
    cols: usize,
    grid: Vec<Vec<char>>,
    row: usize,
    col: usize,
    /// Set after a character was written in the last column.
    wrap_pending: bool,
    /// Bytes of a character or of a control sequence that is not complete yet.
    partial: Vec<u8>,
    /// How many lines have scrolled off the top.
    pub scrolled: usize,
    pub bells: usize,
}

fn columns(ch: char) -> usize {
    match ch as u32 {
        0x0300..=0x036F | 0x200B..=0x200F | 0xFE00..=0xFE0F => 0,
        0x1100..=0x115F
        | 0x2E80..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFF00..=0xFF60
        | 0x1F300..=0x1FAFF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

impl Vt {
    pub fn new(cols: usize, rows: usize) -> Vt {
        Vt {
            cols,
            grid: vec![vec![' '; cols]; rows],
            row: 0,
            col: 0,
            wrap_pending: false,
            partial: Vec::new(),
            scrolled: 0,
            bells: 0,
        }
    }

    /// Row and column of the cursor, from the top left of the screen.
    pub fn cursor(&self) -> (usize, usize) {
        (self.row, self.col)
    }

    /// The rows of the screen, without the spaces at their ends.
    pub fn lines(&self) -> Vec<String> {
        self.grid
            .iter()
            .map(|row| {
                row.iter()
                    .filter(|ch| **ch != CONTINUES)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// The screen as one text, without the empty rows at its end.
    pub fn screen(&self) -> String {
        let mut lines = self.lines();
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        lines.join("\n")
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.partial.push(*byte);
            self.take();
        }
    }

    /// Acts on `partial` if it holds something complete.
    fn take(&mut self) {
        let partial = std::mem::take(&mut self.partial);
        match partial[0] {
            0x1b => match partial.get(1) {
                None => self.partial = partial,
                Some(b'[') => match partial.last() {
                    Some(last @ 0x40..=0x7e) if partial.len() > 2 => {
                        self.control(&partial[2..partial.len() - 1], *last)
                    }
                    _ => self.partial = partial,
                },
                // Any other escape is two bytes long and means nothing here.
                Some(_) => {}
            },
            b'\r' => {
                self.col = 0;
                self.wrap_pending = false;
            }
            b'\n' => {
                self.wrap_pending = false;
                self.down();
            }
            0x08 => {
                self.col = self.col.saturating_sub(1);
                self.wrap_pending = false;
            }
            0x07 => self.bells += 1,
            0x00..=0x1f => {}
            _ => match std::str::from_utf8(&partial) {
                Ok(text) => self.put(text.chars().next().unwrap()),
                Err(error) if error.error_len().is_none() => self.partial = partial,
                Err(_) => self.put('\u{fffd}'),
            },
        }
    }

    fn down(&mut self) {
        if self.row + 1 < self.grid.len() {
            self.row += 1;
        } else {
            self.grid.remove(0);
            self.grid.push(vec![' '; self.cols]);
            self.scrolled += 1;
        }
    }

    fn put(&mut self, ch: char) {
        let width = columns(ch);
        if width == 0 {
            return;
        }
        if self.wrap_pending || self.col + width > self.cols {
            self.col = 0;
            self.wrap_pending = false;
            self.down();
        }
        self.grid[self.row][self.col] = ch;
        if width == 2 {
            self.grid[self.row][self.col + 1] = CONTINUES;
        }
        self.col += width;
        if self.col >= self.cols {
            self.col = self.cols - 1;
            self.wrap_pending = true;
        }
    }

    fn control(&mut self, parameters: &[u8], last: u8) {
        let count = std::str::from_utf8(parameters)
            .ok()
            .and_then(|text| text.parse::<usize>().ok())
            .unwrap_or(1)
            .max(1);
        self.wrap_pending &= !matches!(last, b'A' | b'B' | b'C' | b'D' | b'H');
        match last {
            b'A' => self.row = self.row.saturating_sub(count),
            b'B' => self.row = (self.row + count).min(self.grid.len() - 1),
            b'C' => self.col = (self.col + count).min(self.cols - 1),
            b'D' => self.col = self.col.saturating_sub(count),
            b'H' => (self.row, self.col) = (0, 0),
            b'J' if parameters == b"2" => self.grid.iter_mut().for_each(|row| row.fill(' ')),
            b'J' => {
                self.grid[self.row][self.col..].fill(' ');
                self.grid[self.row + 1..]
                    .iter_mut()
                    .for_each(|row| row.fill(' '));
            }
            b'K' => self.grid[self.row][self.col..].fill(' '),
            _ => {}
        }
    }
}

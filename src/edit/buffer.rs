//! The text being edited and the place of the cursor in it.

use super::width::width;

/// A text and a cursor. The cursor is a byte offset that always lies between two characters,
/// and never between a character and the marks that combine with it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Buffer {
    text: String,
    cursor: usize,
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

impl Buffer {
    /// A buffer holding `text`, with the cursor at its end.
    pub fn from(text: &str) -> Buffer {
        Buffer {
            text: text.to_string(),
            cursor: text.len(),
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Replaces everything and puts the cursor at the end.
    pub fn set(&mut self, text: &str) {
        *self = Buffer::from(text);
    }

    pub fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    /// Replaces a range of bytes and puts the cursor after the replacement.
    pub fn replace(&mut self, range: std::ops::Range<usize>, with: &str) {
        self.cursor = range.start + with.len();
        self.text.replace_range(range, with);
    }

    /// The offset one step left of `at`: one character, with the marks that sit on it.
    fn before(&self, at: usize) -> usize {
        let mut chars = self.text[..at].char_indices().rev();
        loop {
            match chars.next() {
                Some((index, ch)) if width(ch) == 0 && index > 0 => continue,
                Some((index, _)) => return index,
                None => return 0,
            }
        }
    }

    /// The offset one step right of `at`.
    fn after(&self, at: usize) -> usize {
        let mut chars = self.text[at..].char_indices().skip(1);
        loop {
            match chars.next() {
                Some((_, ch)) if width(ch) == 0 => continue,
                Some((index, _)) => return at + index,
                None => return self.text.len(),
            }
        }
    }

    fn line_start(&self, at: usize) -> usize {
        self.text[..at].rfind('\n').map_or(0, |index| index + 1)
    }

    fn line_end(&self, at: usize) -> usize {
        self.text[at..]
            .find('\n')
            .map_or(self.text.len(), |index| at + index)
    }

    /// The start of the word at or before `at`.
    fn word_start(&self, at: usize) -> usize {
        let mut seen_word = false;
        let mut start = at;
        for (index, ch) in self.text[..at].char_indices().rev() {
            if is_word(ch) {
                seen_word = true;
            } else if seen_word {
                break;
            }
            start = index;
        }
        start
    }

    /// The end of the word at or after `at`.
    fn word_end(&self, at: usize) -> usize {
        let mut seen_word = false;
        for (index, ch) in self.text[at..].char_indices() {
            if is_word(ch) {
                seen_word = true;
            } else if seen_word {
                return at + index;
            }
        }
        self.text.len()
    }

    pub fn left(&mut self) {
        self.cursor = self.before(self.cursor);
    }

    pub fn right(&mut self) {
        self.cursor = self.after(self.cursor);
    }

    /// To the start of the line the cursor is on.
    pub fn home(&mut self) {
        self.cursor = self.line_start(self.cursor);
    }

    /// To the end of the line the cursor is on.
    pub fn end(&mut self) {
        self.cursor = self.line_end(self.cursor);
    }

    pub fn word_left(&mut self) {
        self.cursor = self.word_start(self.cursor);
    }

    pub fn word_right(&mut self) {
        self.cursor = self.word_end(self.cursor);
    }

    /// Moves to the same column of the line above. False when the cursor is on the first line.
    pub fn up(&mut self) -> bool {
        let start = self.line_start(self.cursor);
        if start == 0 {
            return false;
        }
        let column = self.text[start..self.cursor].chars().count();
        let above = self.line_start(start - 1);
        self.cursor = self.text[above..start - 1]
            .char_indices()
            .nth(column)
            .map_or(start - 1, |(index, _)| above + index);
        true
    }

    /// Moves to the same column of the line below. False when the cursor is on the last line.
    pub fn down(&mut self) -> bool {
        let end = self.line_end(self.cursor);
        if end == self.text.len() {
            return false;
        }
        let column = self.text[self.line_start(self.cursor)..self.cursor]
            .chars()
            .count();
        let below = end + 1;
        let below_end = self.line_end(below);
        self.cursor = self.text[below..below_end]
            .char_indices()
            .nth(column)
            .map_or(below_end, |(index, _)| below + index);
        true
    }

    fn cut(&mut self, range: std::ops::Range<usize>) -> String {
        let cut = self.text[range.clone()].to_string();
        self.text.replace_range(range.clone(), "");
        self.cursor = range.start;
        cut
    }

    /// Deletes the character before the cursor. False when there is none.
    pub fn delete_back(&mut self) -> bool {
        let start = self.before(self.cursor);
        !self.cut(start..self.cursor).is_empty()
    }

    /// Deletes the character under the cursor. False when there is none.
    pub fn delete_forward(&mut self) -> bool {
        let end = self.after(self.cursor);
        !self.cut(self.cursor..end).is_empty()
    }

    /// Cuts from the cursor to the end of its line, or the line break when it is at the end.
    pub fn kill_to_end(&mut self) -> String {
        let end = self.line_end(self.cursor);
        let end = if end == self.cursor && end < self.text.len() {
            end + 1
        } else {
            end
        };
        self.cut(self.cursor..end)
    }

    /// Cuts from the start of the cursor's line to the cursor.
    pub fn kill_to_start(&mut self) -> String {
        let start = self.line_start(self.cursor);
        self.cut(start..self.cursor)
    }

    pub fn kill_word_back(&mut self) -> String {
        let start = self.word_start(self.cursor);
        self.cut(start..self.cursor)
    }

    pub fn kill_word_forward(&mut self) -> String {
        let end = self.word_end(self.cursor);
        self.cut(self.cursor..end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A buffer written with `|` where the cursor is.
    fn at(marked: &str) -> Buffer {
        let cursor = marked.find('|').expect("the cursor is marked with |");
        Buffer {
            text: marked.replace('|', ""),
            cursor,
        }
    }

    fn shown(buffer: &Buffer) -> String {
        let mut text = buffer.text.clone();
        text.insert(buffer.cursor, '|');
        text
    }

    fn after(marked: &str, edit: impl FnOnce(&mut Buffer)) -> String {
        let mut buffer = at(marked);
        edit(&mut buffer);
        shown(&buffer)
    }

    #[test]
    fn typing_and_deleting() {
        assert_eq!(after("ec|o", |buffer| buffer.insert("h")), "ech|o");
        assert_eq!(
            after("ech|o", |buffer| assert!(buffer.delete_back())),
            "ec|o"
        );
        assert_eq!(
            after("ech|o", |buffer| assert!(buffer.delete_forward())),
            "ech|"
        );
        assert_eq!(after("|x", |buffer| assert!(!buffer.delete_back())), "|x");
        assert_eq!(
            after("x|", |buffer| assert!(!buffer.delete_forward())),
            "x|"
        );
        assert_eq!(
            after("ls src/ma|", |buffer| buffer.replace(3..9, "src/main.rs ")),
            "ls src/main.rs |"
        );
    }

    #[test]
    fn a_step_never_lands_inside_a_character_or_between_it_and_its_marks() {
        // The second character is an e with a combining accent: two code points, one step.
        assert_eq!(after("ñe\u{0301}|日", Buffer::left), "ñ|e\u{0301}日");
        assert_eq!(after("ñ|e\u{0301}日", Buffer::right), "ñe\u{0301}|日");
        assert_eq!(
            after("ñe\u{0301}|日", |buffer| assert!(buffer.delete_back())),
            "ñ|日"
        );
        assert_eq!(after("ñe\u{0301}|日", Buffer::right), "ñe\u{0301}日|");
        assert_eq!(after("|ñ", Buffer::left), "|ñ");
    }

    #[test]
    fn moving_and_cutting_by_words() {
        assert_eq!(
            after("git commit -m| msg", Buffer::word_left),
            "git commit -|m msg"
        );
        assert_eq!(
            after("git commit |-m msg", Buffer::word_left),
            "git |commit -m msg"
        );
        assert_eq!(
            after("git| commit -m", Buffer::word_right),
            "git commit| -m"
        );
        assert_eq!(
            after("cat src/main.rs|", |buffer| assert_eq!(
                buffer.kill_word_back(),
                "rs"
            )),
            "cat src/main.|"
        );
        assert_eq!(
            after("cat |src/main.rs", |buffer| assert_eq!(
                buffer.kill_word_forward(),
                "src"
            )),
            "cat |/main.rs"
        );
    }

    #[test]
    fn lines_inside_the_text() {
        let text = "for f in *; do\n  echo $f|\ndone";
        assert_eq!(
            after(text, Buffer::home),
            "for f in *; do\n|  echo $f\ndone"
        );
        assert_eq!(
            after("for f in *; do\n  ec|ho $f\ndone", Buffer::end),
            "for f in *; do\n  echo $f|\ndone"
        );
        assert_eq!(
            after(text, |buffer| assert!(buffer.up())),
            "for f in |*; do\n  echo $f\ndone"
        );
        assert_eq!(
            after(text, |buffer| assert!(buffer.down())),
            "for f in *; do\n  echo $f\ndone|"
        );
        assert_eq!(
            after("on|e\ntwo", |buffer| assert!(!buffer.up())),
            "on|e\ntwo"
        );
        assert_eq!(
            after("one\ntw|o", |buffer| assert!(!buffer.down())),
            "one\ntw|o"
        );
        assert_eq!(
            after("ab|c\nd", |buffer| assert_eq!(buffer.kill_to_end(), "c")),
            "ab|\nd"
        );
        assert_eq!(
            after("ab|\nd", |buffer| assert_eq!(buffer.kill_to_end(), "\n")),
            "ab|d"
        );
        assert_eq!(
            after("ab\ncd|e", |buffer| assert_eq!(
                buffer.kill_to_start(),
                "cd"
            )),
            "ab\n|e"
        );
    }
}

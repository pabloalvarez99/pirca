//! Turns the bytes a terminal sends into keys.

/// One thing the person did at the keyboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    /// A character to insert.
    Char(char),
    Enter,
    /// Enter with Alt held: a line break inside the text.
    AltEnter,
    Tab,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    WordLeft,
    WordRight,
    /// A letter with Ctrl held, as the lowercase letter.
    Ctrl(char),
    /// A character with Alt held.
    Alt(char),
    AltBackspace,
    /// Text that was pasted. It arrives whole and is never run on arrival, whatever it holds.
    Paste(String),
    Escape,
    /// Something the editor has no use for.
    Unknown,
}

/// What the terminal wraps around pasted text when bracketed paste is on.
const PASTE_END: &[u8] = b"\x1b[201~";

#[derive(Debug, PartialEq, Eq)]
enum State {
    Ground,
    /// Inside a character of several bytes. `need` more are to come.
    Utf8 {
        need: usize,
    },
    /// After ESC.
    Escape,
    /// After ESC [. The bytes of the sequence so far are in `pending`.
    Csi,
    /// After ESC O.
    Ss3,
    Paste,
}

/// Assembles keys from bytes. Bytes can arrive split anywhere, so it keeps what it has seen.
#[derive(Debug)]
pub struct Decoder {
    state: State,
    pending: Vec<u8>,
}

impl Default for Decoder {
    fn default() -> Decoder {
        Decoder {
            state: State::Ground,
            pending: Vec::new(),
        }
    }
}

impl Decoder {
    /// True when the bytes so far could be the Escape key alone or the start of a longer
    /// sequence. Only time tells which, so the caller waits a moment and then calls `flush`.
    pub fn is_waiting(&self) -> bool {
        self.state == State::Escape
    }

    /// Says that nothing more is coming for now. A lone ESC becomes the Escape key.
    pub fn flush(&mut self, keys: &mut Vec<Key>) {
        if self.state == State::Escape {
            self.state = State::Ground;
            keys.push(Key::Escape);
        }
    }

    pub fn feed(&mut self, byte: u8, keys: &mut Vec<Key>) {
        match self.state {
            State::Ground => self.ground(byte, keys),
            State::Utf8 { need } => {
                if byte & 0xC0 != 0x80 {
                    // The character was cut short. Drop it and read this byte afresh.
                    self.pending.clear();
                    self.state = State::Ground;
                    keys.push(Key::Unknown);
                    return self.ground(byte, keys);
                }
                self.pending.push(byte);
                if need > 1 {
                    self.state = State::Utf8 { need: need - 1 };
                    return;
                }
                self.state = State::Ground;
                let decoded = std::str::from_utf8(&self.pending)
                    .ok()
                    .and_then(|text| text.chars().next());
                self.pending.clear();
                keys.push(decoded.map_or(Key::Unknown, Key::Char));
            }
            State::Escape => {
                self.state = State::Ground;
                keys.push(match byte {
                    b'[' => {
                        self.state = State::Csi;
                        return;
                    }
                    b'O' => {
                        self.state = State::Ss3;
                        return;
                    }
                    0x1b => {
                        self.state = State::Escape;
                        Key::Escape
                    }
                    b'\r' | b'\n' => Key::AltEnter,
                    0x7f | 0x08 => Key::AltBackspace,
                    0x20..=0x7e => Key::Alt(byte as char),
                    _ => Key::Unknown,
                });
            }
            State::Csi => {
                // Parameter and intermediate bytes go on until a final byte ends the sequence.
                if (0x20..=0x3f).contains(&byte) {
                    self.pending.push(byte);
                    return;
                }
                let parameters = std::mem::take(&mut self.pending);
                self.state = State::Ground;
                if byte == b'~' && parameters == b"200" {
                    self.state = State::Paste;
                    return;
                }
                keys.push(csi(&parameters, byte));
            }
            State::Ss3 => {
                self.state = State::Ground;
                keys.push(csi(b"", byte));
            }
            State::Paste => {
                self.pending.push(byte);
                if self.pending.ends_with(PASTE_END) {
                    self.pending.truncate(self.pending.len() - PASTE_END.len());
                    let text = String::from_utf8_lossy(&std::mem::take(&mut self.pending))
                        .replace("\r\n", "\n")
                        .replace('\r', "\n");
                    self.state = State::Ground;
                    keys.push(Key::Paste(text));
                }
            }
        }
    }

    fn ground(&mut self, byte: u8, keys: &mut Vec<Key>) {
        keys.push(match byte {
            b'\r' | b'\n' => Key::Enter,
            b'\t' => Key::Tab,
            0x7f | 0x08 => Key::Backspace,
            0x1b => {
                self.state = State::Escape;
                return;
            }
            0x01..=0x1a => Key::Ctrl((byte + 0x60) as char),
            0x00 | 0x1c..=0x1f => Key::Unknown,
            0x20..=0x7e => Key::Char(byte as char),
            0xc2..=0xf4 => {
                let need = if byte >= 0xf0 {
                    3
                } else if byte >= 0xe0 {
                    2
                } else {
                    1
                };
                self.pending.clear();
                self.pending.push(byte);
                self.state = State::Utf8 { need };
                return;
            }
            _ => Key::Unknown,
        });
    }
}

/// The key a control sequence stands for, from its parameters and its final byte.
fn csi(parameters: &[u8], last: u8) -> Key {
    let mut numbers = parameters.split(|byte| *byte == b';').map(|part| {
        std::str::from_utf8(part)
            .ok()
            .and_then(|text| text.parse::<u32>().ok())
            .unwrap_or(1)
    });
    let (first, modifier) = (numbers.next().unwrap_or(1), numbers.next().unwrap_or(1));
    // Modifier 3 is Alt, 5 is Ctrl, and terminals send one or the other to move by words.
    let by_word = matches!(modifier, 3 | 5 | 7);
    match last {
        b'A' => Key::Up,
        b'B' => Key::Down,
        b'C' if by_word => Key::WordRight,
        b'D' if by_word => Key::WordLeft,
        b'C' => Key::Right,
        b'D' => Key::Left,
        b'H' => Key::Home,
        b'F' => Key::End,
        b'~' => match first {
            1 | 7 => Key::Home,
            4 | 8 => Key::End,
            3 if by_word => Key::Alt('d'),
            3 => Key::Delete,
            _ => Key::Unknown,
        },
        _ => Key::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(bytes: &[u8]) -> Vec<Key> {
        let mut decoder = Decoder::default();
        let mut keys = Vec::new();
        for byte in bytes {
            decoder.feed(*byte, &mut keys);
        }
        decoder.flush(&mut keys);
        keys
    }

    #[test]
    fn plain_text_and_control_keys() {
        assert_eq!(keys(b"ls\r"), [Key::Char('l'), Key::Char('s'), Key::Enter]);
        assert_eq!(
            keys(b"\x01\x05\x0b\x7f\t"),
            [
                Key::Ctrl('a'),
                Key::Ctrl('e'),
                Key::Ctrl('k'),
                Key::Backspace,
                Key::Tab
            ]
        );
        assert_eq!(keys(b"\x03\x04"), [Key::Ctrl('c'), Key::Ctrl('d')]);
    }

    #[test]
    fn characters_of_several_bytes_arrive_whole() {
        assert_eq!(
            keys("ñ日🚀".as_bytes()),
            [Key::Char('ñ'), Key::Char('日'), Key::Char('🚀')]
        );
        // A character cut short is dropped, and what follows it is still read.
        assert_eq!(keys(b"\xe6\x97a"), [Key::Unknown, Key::Char('a')]);
        assert_eq!(keys(b"\xffa"), [Key::Unknown, Key::Char('a')]);
    }

    #[test]
    fn arrows_and_editing_keys_in_the_forms_terminals_send() {
        assert_eq!(
            keys(b"\x1b[A\x1b[B\x1b[C\x1b[D"),
            [Key::Up, Key::Down, Key::Right, Key::Left]
        );
        assert_eq!(keys(b"\x1bOA\x1bOH\x1bOF"), [Key::Up, Key::Home, Key::End]);
        assert_eq!(
            keys(b"\x1b[H\x1b[F\x1b[1~\x1b[4~\x1b[3~"),
            [Key::Home, Key::End, Key::Home, Key::End, Key::Delete]
        );
        assert_eq!(
            keys(b"\x1b[1;5C\x1b[1;5D\x1b[1;3C"),
            [Key::WordRight, Key::WordLeft, Key::WordRight]
        );
        assert_eq!(
            keys(b"\x1bb\x1bf\x1b\x7f\x1b\r"),
            [
                Key::Alt('b'),
                Key::Alt('f'),
                Key::AltBackspace,
                Key::AltEnter
            ]
        );
        assert_eq!(
            keys(b"\x1b[15~\x1b[Z"),
            [Key::Unknown, Key::Unknown],
            "a function key and a back tab are not used"
        );
    }

    #[test]
    fn a_lone_escape_is_a_key_once_nothing_follows() {
        let mut decoder = Decoder::default();
        let mut found = Vec::new();
        decoder.feed(0x1b, &mut found);
        assert!(found.is_empty() && decoder.is_waiting());
        decoder.flush(&mut found);
        assert_eq!(found, [Key::Escape]);
        assert!(!decoder.is_waiting());
    }

    #[test]
    fn pasted_text_is_one_key_whatever_it_holds() {
        let pasted = keys(b"a\x1b[200~rm -rf x\r\necho done\rlast\x1b[A\x03\x1b[201~b");
        assert_eq!(
            pasted,
            [
                Key::Char('a'),
                Key::Paste("rm -rf x\necho done\nlast\x1b[A\x03".into()),
                Key::Char('b')
            ]
        );
    }
}

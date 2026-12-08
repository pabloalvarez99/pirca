//! The little that `pirca shell` has to know about shell syntax.
//!
//! The line itself is run by a real shell inside the jail, and nothing here parses or judges
//! it. This module answers three smaller questions: is the text ready to run or does it go on,
//! which word is the cursor in, and how is a file name written so that the shell reads it back
//! as one word.

/// The name of the pirca command a line holds, and its arguments. Such a line starts with a
/// colon and a letter. A colon followed by anything else is the shell's own `:` command.
pub fn command(line: &str) -> Option<&str> {
    let rest = line.strip_prefix(':')?;
    rest.starts_with(|first: char| first.is_ascii_alphabetic())
        .then_some(rest)
}

/// True when a shell would run `text` as it stands: every quote is closed, every
/// here-document has its last line, and the text does not end in a backslash or in an
/// operator that needs something after it.
pub fn is_complete(text: &str) -> bool {
    if command(text.trim_start()).is_some() {
        return true;
    }
    let mut chars = text.chars().peekable();
    let mut quote = None;
    // The last two characters outside quotes and comments that are not blank.
    let mut last = [' ', ' '];
    let mut at_word_start = true;
    // Here-documents announced on the line being read: their end word, and whether leading
    // tabs are dropped.
    let mut awaited: Vec<(String, bool)> = Vec::new();
    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                }
                continue;
            }
            Some(_) => {
                match ch {
                    '"' => quote = None,
                    '\\' => {
                        chars.next();
                    }
                    _ => {}
                }
                continue;
            }
            None => {}
        }
        match ch {
            '\\' => match chars.next() {
                // A backslash at the very end, or before a line break that ends the text.
                None => return false,
                Some('\n') if chars.peek().is_none() => return false,
                Some(_) => last = [last[1], 'x'],
            },
            '\'' | '"' => {
                quote = Some(ch);
                last = [last[1], 'x'];
            }
            '#' if at_word_start => while chars.next_if(|next| *next != '\n').is_some() {},
            '<' if chars.peek() == Some(&'<') => {
                chars.next();
                if chars.next_if_eq(&'<').is_some() {
                    // Three of them start a here-string, which is one word.
                    last = [last[1], 'x'];
                    continue;
                }
                let strip_tabs = chars.next_if_eq(&'-').is_some();
                while chars
                    .next_if(|next| *next == ' ' || *next == '\t')
                    .is_some()
                {}
                let mut word = String::new();
                let mut word_quote = None;
                while let Some(next) = chars.peek().copied() {
                    match word_quote {
                        Some(open) if next == open => word_quote = None,
                        Some(_) => word.push(next),
                        None if next == '\'' || next == '"' => word_quote = Some(next),
                        None if next == '\\' => {}
                        None if next.is_whitespace() || ";&|<>()".contains(next) => break,
                        None => word.push(next),
                    }
                    chars.next();
                }
                if !word.is_empty() {
                    awaited.push((word, strip_tabs));
                }
                last = [last[1], 'x'];
            }
            '\n' => {
                // The lines that follow belong to the here-documents, up to each end word.
                for (word, strip_tabs) in awaited.drain(..) {
                    loop {
                        let mut line = String::new();
                        let mut ended = false;
                        for next in chars.by_ref() {
                            if next == '\n' {
                                ended = true;
                                break;
                            }
                            line.push(next);
                        }
                        let line = if strip_tabs {
                            line.trim_start_matches('\t')
                        } else {
                            line.as_str()
                        };
                        if line == word {
                            break;
                        }
                        if !ended {
                            return false;
                        }
                    }
                }
            }
            ch if ch.is_whitespace() => {}
            ch => last = [last[1], ch],
        }
        at_word_start = ch.is_whitespace() || ";&|()".contains(ch);
    }
    quote.is_none() && awaited.is_empty() && last[1] != '|' && last != ['&', '&']
}

/// Splits the arguments of a pirca command the way a shell splits words: blanks separate,
/// quotes group, and a backslash takes the next character as it is.
pub fn words(text: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        match ch {
            ch if ch.is_whitespace() => words.extend(word.take()),
            '\'' | '"' => {
                let word = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        None => return Err(format!("a {ch} is not closed")),
                        Some(next) if next == ch => break,
                        Some('\\') if ch == '"' => word.extend(chars.next()),
                        Some(next) => word.push(next),
                    }
                }
            }
            '\\' => word.get_or_insert_with(String::new).extend(chars.next()),
            ch => word.get_or_insert_with(String::new).push(ch),
        }
    }
    words.extend(word);
    Ok(words)
}

/// The word that ends at the cursor.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Word {
    /// Where it starts in the text, at its opening quote if it has one.
    pub start: usize,
    /// What the shell would read it as up to the cursor, with quotes and backslashes removed.
    pub value: String,
    /// Where its last path component starts in the text: after the last slash, or where the
    /// word's own text starts. Completion replaces the text from here to the cursor and
    /// leaves what is before it exactly as it was typed.
    pub tail: usize,
    /// The quote that is open at `tail`.
    pub tail_quote: Option<char>,
    /// True when the word is where the name of a command goes.
    pub names_a_command: bool,
    /// The name of the command the word is an argument of. Empty when it is the name itself.
    pub command: String,
    /// True when the word started with a tilde outside quotes, which stands for the home.
    pub tilde: bool,
}

/// Words after which the name of a command follows, not an argument.
const BEFORE_A_COMMAND: &[&str] = &[
    "sudo", "exec", "time", "then", "do", "else", "elif", "if", "while", "until", "!", "{",
    "command", "builtin", "nohup", "xargs", "env",
];

pub fn word_at(text: &str, cursor: usize) -> Word {
    let mut word = Word {
        names_a_command: true,
        ..Word::default()
    };
    // The quote that is open, and whether a word is being read.
    let mut quote = None;
    let mut in_word = false;
    // Whether the next word is the name of a command, and the name of the one being read.
    let mut first = true;
    let mut command = String::new();
    let mut chars = text[..cursor].char_indices();
    while let Some((index, ch)) = chars.next() {
        let after = index + ch.len_utf8();
        if !in_word && quote.is_none() && !ch.is_whitespace() && !";|&(\n".contains(ch) {
            word = Word {
                start: index,
                tail: index,
                names_a_command: first,
                command: if first {
                    String::new()
                } else {
                    command.clone()
                },
                tilde: ch == '~',
                ..Word::default()
            };
            in_word = true;
        }
        // A character that is part of the word's value, whatever made it so.
        let take = |word: &mut Word, ch: char, after: usize, quote: Option<char>| {
            word.value.push(ch);
            if ch == '/' {
                (word.tail, word.tail_quote) = (after, quote);
            }
        };
        match quote {
            Some(open) if ch == open => quote = None,
            Some('"') if ch == '\\' => {
                if let Some((at, next)) = chars.next() {
                    take(&mut word, next, at + next.len_utf8(), quote);
                }
            }
            Some(_) => take(&mut word, ch, after, quote),
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    // A quote opened where the last component starts is how that component
                    // is being written, so what replaces it is written the same way.
                    if word.tail == index {
                        (word.tail, word.tail_quote) = (after, quote);
                    }
                }
                '\\' => {
                    if let Some((at, next)) = chars.next() {
                        take(&mut word, next, at + next.len_utf8(), quote);
                    }
                }
                ';' | '|' | '&' | '(' | '\n' => {
                    first = true;
                    in_word = false;
                }
                ch if ch.is_whitespace() => {
                    // A word has ended. What follows it is an argument, unless the word was
                    // an assignment or something that takes a command after it.
                    if in_word && word.names_a_command {
                        first = word.value.contains('=')
                            || BEFORE_A_COMMAND.contains(&word.value.as_str());
                        if !first {
                            command = word.value.clone();
                        }
                    }
                    in_word = false;
                }
                ch => take(&mut word, ch, after, quote),
            },
        }
    }
    if !in_word && quote.is_none() {
        word = Word {
            start: cursor,
            tail: cursor,
            names_a_command: first,
            command: if first { String::new() } else { command },
            ..Word::default()
        };
    }
    word
}

/// Writes `value` as it has to be typed for a shell to read it back as the same text, inside
/// the given quote or outside any.
pub fn escaped(value: &str, quote: Option<char>) -> String {
    let special = match quote {
        Some('\'') => return value.replace('\'', "'\\''"),
        Some(_) => "\"\\$`",
        None => " \t\n\\'\"$`&|;<>()*?[]#!{}~",
    };
    let mut out = String::new();
    for ch in value.chars() {
        if special.contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_ready_when_nothing_is_left_open() {
        for ready in [
            "",
            "ls",
            "echo 'a b' \"c d\"",
            "echo it\\'s",
            "a | b",
            "a && b || c",
            "sleep 1 &",
            "echo x # it's a comment",
            "echo \"$(echo \"nested\")\"",
            "cat <<< 'here string'",
            ":undo 2",
            ":diff 'x",
        ] {
            assert!(is_complete(ready), "{ready:?} is ready to run");
        }
        for open in [
            "echo 'a",
            "echo \"a",
            "echo a \\",
            "a |",
            "a &&",
            "a ||",
            "echo \"it's",
            "echo 'x' \"y",
            "echo a \\\n",
        ] {
            assert!(!is_complete(open), "{open:?} goes on");
        }
        // Text may go on after a line break and still be complete.
        assert!(is_complete("echo a \\\nb"));
        assert!(is_complete("for f in *; do\n  echo $f\ndone"));
    }

    #[test]
    fn a_here_document_is_open_until_its_end_word() {
        assert!(!is_complete("cat <<EOF"));
        assert!(!is_complete("cat <<EOF\none\ntwo"));
        assert!(!is_complete("cat <<EOF\none\nEOF2\n"));
        assert!(is_complete("cat <<EOF\none\nEOF"));
        assert!(is_complete("cat <<EOF\none\nEOF\n"));
        assert!(is_complete(
            "cat > f <<'END' && echo ok\nit's \"raw\" | text\nEND"
        ));
        assert!(!is_complete("cat <<-EOF\n\tone\n  EOF"));
        assert!(is_complete("cat <<-EOF\n\tone\n\tEOF"));
        // Two on one line end in the order they were announced.
        assert!(!is_complete("cat <<A <<B\na\nA\nb"));
        assert!(is_complete("cat <<A <<B\na\nA\nb\nB"));
        // What looks like an open quote inside the document is its text.
        assert!(is_complete("cat <<EOF\nit's\nEOF"));
    }

    #[test]
    fn a_colon_and_a_letter_is_a_pirca_command() {
        assert_eq!(command(":undo 2"), Some("undo 2"));
        assert_eq!(command(": ${X:=1}"), None, "the shell's own colon command");
        assert_eq!(command(":"), None);
        assert_eq!(command("ls"), None);
    }

    #[test]
    fn the_arguments_of_a_command_split_like_shell_words() {
        assert_eq!(
            words("diff --step 3  'my file.txt' a\\ b \"c \\\" d\"").unwrap(),
            ["diff", "--step", "3", "my file.txt", "a b", "c \" d"]
        );
        assert_eq!(words("fork ''").unwrap(), ["fork", ""]);
        assert_eq!(words("  ").unwrap(), Vec::<String>::new());
        assert_eq!(words("diff 'open").unwrap_err(), "a ' is not closed");
    }

    #[test]
    fn the_word_at_the_cursor_and_where_it_stands() {
        // The text up to `|` is what was typed. `^` marks where the last component starts.
        let at = |marked: &str| {
            let text = marked.replace('^', "");
            let word = word_at(&text, text.len());
            assert_eq!(
                word.tail,
                marked.find('^').expect("the tail is marked"),
                "the tail of {text:?}"
            );
            word
        };
        let word = at("^gi");
        assert_eq!(
            (
                word.start,
                word.value.as_str(),
                word.names_a_command,
                word.command.as_str()
            ),
            (0, "gi", true, "")
        );
        let word = at("git ^sta");
        assert_eq!(
            (
                word.start,
                word.value.as_str(),
                word.names_a_command,
                word.command.as_str()
            ),
            (4, "sta", false, "git")
        );
        let word = at("git ^");
        assert_eq!(
            (
                word.start,
                word.value.as_str(),
                word.names_a_command,
                word.command.as_str()
            ),
            (4, "", false, "git")
        );
        let word = at("cat src/^ma");
        assert_eq!(
            (word.start, word.value.as_str(), word.tail_quote),
            (4, "src/ma", None)
        );
        let word = at("cat ^my\\ fi");
        assert_eq!((word.value.as_str(), word.tail_quote), ("my fi", None));
        let word = at("cat \"^my fi");
        assert_eq!(
            (word.start, word.value.as_str(), word.tail_quote),
            (4, "my fi", Some('"'))
        );
        let word = at("cat '^it");
        assert_eq!((word.value.as_str(), word.tail_quote), ("it", Some('\'')));
        let word = at("cat \"my dir/^fi");
        assert_eq!(
            (word.value.as_str(), word.tail_quote),
            ("my dir/fi", Some('"'))
        );
        let word = at("cat my\\ dir/\"^fi le");
        assert_eq!(
            (word.value.as_str(), word.tail_quote),
            ("my dir/fi le", Some('"'))
        );
        let word = at("cat \"my dir\"/^fi");
        assert_eq!((word.value.as_str(), word.tail_quote), ("my dir/fi", None));
        let word = at("cd \"a b\" ^c");
        assert_eq!((word.value.as_str(), word.command.as_str()), ("c", "cd"));
        let word = at("ls ~/^pro");
        assert_eq!((word.value.as_str(), word.tilde), ("~/pro", true));
        assert!(!at("ls \"~/^pro").tilde, "a tilde inside quotes is a tilde");
        for text in [
            "make && ca",
            "a | ca",
            "a; ca",
            "(ca",
            "X=1 ca",
            "sudo ca",
            "if true; then ca",
            "a\nca",
            "while ca",
        ] {
            assert!(
                word_at(text, text.len()).names_a_command,
                "{text:?} ends in the name of a command"
            );
        }
        let word = word_at("X=1 make -j ta", 14);
        assert_eq!(
            (word.names_a_command, word.command.as_str()),
            (false, "make")
        );
        // The cursor decides, not the end of the text.
        assert_eq!(word_at("cat src/ma other", 10).value, "src/ma");
    }

    #[test]
    fn a_name_is_written_so_that_the_shell_reads_it_back() {
        assert_eq!(escaped("plain-name_1.txt", None), "plain-name_1.txt");
        assert_eq!(escaped("my file (1).txt", None), "my\\ file\\ \\(1\\).txt");
        assert_eq!(escaped("it's", Some('\'')), "it'\\''s");
        assert_eq!(
            escaped("cost $5 \"now\"", Some('"')),
            "cost \\$5 \\\"now\\\""
        );
        // What `escaped` writes, `words` reads back.
        for name in [
            "a b",
            "it's",
            "x\"y",
            "$HOME",
            "a\\b",
            "ñu (1)",
            "tab\there",
        ] {
            assert_eq!(
                words(&escaped(name, None)).unwrap(),
                [name],
                "{name:?} outside quotes"
            );
            for quote in ['\'', '"'] {
                assert_eq!(
                    words(&format!("{quote}{}{quote}", escaped(name, Some(quote)))).unwrap(),
                    [name],
                    "{name:?} inside {quote}"
                );
            }
        }
    }
}

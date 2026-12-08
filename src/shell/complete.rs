//! What Tab offers.
//!
//! A line runs inside the jail, so the names offered are the jail's: files as the transaction
//! has them now, commands on the jail's search path, variables the line will start with.
//!
//! Completion replaces only the last component of the word under the cursor. What was typed
//! before it stays exactly as typed, so a `$HOME/` or a `~/` at the start of the word keeps
//! meaning what it meant.

use super::inside::Listed;
use super::syntax::{self, Word};
use crate::edit::{Candidate, Completion};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Where a line is being typed. Everything completion can offer comes from here.
pub struct Scene<'a> {
    /// The directory the line will run in.
    pub cwd: &'a Path,
    /// The exported variables the line will start with.
    pub env: &'a [(String, String)],
    pub heads: &'a [String],
    /// The pirca commands that can follow a colon, each with its options.
    pub commands: &'a [(&'a str, &'a [&'a str])],
    /// Lists a directory of the jail.
    pub list: &'a dyn Fn(&Path) -> Vec<Listed>,
}

/// Words a shell runs that are not files on the search path.
const BUILTINS: &[&str] = &[
    "alias", "bg", "break", "cd", "command", "continue", "declare", "do", "done", "echo", "elif",
    "else", "esac", "eval", "exec", "exit", "export", "false", "fi", "for", "function", "if",
    "local", "printf", "pwd", "read", "return", "set", "shift", "source", "test", "then", "time",
    "trap", "true", "type", "umask", "unset", "until", "wait", "while",
];

/// Commands whose arguments are directories.
const TAKES_DIRECTORIES: &[&str] = &["cd", "pushd", "rmdir"];

fn is_name(text: &str) -> bool {
    text.chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

impl Scene<'_> {
    fn variable(&self, name: &str) -> Option<&str> {
        self.env
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, value)| value.as_str())
    }

    /// The directory of the jail that the typed start of a path names. `typed` ends in a
    /// slash or is empty. A tilde or a variable at its start stands for what the shell would
    /// put there.
    fn directory(&self, typed: &str, tilde: bool) -> PathBuf {
        let (first, rest) = typed
            .split_once('/')
            .map_or((typed, ""), |(first, rest)| (first, rest));
        let start = match first
            .strip_prefix('$')
            .map(|name| name.trim_start_matches('{').trim_end_matches('}'))
        {
            _ if tilde && first == "~" => self.variable("HOME").map(PathBuf::from),
            Some(name) if !name.is_empty() => self.variable(name).map(PathBuf::from),
            _ => None,
        };
        match start {
            Some(start) => start.join(rest),
            None => self.cwd.join(typed),
        }
    }

    fn names(&self, word: &Word, text: &str, cursor: usize) -> Vec<Candidate> {
        let typed = &text[word.tail..cursor];
        let (before, last) = word
            .value
            .rsplit_once('/')
            .map_or(("", word.value.as_str()), |(before, last)| (before, last));
        let has_directory = word.value.contains('/');

        // A variable, as long as the shell would expand it where it stands.
        if let Some(name) = typed
            .strip_prefix('$')
            .filter(|name| is_name(name) && word.tail_quote != Some('\''))
        {
            let mut names: Vec<&str> = self
                .env
                .iter()
                .map(|(known, _)| known.as_str())
                .filter(|known| known.starts_with(name))
                .collect();
            names.sort_unstable();
            return names
                .into_iter()
                .map(|known| Candidate {
                    text: format!("${known}"),
                    label: format!("${known}"),
                    finished: false,
                })
                .collect();
        }
        if word.tilde && !has_directory {
            return if word.value == "~" {
                vec![Candidate {
                    text: "~/".into(),
                    label: "~/".into(),
                    finished: false,
                }]
            } else {
                Vec::new()
            };
        }

        let mut found: BTreeMap<String, Listed> = BTreeMap::new();
        if word.names_a_command && !has_directory {
            // An empty word would list every command there is, which helps nobody.
            if last.is_empty() {
                return Vec::new();
            }
            for dir in self
                .variable("PATH")
                .unwrap_or("")
                .split(':')
                .filter(|dir| dir.starts_with('/'))
            {
                for listed in (self.list)(Path::new(dir))
                    .into_iter()
                    .filter(|listed| listed.runnable)
                {
                    found.entry(listed.name.clone()).or_insert(listed);
                }
            }
            for name in BUILTINS {
                found.entry(name.to_string()).or_insert(Listed {
                    name: name.to_string(),
                    is_dir: false,
                    runnable: true,
                });
            }
        } else {
            let directory = self.directory(
                if has_directory {
                    &word.value[..before.len() + 1]
                } else {
                    ""
                },
                word.tilde,
            );
            let only_directories = TAKES_DIRECTORIES.contains(&word.command.as_str());
            for listed in (self.list)(&directory) {
                // The name of a command with a path in it is something that can be run.
                let fits = listed.is_dir
                    || if word.names_a_command {
                        listed.runnable
                    } else {
                        !only_directories
                    };
                if fits {
                    found.insert(listed.name.clone(), listed);
                }
            }
        }
        found
            .into_values()
            // Names that start with a dot are offered once a dot has been typed.
            .filter(|listed| {
                listed.name.starts_with(last)
                    && (last.starts_with('.') || !listed.name.starts_with('.'))
            })
            .map(|listed| {
                let mut text = syntax::escaped(&listed.name, word.tail_quote);
                let mut label = listed.name.clone();
                if listed.is_dir {
                    text.push('/');
                    label.push('/');
                } else if let Some(quote) = word.tail_quote {
                    text.push(quote);
                }
                Candidate {
                    text,
                    label,
                    finished: !listed.is_dir,
                }
            })
            .collect()
    }

    /// What can stand at the cursor of a line that starts with a colon. `None` when it is a
    /// place for a path, which is completed as in any other line.
    fn in_a_command(&self, text: &str, cursor: usize) -> Option<Completion> {
        let colon = text.find(':')?;
        let typed = &text[colon + 1..cursor];
        let start = typed
            .rfind(char::is_whitespace)
            .map_or(colon + 1, |index| colon + 1 + index + 1);
        let last = &text[start..cursor];
        let mut before = typed[..start - colon - 1].split_whitespace();
        let offer = |names: &mut dyn Iterator<Item = &str>| {
            let candidates = names
                .filter(|name| name.starts_with(last))
                .map(|name| Candidate {
                    text: name.to_string(),
                    label: name.to_string(),
                    finished: true,
                })
                .collect();
            Some(Completion {
                range: start..cursor,
                candidates,
            })
        };
        let Some(verb) = before.next() else {
            return offer(&mut self.commands.iter().map(|(name, _)| *name));
        };
        let previous = before.last().unwrap_or(verb);
        if previous == "--head" || (previous == verb && ["head", "drop"].contains(&verb)) {
            return offer(&mut self.heads.iter().map(String::as_str));
        }
        if last.starts_with('-') {
            let options = self
                .commands
                .iter()
                .find(|(name, _)| *name == verb)
                .map_or(&[][..], |(_, options)| options);
            return offer(&mut options.iter().copied());
        }
        None
    }
}

pub fn complete(scene: &Scene, text: &str, cursor: usize) -> Completion {
    // A colon alone is the shell's own command, until Tab asks what could follow it.
    let line = text.trim_start();
    if line == ":" || syntax::command(line).is_some() {
        if let Some(completion) = scene.in_a_command(text, cursor) {
            return completion;
        }
    }
    let word = syntax::word_at(text, cursor);
    Completion {
        range: word.tail..cursor,
        candidates: scene.names(&word, text, cursor),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILES: &[(&str, &[&str])] = &[
        (
            "/work",
            &[
                "src/",
                "scripts/",
                "setup.py",
                "my notes.txt",
                "it's.md",
                "run.sh*",
                ".env",
                ".git/",
                "Makefile",
                "cost $5.txt",
            ],
        ),
        ("/work/src", &["main.rs", "math.rs", "ui/"]),
        ("/work/my dir", &["a b.txt"]),
        ("/home/me", &["projects/", ".profile"]),
        ("/usr/bin", &["cargo*", "cat*", "git*", "README"]),
        ("/opt/tools", &["cargo-fmt*", "gizmo*"]),
        ("/", &["usr/", "home/", "work/"]),
    ];

    fn list(dir: &Path) -> Vec<Listed> {
        let entries = FILES
            .iter()
            .find(|(known, _)| Path::new(known) == dir)
            .map_or(&[][..], |(_, entries)| entries);
        entries
            .iter()
            .map(|entry| Listed {
                name: entry.trim_end_matches(['/', '*']).to_string(),
                is_dir: entry.ends_with('/'),
                runnable: entry.ends_with('*'),
            })
            .collect()
    }

    /// Completes at the `|` in `marked` and returns the text each candidate would leave,
    /// with the `|` where the cursor would be.
    fn offers(marked: &str) -> Vec<String> {
        let env = [
            ("HOME".to_string(), "/home/me".to_string()),
            ("HOSTTYPE".to_string(), "x".to_string()),
            (
                "PATH".to_string(),
                "/usr/bin:/opt/tools:relative".to_string(),
            ),
        ];
        let heads = ["main".to_string(), "try".to_string()];
        let scene = Scene {
            cwd: Path::new("/work"),
            env: &env,
            heads: &heads,
            commands: &[
                ("diff", &["--step", "--summary", "--head"]),
                ("drop", &[]),
                ("head", &[]),
                ("undo", &["--head"]),
            ],
            list: &list,
        };
        let cursor = marked.find('|').expect("the cursor is marked");
        let text = marked.replace('|', "");
        let completion = complete(&scene, &text, cursor);
        completion
            .candidates
            .iter()
            .map(|candidate| {
                format!(
                    "{}{}{}|{}",
                    &text[..completion.range.start],
                    candidate.text,
                    if candidate.finished { " " } else { "" },
                    &text[completion.range.end..]
                )
            })
            .collect()
    }

    #[test]
    fn file_names_of_the_jail() {
        assert_eq!(
            offers("cat s|"),
            ["cat scripts/|", "cat setup.py |", "cat src/|"]
        );
        assert_eq!(
            offers("cat src/ma|"),
            ["cat src/main.rs |", "cat src/math.rs |"]
        );
        assert_eq!(offers("cat ./src/u|"), ["cat ./src/ui/|"]);
        assert_eq!(offers("cat /us|"), ["cat /usr/|"]);
        assert_eq!(offers("cat nothing|"), Vec::<String>::new());
        assert_eq!(offers("cat se| rest"), ["cat setup.py | rest"]);
        // Names that start with a dot wait for the dot.
        assert_eq!(offers("ls M|"), ["ls Makefile |"]);
        assert_eq!(offers("ls .|"), ["ls .env |", "ls .git/|"]);
        assert!(!offers("ls |").iter().any(|offer| offer.contains(".env")));
    }

    #[test]
    fn names_are_written_the_way_the_word_was_being_written() {
        assert_eq!(offers("cat my|"), ["cat my\\ notes.txt |"]);
        assert_eq!(offers("cat \"my|"), ["cat \"my notes.txt\" |"]);
        assert_eq!(offers("cat 'my|"), ["cat 'my notes.txt' |"]);
        assert_eq!(offers("cat it|"), ["cat it\\'s.md |"]);
        assert_eq!(offers("cat 'it|"), ["cat 'it'\\''s.md' |"]);
        assert_eq!(offers("cat \"cost|"), ["cat \"cost \\$5.txt\" |"]);
        assert_eq!(offers("cat cost|"), ["cat cost\\ \\$5.txt |"]);
        // What stands before the last component is left as it was typed.
        assert_eq!(offers("cat my\\ dir/|"), ["cat my\\ dir/a\\ b.txt |"]);
        assert_eq!(offers("cat \"my dir/a|"), ["cat \"my dir/a b.txt\" |"]);
        assert_eq!(offers("cat \"my dir\"/a|"), ["cat \"my dir\"/a\\ b.txt |"]);
        // A directory leaves the quote open, because the path goes on.
        assert_eq!(offers("cat \"sr|"), ["cat \"src/|"]);
    }

    #[test]
    fn the_home_and_variables_stand_for_what_the_shell_puts_there() {
        assert_eq!(offers("ls ~/pro|"), ["ls ~/projects/|"]);
        assert_eq!(offers("ls ~|"), ["ls ~/|"]);
        assert_eq!(offers("ls $HOME/pro|"), ["ls $HOME/projects/|"]);
        assert_eq!(offers("ls \"$HOME/pro|"), ["ls \"$HOME/projects/|"]);
        assert_eq!(offers("ls ${HOME}/pro|"), ["ls ${HOME}/projects/|"]);
        assert_eq!(offers("echo $HO|"), ["echo $HOME|", "echo $HOSTTYPE|"]);
        assert_eq!(offers("echo \"$PA|"), ["echo \"$PATH|"]);
        assert_eq!(offers("echo src/$HOM|"), ["echo src/$HOME|"]);
        assert_eq!(
            offers("echo '$HO|"),
            Vec::<String>::new(),
            "single quotes keep the dollar a dollar"
        );
    }

    #[test]
    fn the_first_word_is_a_command() {
        assert_eq!(offers("ca|"), ["cargo |", "cargo-fmt |", "cat |"]);
        assert_eq!(offers("make && gi|"), ["make && git |", "make && gizmo |"]);
        assert_eq!(offers("ex|"), ["exec |", "exit |", "export |"]);
        assert_eq!(
            offers("READ|"),
            Vec::<String>::new(),
            "a file that cannot be run is not a command"
        );
        assert_eq!(offers("|"), Vec::<String>::new());
        // With a path in it, the name is a file that can be run, or a directory on the way.
        assert_eq!(offers("./|"), ["./run.sh |", "./scripts/|", "./src/|"]);
        assert_eq!(
            offers("/usr/bin/c|"),
            ["/usr/bin/cargo |", "/usr/bin/cat |"]
        );
    }

    #[test]
    fn a_command_that_takes_directories_is_offered_directories() {
        assert_eq!(offers("cd s|"), ["cd scripts/|", "cd src/|"]);
        assert_eq!(offers("cd src/|"), ["cd src/ui/|"]);
    }

    #[test]
    fn after_a_colon_come_pirca_commands_and_what_they_take() {
        assert_eq!(offers(":d|"), [":diff |", ":drop |"]);
        assert_eq!(offers(":|"), [":diff |", ":drop |", ":head |", ":undo |"]);
        assert_eq!(offers(":head |"), [":head main |", ":head try |"]);
        assert_eq!(offers(":drop t|"), [":drop try |"]);
        assert_eq!(offers(":undo --head m|"), [":undo --head main |"]);
        assert_eq!(
            offers(":diff --s|"),
            [":diff --step |", ":diff --summary |"]
        );
        assert_eq!(
            offers(":diff src/ma|"),
            [":diff src/main.rs |", ":diff src/math.rs |"]
        );
    }
}

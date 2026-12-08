//! The lines typed before, kept between sessions.
//!
//! The file holds one JSON string per line, oldest first, so that a line of several lines is
//! still one entry.

use crate::json::Json;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

/// How many entries are kept. The file is cut back to this when it holds twice as many.
const KEEP: usize = 5000;

pub struct History {
    entries: Vec<String>,
    file: Option<PathBuf>,
    /// The entry being shown while the person walks back through them. `entries.len()` stands
    /// for the line they were typing, which is kept in `draft`.
    at: usize,
    draft: String,
}

impl History {
    /// A history that is not kept anywhere.
    #[cfg(test)]
    pub fn in_memory() -> History {
        History {
            entries: Vec::new(),
            file: None,
            at: 0,
            draft: String::new(),
        }
    }

    /// Reads the history kept in `file`. A file that is missing or damaged gives what can be
    /// read of it: losing history must never stop a shell from starting.
    pub fn load(file: PathBuf) -> History {
        let text = fs::read_to_string(&file).unwrap_or_default();
        let mut entries: Vec<String> = text
            .lines()
            .filter_map(|line| Json::parse(line).ok()?.as_str().map(str::to_string))
            .collect();
        if entries.len() > 2 * KEEP {
            entries.drain(..entries.len() - KEEP);
            let kept: String = entries
                .iter()
                .map(|entry| format!("{}\n", Json::from(entry.as_str())))
                .collect();
            let temp = file.with_extension("tmp");
            if fs::write(&temp, kept).is_ok() {
                let _ = fs::rename(&temp, &file);
            }
        }
        let at = entries.len();
        History {
            entries,
            file: Some(file),
            at,
            draft: String::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Records a line that was run. Blank lines, lines that start with a space, and a repeat
    /// of the last line are left out, as in other shells.
    pub fn add(&mut self, line: &str) {
        self.rewind();
        if line.trim().is_empty()
            || line.starts_with(' ')
            || self.entries.last().is_some_and(|last| last == line)
        {
            return;
        }
        self.entries.push(line.to_string());
        self.at = self.entries.len();
        if let Some(file) = &self.file {
            // One write of one line, so that two shells appending at once do not mix entries.
            // The file is private: command lines can hold secrets.
            if let Ok(mut file) = OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(file)
            {
                let _ = file.write_all(format!("{}\n", Json::from(line)).as_bytes());
            }
        }
    }

    /// Goes back to the line being typed. Called when a new line starts.
    pub fn rewind(&mut self) {
        self.at = self.entries.len();
        self.draft.clear();
    }

    /// The entry before the one shown. `current` is what the person has typed, which is kept
    /// so that `newer` can bring it back.
    pub fn older(&mut self, current: &str) -> Option<&str> {
        if self.at == 0 {
            return None;
        }
        if self.at == self.entries.len() {
            self.draft = current.to_string();
        }
        self.at -= 1;
        Some(&self.entries[self.at])
    }

    /// The entry after the one shown, and in the end the line that was being typed.
    pub fn newer(&mut self) -> Option<&str> {
        if self.at >= self.entries.len() {
            return None;
        }
        self.at += 1;
        Some(
            self.entries
                .get(self.at)
                .map_or(self.draft.as_str(), String::as_str),
        )
    }

    /// The newest entry older than index `before` that contains `query`.
    pub fn find(&self, query: &str, before: usize) -> Option<(usize, &str)> {
        self.entries[..before.min(self.entries.len())]
            .iter()
            .enumerate()
            .rev()
            .find(|(_, entry)| entry.contains(query))
            .map(|(index, entry)| (index, entry.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn walking_back_and_forth_keeps_the_line_being_typed() {
        let mut history = History::in_memory();
        for line in ["ls", "make", "make test"] {
            history.add(line);
        }
        assert_eq!(history.older("git st"), Some("make test"));
        assert_eq!(history.older("ignored"), Some("make"));
        assert_eq!(history.older(""), Some("ls"));
        assert_eq!(history.older(""), None);
        assert_eq!(history.newer(), Some("make"));
        assert_eq!(history.newer(), Some("make test"));
        assert_eq!(history.newer(), Some("git st"), "the draft comes back");
        assert_eq!(history.newer(), None);
    }

    #[test]
    fn blank_lines_repeats_and_lines_that_start_with_a_space_are_not_kept() {
        let mut history = History::in_memory();
        for line in ["ls", "ls", "  ", "", " export TOKEN=secret", "pwd", "ls"] {
            history.add(line);
        }
        assert_eq!(history.entries, ["ls", "pwd", "ls"]);
    }

    #[test]
    fn a_search_finds_the_newest_match_and_then_older_ones() {
        let mut history = History::in_memory();
        for line in ["cargo build", "git status", "cargo test", "ls"] {
            history.add(line);
        }
        assert_eq!(
            history.find("cargo", history.len()),
            Some((2, "cargo test"))
        );
        assert_eq!(history.find("cargo", 2), Some((0, "cargo build")));
        assert_eq!(history.find("cargo", 0), None);
        assert_eq!(history.find("nothing", history.len()), None);
    }

    #[test]
    fn the_file_keeps_lines_of_several_lines_and_survives_damage() {
        let dir = TempDir::new("history");
        let file = dir.path().join("history");
        let mut history = History::load(file.clone());
        history.add("echo one");
        history.add("for f in *; do\n  echo \"$f\"\ndone");
        history.add("echo 'ñ ☃'");
        let mut damaged = fs::read_to_string(&file).unwrap();
        damaged.push_str("not json at all\n\"cut short");
        fs::write(&file, damaged).unwrap();

        let mut again = History::load(file);
        assert_eq!(
            again.entries,
            [
                "echo one",
                "for f in *; do\n  echo \"$f\"\ndone",
                "echo 'ñ ☃'"
            ]
        );
        assert_eq!(again.older(""), Some("echo 'ñ ☃'"));
    }

    #[test]
    fn a_file_that_grew_long_is_cut_back_to_its_newest_entries() {
        let dir = TempDir::new("history");
        let file = dir.path().join("history");
        let lines: String = (0..2 * KEEP + 10)
            .map(|number| format!("\"echo {number}\"\n"))
            .collect();
        fs::write(&file, lines).unwrap();
        let history = History::load(file.clone());
        assert_eq!(history.len(), KEEP);
        assert_eq!(history.entries[0], "echo 5010");
        assert_eq!(fs::read_to_string(&file).unwrap().lines().count(), KEEP);
    }
}

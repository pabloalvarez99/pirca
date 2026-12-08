//! Keeping what a command printed.
//!
//! The output of a captured step goes to two files in the workspace, as it arrives. A caller
//! that wants it back asks for a bounded piece: an agent's context is small, and a build log
//! is not.

use crate::error::{Context, Result};
use crate::jail::Sink;
use crate::show;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The most bytes of one stream that are stored. A command can print without end, and what
/// lies past this point is counted and dropped.
const STORE_LIMIT: u64 = 64 << 20;

/// Which of the two output streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Stdout,
    Stderr,
}

impl Channel {
    pub fn name(self) -> &'static str {
        match self {
            Channel::Stdout => "stdout",
            Channel::Stderr => "stderr",
        }
    }
}

/// Where the output of step output `id` is kept.
pub fn path(out_dir: &Path, id: &str, channel: Channel) -> PathBuf {
    out_dir.join(format!("{id}.{}", channel.name()))
}

struct Writer {
    file: File,
    stored: u64,
    total: u64,
}

impl Writer {
    fn take(&mut self, bytes: &[u8]) {
        self.total += bytes.len() as u64;
        let room = STORE_LIMIT.saturating_sub(self.stored).min(bytes.len() as u64) as usize;
        // A full disk ends the storing, not the command.
        if room > 0 && self.file.write_all(&bytes[..room]).is_ok() {
            self.stored += room as u64;
        }
    }
}

/// Receives a command's output, stores it, and optionally passes it on to pirca's own output.
pub struct Recorder {
    out_dir: PathBuf,
    id: String,
    stdout: Writer,
    stderr: Writer,
    echo: bool,
    /// Set when passing the output on failed, which means nobody reads it any more.
    gone: bool,
}

impl Recorder {
    pub fn create(out_dir: &Path, id: &str, echo: bool) -> Result<Recorder> {
        fs::create_dir_all(out_dir).context(|| format!("creating {}", out_dir.display()))?;
        let open = |channel| {
            let path = path(out_dir, id, channel);
            File::create(&path).map(|file| Writer { file, stored: 0, total: 0 }).context(|| format!("creating {}", path.display()))
        };
        Ok(Recorder { out_dir: out_dir.to_path_buf(), id: id.to_string(), stdout: open(Channel::Stdout)?, stderr: open(Channel::Stderr)?, echo, gone: false })
    }

    /// Forgets the output of a command that never ran.
    pub fn abandon(self) {
        for channel in [Channel::Stdout, Channel::Stderr] {
            let _ = fs::remove_file(path(&self.out_dir, &self.id, channel));
        }
    }

    pub fn finish(self) -> Captured {
        let stream = |writer: &Writer, channel| Stream { path: path(&self.out_dir, &self.id, channel), stored: writer.stored, total: writer.total };
        Captured { stdout: stream(&self.stdout, Channel::Stdout), stderr: stream(&self.stderr, Channel::Stderr), id: self.id }
    }

    fn pass_on(&mut self, bytes: &[u8], mut to: impl Write) {
        if self.echo && !self.gone && to.write_all(bytes).and_then(|()| to.flush()).is_err() {
            self.gone = true;
        }
    }
}

impl Sink for Recorder {
    fn stdout(&mut self, bytes: &[u8]) {
        self.stdout.take(bytes);
        self.pass_on(bytes, io::stdout().lock());
    }

    fn stderr(&mut self, bytes: &[u8]) {
        self.stderr.take(bytes);
        self.pass_on(bytes, io::stderr().lock());
    }

    fn gone(&self) -> bool {
        self.gone
    }
}

/// The recorded output of one step.
#[derive(Clone, Debug)]
pub struct Captured {
    /// The name the journal knows this output by.
    pub id: String,
    pub stdout: Stream,
    pub stderr: Stream,
}

#[derive(Clone, Debug)]
pub struct Stream {
    pub path: PathBuf,
    /// How many bytes are in the file.
    pub stored: u64,
    /// How many bytes the command wrote.
    pub total: u64,
}

/// A piece of output that fits a budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bounded {
    pub text: String,
    /// True when `text` is not everything the command wrote.
    pub truncated: bool,
}

impl Stream {
    /// At most about `limit` bytes of the output as text. All of it when it fits. Otherwise
    /// its beginning and its end, cut at line breaks where there are any, around one line that
    /// says how much is missing and how to see it. `step` is the step to name in that line.
    pub fn bounded(&self, limit: usize, step: usize) -> io::Result<Bounded> {
        let mut file = File::open(&self.path)?;
        if self.stored <= limit as u64 {
            let mut bytes = Vec::with_capacity(self.stored as usize);
            file.read_to_end(&mut bytes)?;
            let mut text = String::from_utf8_lossy(&bytes).into_owned();
            if self.total > self.stored {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&missing(self.total - self.stored, self.total, step, true));
            }
            return Ok(Bounded { text, truncated: self.total > self.stored });
        }

        let half = (limit / 2).max(1);
        let mut head = vec![0u8; half];
        file.read_exact(&mut head)?;
        let mut tail = vec![0u8; half];
        file.seek(SeekFrom::Start(self.stored - half as u64))?;
        file.read_exact(&mut tail)?;

        // Prefer whole lines, as long as that does not cost more than half of each piece.
        if let Some(end) = head.iter().rposition(|byte| *byte == b'\n').filter(|end| *end >= half / 2) {
            head.truncate(end + 1);
        } else {
            head.truncate(valid_prefix(&head));
        }
        let start = match tail.iter().position(|byte| *byte == b'\n').filter(|start| *start < half / 2) {
            Some(start) => start + 1,
            None => tail.iter().position(|byte| *byte & 0xC0 != 0x80).unwrap_or(0),
        };
        let shown = (head.len() + tail.len() - start) as u64;
        let mut text = String::from_utf8_lossy(&head).into_owned();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&missing(self.total - shown, self.total, step, self.total > self.stored));
        text.push_str(&String::from_utf8_lossy(&tail[start..]));
        Ok(Bounded { text, truncated: true })
    }
}

/// The length of the longest prefix of `bytes` that does not end inside a character.
fn valid_prefix(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        _ => bytes.len(),
    }
}

/// The line that stands in for output that is not shown.
fn missing(hidden: u64, total: u64, step: usize, beyond_store: bool) -> String {
    let rest = if beyond_store { format!("`pirca output {step}` prints the first {} of it.", show::bytes(STORE_LIMIT)) } else { format!("`pirca output {step}` prints all of it.") };
    format!("[pirca: {} of {} not shown. {rest}]\n", show::bytes(hidden), show::bytes(total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn stream(dir: &TempDir, content: &[u8]) -> Stream {
        let path = dir.path().join("out");
        fs::write(&path, content).unwrap();
        Stream { path, stored: content.len() as u64, total: content.len() as u64 }
    }

    #[test]
    fn output_that_fits_comes_back_whole() {
        let dir = TempDir::new("capture");
        let bounded = stream(&dir, b"one\ntwo\n").bounded(100, 3).unwrap();
        assert_eq!(bounded, Bounded { text: "one\ntwo\n".into(), truncated: false });
        assert_eq!(stream(&dir, b"").bounded(100, 3).unwrap().text, "");
    }

    #[test]
    fn long_output_keeps_its_first_and_last_lines() {
        let dir = TempDir::new("capture");
        let lines: String = (1..=1000).map(|n| format!("line {n}\n")).collect();
        let bounded = stream(&dir, lines.as_bytes()).bounded(200, 7).unwrap();
        assert!(bounded.truncated);
        assert!(bounded.text.starts_with("line 1\nline 2\n"), "{}", bounded.text);
        assert!(bounded.text.ends_with("line 999\nline 1000\n"), "{}", bounded.text);
        assert!(bounded.text.len() < 200 + 120, "the result stays near the budget: {}", bounded.text.len());
        let note = bounded.text.lines().find(|line| line.starts_with("[pirca:")).unwrap();
        assert!(note.contains("not shown") && note.contains("`pirca output 7` prints all of it."), "{note}");
        // Only whole lines are shown.
        assert!(bounded.text.lines().all(|line| line.starts_with("line ") || line.starts_with("[pirca:")), "{}", bounded.text);
    }

    #[test]
    fn a_cut_never_lands_inside_a_character() {
        let dir = TempDir::new("capture");
        // No line breaks at all, and every character is two bytes long.
        let text = "ñ".repeat(500);
        for limit in [50, 51, 52, 53] {
            let bounded = stream(&dir, text.as_bytes()).bounded(limit, 1).unwrap();
            assert!(!bounded.text.contains('\u{fffd}'), "limit {limit}: {}", bounded.text);
        }
    }

    #[test]
    fn output_past_the_store_limit_is_said_to_be_missing() {
        let dir = TempDir::new("capture");
        let mut small = stream(&dir, b"what was stored\n");
        small.total = small.stored + 5_000_000;
        let bounded = small.bounded(100, 4).unwrap();
        assert!(bounded.truncated);
        assert_eq!(bounded.text, format!("what was stored\n[pirca: 5.0 MB of 5.0 MB not shown. `pirca output 4` prints the first {} of it.]\n", show::bytes(STORE_LIMIT)));
    }

    #[test]
    fn a_recorder_stores_both_streams_and_counts_them() {
        let dir = TempDir::new("capture");
        let mut recorder = Recorder::create(dir.path(), "abc", false).unwrap();
        recorder.stdout(b"to out\n");
        recorder.stderr(b"to err\n");
        recorder.stdout(b"more\n");
        assert!(!recorder.gone());
        let captured = recorder.finish();
        assert_eq!((captured.stdout.total, captured.stderr.total), (12, 7));
        assert_eq!(fs::read_to_string(path(dir.path(), "abc", Channel::Stdout)).unwrap(), "to out\nmore\n");
        assert_eq!(fs::read_to_string(&captured.stderr.path).unwrap(), "to err\n");
    }
}

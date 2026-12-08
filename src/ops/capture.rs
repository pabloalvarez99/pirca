//! Keeping what a command printed.
//!
//! The output of a captured step goes to two files in the workspace, as it arrives. A caller
//! that wants it back asks for a bounded piece: an agent's context is small, and a build log
//! is not.

use crate::error::{Context, Result};
use crate::jail::Sink;
use crate::show;
use crate::sys;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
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

/// Who is told that output was left out, which decides how they are told to get the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reader {
    /// Someone at the command line, who has `pirca output`.
    CommandLine,
    /// An agent, which has the `output` tool.
    Agent,
}

/// Where the output of step output `id` is kept.
pub fn path(out_dir: &Path, id: &str, channel: Channel) -> PathBuf {
    out_dir.join(format!("{id}.{}", channel.name()))
}

/// One stream of a step that has ended, from what the journal says about it: the name of
/// its output and how many bytes the command wrote.
pub fn recorded(out_dir: &Path, id: &str, channel: Channel, total: u64) -> io::Result<Stream> {
    let path = path(out_dir, id, channel);
    let stored = fs::metadata(&path)?.len();
    Ok(Stream {
        path,
        channel,
        stored,
        total,
    })
}

struct Writer {
    file: File,
    stored: u64,
    total: u64,
}

impl Writer {
    fn take(&mut self, bytes: &[u8]) {
        self.total += bytes.len() as u64;
        let room = STORE_LIMIT
            .saturating_sub(self.stored)
            .min(bytes.len() as u64) as usize;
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
            File::create(&path)
                .map(|file| Writer {
                    file,
                    stored: 0,
                    total: 0,
                })
                .context(|| format!("creating {}", path.display()))
        };
        Ok(Recorder {
            out_dir: out_dir.to_path_buf(),
            id: id.to_string(),
            stdout: open(Channel::Stdout)?,
            stderr: open(Channel::Stderr)?,
            echo,
            gone: false,
        })
    }

    /// Forgets the output of a command that never ran.
    pub fn abandon(self) {
        for channel in [Channel::Stdout, Channel::Stderr] {
            let _ = fs::remove_file(path(&self.out_dir, &self.id, channel));
        }
    }

    pub fn finish(self) -> Captured {
        let stream = |writer: &Writer, channel| Stream {
            path: path(&self.out_dir, &self.id, channel),
            channel,
            stored: writer.stored,
            total: writer.total,
        };
        Captured {
            stdout: stream(&self.stdout, Channel::Stdout),
            stderr: stream(&self.stderr, Channel::Stderr),
            id: self.id,
        }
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

    fn called_off(&self) -> Option<i32> {
        self.gone.then_some(sys::SIGPIPE)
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
    pub channel: Channel,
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
    /// How many bytes of what the command wrote were meant to be stored.
    pub fn expected(&self) -> u64 {
        self.total.min(STORE_LIMIT)
    }

    /// Whether the file holds all of that.
    pub fn is_whole(&self) -> bool {
        self.stored == self.expected()
    }

    /// At most about `limit` bytes of the output as text. All of it when it fits. Otherwise
    /// its beginning and its end, cut at line breaks where there are any, around one line that
    /// says how much is missing and how `reader` can see it. `step` is the step to name in
    /// that line.
    pub fn bounded(&self, limit: usize, step: usize, reader: Reader) -> io::Result<Bounded> {
        let mut file = File::open(&self.path)?;
        if self.stored <= limit as u64 {
            let mut bytes = Vec::with_capacity(self.stored as usize);
            file.read_to_end(&mut bytes)?;
            let mut text = String::from_utf8_lossy(&bytes).into_owned();
            if self.total > self.stored {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&self.missing(self.total - self.stored, step, true, reader));
            }
            return Ok(Bounded {
                text,
                truncated: self.total > self.stored,
            });
        }

        let half = (limit / 2).max(1);
        let mut head = vec![0u8; half];
        file.read_exact(&mut head)?;
        let mut tail = vec![0u8; half];
        file.seek(SeekFrom::Start(self.stored - half as u64))?;
        file.read_exact(&mut tail)?;

        // Prefer whole lines, as long as that does not cost more than half of each piece.
        if let Some(end) = head
            .iter()
            .rposition(|byte| *byte == b'\n')
            .filter(|end| *end >= half / 2)
        {
            head.truncate(end + 1);
        } else {
            head.truncate(valid_prefix(&head));
        }
        let start = match tail
            .iter()
            .position(|byte| *byte == b'\n')
            .filter(|start| *start < half / 2)
        {
            Some(start) => start + 1,
            None => tail
                .iter()
                .position(|byte| *byte & 0xC0 != 0x80)
                .unwrap_or(0),
        };
        let shown = (head.len() + tail.len() - start) as u64;
        let mut text = String::from_utf8_lossy(&head).into_owned();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&self.missing(self.total - shown, step, self.total > self.stored, reader));
        text.push_str(&String::from_utf8_lossy(&tail[start..]));
        Ok(Bounded {
            text,
            truncated: true,
        })
    }

    /// The line that stands in for output that is not shown.
    fn missing(&self, hidden: u64, step: usize, beyond_store: bool, reader: Reader) -> String {
        let what = if beyond_store {
            format!("the first {} of it", show::bytes(STORE_LIMIT))
        } else {
            "all of it".to_string()
        };
        let rest = match reader {
            Reader::CommandLine => format!("`pirca output {step}` prints {what}."),
            Reader::Agent => format!(
                "The `output` tool reads {what}, by lines: step {step}, stream {}.",
                self.channel.name()
            ),
        };
        format!(
            "[pirca: {} of {} not shown. {rest}]\n",
            show::bytes(hidden),
            show::bytes(self.total)
        )
    }

    /// Reads the lines that `lines` asks for, as many as fit in about `limit` bytes. The
    /// whole stream is read either way, because the answer says how many lines there are.
    pub fn excerpt(&self, lines: &Lines, limit: usize) -> io::Result<Excerpt> {
        let mut reader = BufReader::new(File::open(&self.path)?);
        let mut excerpt = Excerpt {
            text: String::new(),
            shown: None,
            lines: 0,
            fitting: 0,
            cut: None,
        };
        let (mut line, mut full) = (Vec::new(), false);
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            excerpt.lines += 1;
            let number = excerpt.lines;
            if number < lines.first {
                continue;
            }
            let text = String::from_utf8_lossy(&line);
            if lines
                .containing
                .is_some_and(|wanted| !text.contains(wanted))
            {
                continue;
            }
            excerpt.fitting += 1;
            let shown = excerpt.shown.map_or(0, |shown| shown.count);
            full = full
                || lines.count.is_some_and(|count| shown >= count)
                || (shown > 0 && excerpt.text.len() + text.len() > limit);
            if full {
                continue;
            }
            if lines.containing.is_some() {
                excerpt.text.push_str(&format!("{number}: "));
            }
            let room = limit.saturating_sub(excerpt.text.len()).max(1);
            if text.len() > room {
                // One line that is longer than everything that may be returned.
                let end = (0..=room)
                    .rev()
                    .find(|end| text.is_char_boundary(*end))
                    .unwrap_or(0);
                excerpt.text.push_str(&text[..end]);
                excerpt.cut = Some(number);
                full = true;
            } else {
                excerpt.text.push_str(&text);
            }
            if !excerpt.text.ends_with('\n') {
                excerpt.text.push('\n');
            }
            excerpt.shown = Some(Shown {
                first: excerpt.shown.map_or(number, |shown| shown.first),
                last: number,
                count: shown + 1,
            });
        }
        Ok(excerpt)
    }
}

/// Which lines of a stream to read.
#[derive(Clone, Copy, Debug)]
pub struct Lines<'a> {
    /// The first line to look at, counted from 1.
    pub first: usize,
    /// The most lines to return.
    pub count: Option<usize>,
    /// Return only the lines that contain this text, each with its number in front.
    pub containing: Option<&'a str>,
}

/// The lines of a stream that an excerpt returns: the numbers of the first and of the last,
/// and how many there are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    pub first: usize,
    pub last: usize,
    pub count: usize,
}

/// Some lines of a stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Excerpt {
    pub text: String,
    /// Which lines are in `text`, when any are.
    pub shown: Option<Shown>,
    /// How many lines the stream has.
    pub lines: usize,
    /// How many lines were asked for, returned or not: the ones from `first` on that contain
    /// the text, or all of them when no text was given.
    pub fitting: usize,
    /// The number of a line that was longer than `limit` and is returned without its end.
    pub cut: Option<usize>,
}

/// The length of the longest prefix of `bytes` that does not end inside a character.
fn valid_prefix(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        _ => bytes.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn stream(dir: &TempDir, content: &[u8]) -> Stream {
        let path = dir.path().join("out");
        fs::write(&path, content).unwrap();
        Stream {
            path,
            channel: Channel::Stdout,
            stored: content.len() as u64,
            total: content.len() as u64,
        }
    }

    #[test]
    fn output_that_fits_comes_back_whole() {
        let dir = TempDir::new("capture");
        let bounded = stream(&dir, b"one\ntwo\n")
            .bounded(100, 3, Reader::CommandLine)
            .unwrap();
        assert_eq!(
            bounded,
            Bounded {
                text: "one\ntwo\n".into(),
                truncated: false
            }
        );
        assert_eq!(
            stream(&dir, b"")
                .bounded(100, 3, Reader::CommandLine)
                .unwrap()
                .text,
            ""
        );
    }

    #[test]
    fn long_output_keeps_its_first_and_last_lines() {
        let dir = TempDir::new("capture");
        let lines: String = (1..=1000).map(|n| format!("line {n}\n")).collect();
        let bounded = stream(&dir, lines.as_bytes())
            .bounded(200, 7, Reader::CommandLine)
            .unwrap();
        assert!(bounded.truncated);
        assert!(
            bounded.text.starts_with("line 1\nline 2\n"),
            "{}",
            bounded.text
        );
        assert!(
            bounded.text.ends_with("line 999\nline 1000\n"),
            "{}",
            bounded.text
        );
        assert!(
            bounded.text.len() < 200 + 120,
            "the result stays near the budget: {}",
            bounded.text.len()
        );
        let note = bounded
            .text
            .lines()
            .find(|line| line.starts_with("[pirca:"))
            .unwrap();
        assert!(
            note.contains("not shown") && note.contains("`pirca output 7` prints all of it."),
            "{note}"
        );
        // Only whole lines are shown.
        assert!(
            bounded
                .text
                .lines()
                .all(|line| line.starts_with("line ") || line.starts_with("[pirca:")),
            "{}",
            bounded.text
        );
    }

    #[test]
    fn a_cut_never_lands_inside_a_character() {
        let dir = TempDir::new("capture");
        // No line breaks at all, and every character is two bytes long.
        let text = "ñ".repeat(500);
        for limit in [50, 51, 52, 53] {
            let bounded = stream(&dir, text.as_bytes())
                .bounded(limit, 1, Reader::CommandLine)
                .unwrap();
            assert!(
                !bounded.text.contains('\u{fffd}'),
                "limit {limit}: {}",
                bounded.text
            );
        }
    }

    #[test]
    fn output_past_the_store_limit_is_said_to_be_missing() {
        let dir = TempDir::new("capture");
        let mut small = stream(&dir, b"what was stored\n");
        small.total = small.stored + 5_000_000;
        let bounded = small.bounded(100, 4, Reader::CommandLine).unwrap();
        assert!(bounded.truncated);
        assert_eq!(bounded.text, format!("what was stored\n[pirca: 5.0 MB of 5.0 MB not shown. `pirca output 4` prints the first {} of it.]\n", show::bytes(STORE_LIMIT)));
    }

    #[test]
    fn an_agent_is_told_which_tool_reads_the_rest() {
        let dir = TempDir::new("capture");
        let lines: String = (1..=1000).map(|n| format!("line {n}\n")).collect();
        let mut long = stream(&dir, lines.as_bytes());
        long.channel = Channel::Stderr;
        let bounded = long.bounded(200, 7, Reader::Agent).unwrap();
        let note = bounded
            .text
            .lines()
            .find(|line| line.starts_with("[pirca:"))
            .unwrap();
        assert!(
            note.ends_with("The `output` tool reads all of it, by lines: step 7, stream stderr.]"),
            "{note}"
        );
    }

    fn numbered(dir: &TempDir, count: usize) -> Stream {
        let lines: String = (1..=count).map(|n| format!("line {n}\n")).collect();
        stream(dir, lines.as_bytes())
    }

    #[test]
    fn an_excerpt_is_the_lines_asked_for_and_says_how_many_there_are() {
        let dir = TempDir::new("capture");
        let stream = numbered(&dir, 50);
        let excerpt = stream
            .excerpt(
                &Lines {
                    first: 10,
                    count: Some(3),
                    containing: None,
                },
                1000,
            )
            .unwrap();
        assert_eq!(
            excerpt,
            Excerpt {
                text: "line 10\nline 11\nline 12\n".into(),
                shown: Some(Shown {
                    first: 10,
                    last: 12,
                    count: 3
                }),
                lines: 50,
                fitting: 41,
                cut: None
            }
        );

        let past_the_end = stream
            .excerpt(
                &Lines {
                    first: 51,
                    count: None,
                    containing: None,
                },
                1000,
            )
            .unwrap();
        assert_eq!(
            past_the_end,
            Excerpt {
                text: String::new(),
                shown: None,
                lines: 50,
                fitting: 0,
                cut: None
            }
        );
    }

    #[test]
    fn an_excerpt_stops_at_a_whole_line_when_the_budget_is_spent() {
        let dir = TempDir::new("capture");
        let excerpt = numbered(&dir, 50)
            .excerpt(
                &Lines {
                    first: 1,
                    count: None,
                    containing: None,
                },
                20,
            )
            .unwrap();
        assert_eq!(excerpt.text, "line 1\nline 2\n");
        assert_eq!(
            excerpt.shown,
            Some(Shown {
                first: 1,
                last: 2,
                count: 2
            })
        );
        assert_eq!((excerpt.lines, excerpt.fitting), (50, 50));
    }

    #[test]
    fn an_excerpt_can_keep_only_the_lines_that_contain_a_text() {
        let dir = TempDir::new("capture");
        let excerpt = numbered(&dir, 50)
            .excerpt(
                &Lines {
                    first: 1,
                    count: Some(2),
                    containing: Some("7"),
                },
                1000,
            )
            .unwrap();
        assert_eq!(excerpt.text, "7: line 7\n17: line 17\n");
        assert_eq!(
            excerpt.shown,
            Some(Shown {
                first: 7,
                last: 17,
                count: 2
            })
        );
        // 7, 17, 27, 37 and 47.
        assert_eq!((excerpt.lines, excerpt.fitting), (50, 5));
    }

    #[test]
    fn a_line_longer_than_the_budget_comes_back_without_its_end() {
        let dir = TempDir::new("capture");
        let content = format!("{}\nshort\n", "ñ".repeat(400));
        let excerpt = stream(&dir, content.as_bytes())
            .excerpt(
                &Lines {
                    first: 1,
                    count: None,
                    containing: None,
                },
                101,
            )
            .unwrap();
        assert_eq!(excerpt.text, format!("{}\n", "ñ".repeat(50)));
        assert_eq!(
            (excerpt.cut, excerpt.shown),
            (
                Some(1),
                Some(Shown {
                    first: 1,
                    last: 1,
                    count: 1
                })
            )
        );
        assert_eq!(excerpt.lines, 2);
    }

    #[test]
    fn the_last_line_of_an_excerpt_ends_even_when_the_stream_does_not() {
        let dir = TempDir::new("capture");
        let excerpt = stream(&dir, b"one\ntwo")
            .excerpt(
                &Lines {
                    first: 2,
                    count: None,
                    containing: None,
                },
                100,
            )
            .unwrap();
        assert_eq!((excerpt.text.as_str(), excerpt.lines), ("two\n", 2));
    }

    #[test]
    fn a_recorder_stores_both_streams_and_counts_them() {
        let dir = TempDir::new("capture");
        let mut recorder = Recorder::create(dir.path(), "abc", false).unwrap();
        recorder.stdout(b"to out\n");
        recorder.stderr(b"to err\n");
        recorder.stdout(b"more\n");
        assert_eq!(recorder.called_off(), None);
        let captured = recorder.finish();
        assert_eq!((captured.stdout.total, captured.stderr.total), (12, 7));
        assert_eq!(
            fs::read_to_string(path(dir.path(), "abc", Channel::Stdout)).unwrap(),
            "to out\nmore\n"
        );
        assert_eq!(
            fs::read_to_string(&captured.stderr.path).unwrap(),
            "to err\n"
        );
    }
}

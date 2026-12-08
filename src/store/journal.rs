//! The journal: the one file that says what happened in a workspace.
//!
//! Every line is one record. A record carries the hash of the record before it, so the file is a
//! chain: change, drop or reorder a line and every later hash stops matching.
//!
//! ```text
//! {"seq":0,"at":1765200000000,"prev":"00…00","event":{"type":"opened",…},"hash":"9f…"}
//! {"seq":1,"at":1765200004120,"prev":"9f…","event":{"type":"stepped",…},"hash":"c1…"}
//! ```
//!
//! The hash covers the line as written, up to the hash field. Nothing is re-serialized to check
//! it, so there is no second encoder that could disagree with the first.
//!
//! This module is the only place that knows the JSON form of an event.

use crate::error::{Error, Kind, Result};
use crate::hash::Digest;
use crate::jail::{Exit, Network, Usage};
use crate::json::Json;
use crate::policy::Policy;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

/// A state is named by the hash of the record that created it.
pub type StateId = Digest;

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The workspace was created. This record's hash names the state "the directory as it is".
    Opened(Opened),
    /// A command ran on a head and produced a new state.
    Stepped(Step),
    /// A head was pointed at another existing state.
    Moved {
        head: String,
        to: StateId,
    },
    /// A new head was created at an existing state.
    Forked {
        head: String,
        at: StateId,
    },
    Dropped {
        head: String,
    },
    /// `commit` is about to write to the real directory. If no `Committed` follows, it was
    /// interrupted and can be run again.
    Committing {
        head: String,
    },
    Committed {
        state: StateId,
    },
    Discarded,
}

impl Event {
    /// Whether the record has to be on disk before pirca goes on.
    ///
    /// The records around a commit do, because they say whether the real directory was
    /// touched. A step does not. Its layer is not flushed either, so flushing the record
    /// would buy nothing: after a crash the journal may be missing its latest steps, and it
    /// is still a valid journal.
    fn must_survive_a_crash(&self) -> bool {
        matches!(
            self,
            Event::Opened(_)
                | Event::Committing { .. }
                | Event::Committed { .. }
                | Event::Discarded
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Opened {
    pub root: String,
    pub policy: Policy,
    /// The environment every command starts from.
    pub env: Vec<(String, String)>,
    pub version: String,
}

/// What becomes of the files a command changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    /// They are the step's layer, however the command ended.
    Always,
    /// They are the step's layer only if the command exits with status 0.
    IfSucceeded,
    /// They are dropped unread. The command is there to look, as the judge of a race is.
    Never,
}

impl Keep {
    /// What `--atomic` asks for, or its absence.
    pub fn atomic(atomic: bool) -> Keep {
        if atomic {
            Keep::IfSucceeded
        } else {
            Keep::Always
        }
    }

    fn name(self) -> &'static str {
        match self {
            Keep::Always => "always",
            Keep::IfSucceeded => "if_succeeded",
            Keep::Never => "never",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub head: String,
    pub parent: StateId,
    pub program: Program,
    pub cwd: String,
    /// Variables that were given to this command alone, on top of the ones its shell had.
    pub env: Vec<(String, String)>,
    /// Whether the layer below is all the command changed, or what was let through.
    pub keep: Keep,
    /// When the command started, in microseconds since the epoch, on the clock the kernel
    /// stamps files with. A real file stamped at or after this moment may have changed without
    /// the command seeing it, and `commit` will not write over it.
    pub started_us: u64,
    pub exit: Exit,
    pub usage: Usage,
    /// What the command changed. `None` when it changed nothing.
    pub layer: Option<LayerRef>,
    /// The directory and environment the shell line ended with, when they differ from before.
    pub shell: Option<ShellState>,
    pub output: Option<Output>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Program {
    /// A line for the shell, as typed.
    Shell(String),
    /// A program and its arguments, run directly.
    Argv(Vec<String>),
}

impl Program {
    /// The command on one line, for logs and prompts.
    pub fn display(&self) -> String {
        match self {
            Program::Shell(line) => line.clone(),
            Program::Argv(argv) => argv.join(" "),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayerRef {
    /// The directory name under the workspace's `layers`.
    pub id: String,
    /// The hash of the layer's contents. Two layers with the same digest hold the same changes.
    pub digest: Digest,
    /// How many files, symbolic links and special files the layer holds.
    pub written: u64,
    /// How many names the layer deletes.
    pub deleted: u64,
    /// The bytes of file content the layer holds.
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShellState {
    pub cwd: String,
    pub env: Vec<(String, String)>,
}

/// Where the captured output of a step is kept, under the workspace's `out` directory.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub id: String,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    pub seq: u64,
    pub at_ms: u64,
    pub prev: Digest,
    pub event: Event,
    pub hash: Digest,
}

/// The `prev` of the first record.
pub const NO_PREVIOUS: Digest = Digest([0; 32]);

// ───────────────────────────── encoding ─────────────────────────────

fn pairs_to_json(pairs: &[(String, String)]) -> Json {
    Json::Array(
        pairs
            .iter()
            .map(|(name, value)| Json::Array(vec![name.as_str().into(), value.as_str().into()]))
            .collect(),
    )
}

fn strings_to_json(items: &[String]) -> Json {
    Json::Array(items.iter().map(|item| item.as_str().into()).collect())
}

/// How a command ended, in the form the journal and every machine-readable result use.
pub fn exit_to_json(exit: Exit) -> Json {
    match exit {
        Exit::Code(code) => Json::object([("code", code.into())]),
        Exit::Signal(signal) => Json::object([("signal", signal.into())]),
        Exit::TimedOut => Json::object([("timed_out", true.into())]),
        Exit::Interrupted(signal) => Json::object([("interrupted", signal.into())]),
    }
}

fn event_to_json(event: &Event) -> Json {
    match event {
        Event::Opened(opened) => Json::object([
            ("type", "opened".into()),
            ("root", opened.root.as_str().into()),
            ("version", opened.version.as_str().into()),
            (
                "policy",
                Json::object([
                    (
                        "network",
                        match opened.policy.network {
                            Network::Isolated => "none".into(),
                            Network::Host => "host".into(),
                        },
                    ),
                    ("home", opened.policy.home.as_str().into()),
                    ("shadowed", strings_to_json(&opened.policy.shadowed)),
                    ("read_only", strings_to_json(&opened.policy.read_only)),
                    ("shared", strings_to_json(&opened.policy.shared)),
                    ("masked", strings_to_json(&opened.policy.masked)),
                ]),
            ),
            ("env", pairs_to_json(&opened.env)),
        ]),
        Event::Stepped(step) => Json::object([
            ("type", "stepped".into()),
            ("head", step.head.as_str().into()),
            ("parent", step.parent.to_string().into()),
            (
                "program",
                match &step.program {
                    Program::Shell(line) => Json::object([("shell", line.as_str().into())]),
                    Program::Argv(argv) => Json::object([("argv", strings_to_json(argv))]),
                },
            ),
            ("cwd", step.cwd.as_str().into()),
            ("env", pairs_to_json(&step.env)),
            ("keep", step.keep.name().into()),
            ("started_us", step.started_us.into()),
            ("exit", exit_to_json(step.exit)),
            (
                "usage",
                Json::object([
                    ("wall_ms", step.usage.wall_ms.into()),
                    ("user_ms", step.usage.user_ms.into()),
                    ("system_ms", step.usage.system_ms.into()),
                    ("max_rss_kb", step.usage.max_rss_kb.into()),
                ]),
            ),
            (
                "layer",
                step.layer.as_ref().map_or(Json::Null, |layer| {
                    Json::object([
                        ("id", layer.id.as_str().into()),
                        ("digest", layer.digest.to_string().into()),
                        ("written", layer.written.into()),
                        ("deleted", layer.deleted.into()),
                        ("bytes", layer.bytes.into()),
                    ])
                }),
            ),
            (
                "shell",
                step.shell.as_ref().map_or(Json::Null, |shell| {
                    Json::object([
                        ("cwd", shell.cwd.as_str().into()),
                        ("env", pairs_to_json(&shell.env)),
                    ])
                }),
            ),
            (
                "output",
                step.output.as_ref().map_or(Json::Null, |output| {
                    Json::object([
                        ("id", output.id.as_str().into()),
                        ("stdout_bytes", output.stdout_bytes.into()),
                        ("stderr_bytes", output.stderr_bytes.into()),
                    ])
                }),
            ),
        ]),
        Event::Moved { head, to } => Json::object([
            ("type", "moved".into()),
            ("head", head.as_str().into()),
            ("to", to.to_string().into()),
        ]),
        Event::Forked { head, at } => Json::object([
            ("type", "forked".into()),
            ("head", head.as_str().into()),
            ("at", at.to_string().into()),
        ]),
        Event::Dropped { head } => {
            Json::object([("type", "dropped".into()), ("head", head.as_str().into())])
        }
        Event::Committing { head } => Json::object([
            ("type", "committing".into()),
            ("head", head.as_str().into()),
        ]),
        Event::Committed { state } => Json::object([
            ("type", "committed".into()),
            ("state", state.to_string().into()),
        ]),
        Event::Discarded => Json::object([("type", "discarded".into())]),
    }
}

const HASH_FIELD: &str = ",\"hash\":\"";

/// Writes one record as a line without the trailing newline, and returns its hash.
pub fn encode(seq: u64, at_ms: u64, prev: Digest, event: &Event) -> (String, Digest) {
    let body = Json::object([
        ("seq", seq.into()),
        ("at", at_ms.into()),
        ("prev", prev.to_string().into()),
        ("event", event_to_json(event)),
    ])
    .to_string();
    let hash = Digest::of(body.as_bytes());
    let line = format!("{}{HASH_FIELD}{hash}\"}}", &body[..body.len() - 1]);
    (line, hash)
}

// ───────────────────────────── decoding ─────────────────────────────

type Decoded<T> = std::result::Result<T, String>;

fn field<'a>(object: &'a Json, key: &str) -> Decoded<&'a Json> {
    object
        .get(key)
        .ok_or_else(|| format!("missing field {key:?}"))
}

fn text(object: &Json, key: &str) -> Decoded<String> {
    field(object, key)?
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("field {key:?} is not a string"))
}

fn number(object: &Json, key: &str) -> Decoded<u64> {
    field(object, key)?
        .as_u64()
        .ok_or_else(|| format!("field {key:?} is not a non-negative integer"))
}

fn digest(object: &Json, key: &str) -> Decoded<Digest> {
    Digest::from_hex(&text(object, key)?).ok_or_else(|| format!("field {key:?} is not a digest"))
}

fn strings(value: &Json) -> Decoded<Vec<String>> {
    let items = value.as_array().ok_or("expected an array of strings")?;
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_string)
                .ok_or_else(|| "expected a string".to_string())
        })
        .collect()
}

fn pairs(value: &Json) -> Decoded<Vec<(String, String)>> {
    let items = value.as_array().ok_or("expected an array of pairs")?;
    items
        .iter()
        .map(|item| match item.as_array() {
            Some([name, value]) => Ok((
                name.as_str().ok_or("expected a name")?.to_string(),
                value.as_str().ok_or("expected a value")?.to_string(),
            )),
            _ => Err("expected a pair".to_string()),
        })
        .collect()
}

fn signal_number(value: &Json) -> Decoded<i32> {
    value
        .as_i64()
        .map(|signal| signal as i32)
        .ok_or_else(|| "expected a signal number".to_string())
}

fn exit_from_json(value: &Json) -> Decoded<Exit> {
    if let Some(code) = value.get("code") {
        return code
            .as_i64()
            .map(|code| Exit::Code(code as i32))
            .ok_or_else(|| "exit code is not an integer".to_string());
    }
    if let Some(signal) = value.get("signal") {
        return signal_number(signal).map(Exit::Signal);
    }
    if let Some(signal) = value.get("interrupted") {
        return signal_number(signal).map(Exit::Interrupted);
    }
    if value.get("timed_out").is_some() {
        return Ok(Exit::TimedOut);
    }
    Err("unknown exit".to_string())
}

fn optional<T>(value: &Json, read: impl FnOnce(&Json) -> Decoded<T>) -> Decoded<Option<T>> {
    if value.is_null() {
        Ok(None)
    } else {
        read(value).map(Some)
    }
}

fn event_from_json(value: &Json) -> Decoded<Event> {
    Ok(match text(value, "type")?.as_str() {
        "opened" => {
            let policy = field(value, "policy")?;
            let network = match text(policy, "network")?.as_str() {
                "none" => Network::Isolated,
                "host" => Network::Host,
                other => return Err(format!("unknown network {other:?}")),
            };
            Event::Opened(Opened {
                root: text(value, "root")?,
                version: text(value, "version")?,
                policy: Policy {
                    network,
                    home: text(policy, "home")?,
                    shadowed: strings(field(policy, "shadowed")?)?,
                    read_only: strings(field(policy, "read_only")?)?,
                    shared: strings(field(policy, "shared")?)?,
                    masked: strings(field(policy, "masked")?)?,
                },
                env: pairs(field(value, "env")?)?,
            })
        }
        "stepped" => {
            let program = field(value, "program")?;
            let program = match (program.get("shell"), program.get("argv")) {
                (Some(line), _) => Program::Shell(
                    line.as_str()
                        .ok_or("shell line is not a string")?
                        .to_string(),
                ),
                (None, Some(argv)) => Program::Argv(strings(argv)?),
                (None, None) => return Err("unknown program".to_string()),
            };
            let usage = field(value, "usage")?;
            Event::Stepped(Step {
                head: text(value, "head")?,
                parent: digest(value, "parent")?,
                program,
                cwd: text(value, "cwd")?,
                env: pairs(field(value, "env")?)?,
                keep: match text(value, "keep")?.as_str() {
                    "always" => Keep::Always,
                    "if_succeeded" => Keep::IfSucceeded,
                    "never" => Keep::Never,
                    other => return Err(format!("unknown keep {other:?}")),
                },
                started_us: number(value, "started_us")?,
                exit: exit_from_json(field(value, "exit")?)?,
                usage: Usage {
                    wall_ms: number(usage, "wall_ms")?,
                    user_ms: number(usage, "user_ms")?,
                    system_ms: number(usage, "system_ms")?,
                    max_rss_kb: number(usage, "max_rss_kb")?,
                },
                layer: optional(field(value, "layer")?, |layer| {
                    Ok(LayerRef {
                        id: text(layer, "id")?,
                        digest: digest(layer, "digest")?,
                        written: number(layer, "written")?,
                        deleted: number(layer, "deleted")?,
                        bytes: number(layer, "bytes")?,
                    })
                })?,
                shell: optional(field(value, "shell")?, |shell| {
                    Ok(ShellState {
                        cwd: text(shell, "cwd")?,
                        env: pairs(field(shell, "env")?)?,
                    })
                })?,
                output: optional(field(value, "output")?, |output| {
                    Ok(Output {
                        id: text(output, "id")?,
                        stdout_bytes: number(output, "stdout_bytes")?,
                        stderr_bytes: number(output, "stderr_bytes")?,
                    })
                })?,
            })
        }
        "moved" => Event::Moved {
            head: text(value, "head")?,
            to: digest(value, "to")?,
        },
        "forked" => Event::Forked {
            head: text(value, "head")?,
            at: digest(value, "at")?,
        },
        "dropped" => Event::Dropped {
            head: text(value, "head")?,
        },
        "committing" => Event::Committing {
            head: text(value, "head")?,
        },
        "committed" => Event::Committed {
            state: digest(value, "state")?,
        },
        "discarded" => Event::Discarded,
        other => return Err(format!("unknown event type {other:?}")),
    })
}

/// Splits a line into the text its hash covers and the hash, having checked that they agree.
fn checked(line: &str) -> Decoded<(String, Digest)> {
    let cut = line.rfind(HASH_FIELD).ok_or("no hash field")?;
    let claimed = line[cut + HASH_FIELD.len()..]
        .strip_suffix("\"}")
        .and_then(Digest::from_hex)
        .ok_or("malformed hash field")?;
    let body = format!("{}}}", &line[..cut]);
    if Digest::of(body.as_bytes()) != claimed {
        return Err("the line does not match its hash".to_string());
    }
    Ok((body, claimed))
}

/// Reads one line and checks that its hash matches its bytes.
pub fn decode(line: &str) -> Decoded<Record> {
    let (body, hash) = checked(line)?;
    let value = Json::parse(&body)?;
    Ok(Record {
        seq: number(&value, "seq")?,
        at_ms: number(&value, "at")?,
        prev: digest(&value, "prev")?,
        event: event_from_json(field(&value, "event")?)?,
        hash,
    })
}

// ───────────────────────────── the file ─────────────────────────────

/// Where a journal ends, which is all that the next record has to follow.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct End {
    /// How many bytes of the file the records cover. A crash can leave a partial last line.
    /// It is not counted, and the next append overwrites it.
    pub bytes: u64,
    /// How many records there are.
    pub records: u64,
    /// The hash of the last record. Every record holds the hash of the one before it, so
    /// this one value stands for all of them.
    pub last: Digest,
    /// How many of `bytes` are the last record's line.
    last_line: u64,
}

impl End {
    const OF_NOTHING: End = End {
        bytes: 0,
        records: 0,
        last: NO_PREVIOUS,
        last_line: 0,
    };
}

/// Records read from a journal, and where they end.
pub struct Contents {
    pub records: Vec<Record>,
    pub end: End,
}

/// Parses the lines that follow `end` and checks the chain.
///
/// Only a last line with no line ending is forgiven. That is what an append cut short by a
/// crash leaves, on the file systems pirca has been tried on. A complete line that does not
/// match its hash, wherever it is, means the journal is not what pirca wrote.
fn parse_after(text: &str, mut end: End) -> Result<Contents> {
    let mut records: Vec<Record> = Vec::new();
    let mut rest = text;
    while let Some(line_end) = rest.find('\n') {
        let number = end.records + 1;
        let record = decode(&rest[..line_end])
            .map_err(|why| Error::new(Kind::Corrupt, format!("journal line {number}: {why}")))?;
        if record.seq != end.records || record.prev != end.last {
            return Err(Error::new(
                Kind::Corrupt,
                format!("journal line {number} does not follow the line before it"),
            ));
        }
        let line_bytes = line_end as u64 + 1;
        end = End {
            bytes: end.bytes + line_bytes,
            records: end.records + 1,
            last: record.hash,
            last_line: line_bytes,
        };
        records.push(record);
        rest = &rest[line_end + 1..];
    }
    Ok(Contents { records, end })
}

/// Parses a whole journal and checks the chain.
pub fn parse(text: &str) -> Result<Contents> {
    parse_after(text, End::OF_NOTHING)
}

pub fn read(file: &mut File) -> Result<Contents> {
    let mut text = String::new();
    file.seek(SeekFrom::Start(0))?;
    file.read_to_string(&mut text)
        .map_err(|error| Error::new(Kind::Corrupt, format!("the journal is not text: {error}")))?;
    parse(&text)
}

/// Reads what was appended to a journal after `end`, which is where an earlier read of it
/// by this process ended.
///
/// A journal only grows, so what is before `end` is what was read then. This is checked on
/// the last record of that read. Its hash covers the hash of the record before it, and so
/// on back to the first, so finding it where it was is finding the journal that was read.
/// `None` means it is not there: the file is another journal, or one that was damaged since,
/// and reading it whole says which.
///
/// A record before the last one that changes while this process runs is not seen here.
/// The process goes on with the journal it validated, and the next whole read refuses the
/// file. Every new process starts with a whole read, and so does `verify`.
pub fn read_after(file: &mut File, end: &End) -> Result<Option<Contents>> {
    let mut text = String::new();
    file.seek(SeekFrom::Start(end.bytes - end.last_line))?;
    if file.read_to_string(&mut text).is_err() {
        return Ok(None);
    }
    let last_line = end.last_line as usize;
    let is_in_place = text.len() >= last_line
        && text.is_char_boundary(last_line)
        && text[..last_line].strip_suffix('\n').is_some_and(|line| {
            !line.contains('\n') && matches!(checked(line), Ok((_, hash)) if hash == end.last)
        });
    if !is_in_place {
        return Ok(None);
    }
    parse_after(&text[last_line..], *end).map(Some)
}

/// The records that `events` become after `end`, not written yet.
pub fn follow(end: &End, at_ms: u64, events: &[Event]) -> Vec<Record> {
    let mut prev = end.last;
    let mut records = Vec::new();
    for (seq, event) in (end.records..).zip(events) {
        let (_, hash) = encode(seq, at_ms, prev, event);
        records.push(Record {
            seq,
            at_ms,
            prev,
            event: event.clone(),
            hash,
        });
        prev = hash;
    }
    records
}

/// Appends the records that [`follow`] made after `end`, which must have just been read
/// from `file` under the journal lock. Returns where the journal ends now.
pub fn append(file: &mut File, end: &End, records: &[Record]) -> Result<End> {
    let mut text = String::new();
    let mut after = *end;
    for record in records {
        let (line, _) = encode(record.seq, record.at_ms, record.prev, &record.event);
        let line_bytes = line.len() as u64 + 1;
        after = End {
            bytes: after.bytes + line_bytes,
            records: after.records + 1,
            last: record.hash,
            last_line: line_bytes,
        };
        text.push_str(&line);
        text.push('\n');
    }
    if file.metadata()?.len() != end.bytes {
        file.set_len(end.bytes)?;
    }
    file.seek(SeekFrom::Start(end.bytes))?;
    file.write_all(text.as_bytes())?;
    if records
        .iter()
        .any(|record| record.event.must_survive_a_crash())
    {
        file.sync_data()?;
    }
    Ok(after)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> Policy {
        Policy {
            network: Network::Isolated,
            home: "/home/u".into(),
            shadowed: vec!["/home/u/.cargo".into()],
            read_only: vec![],
            shared: vec!["/srv/x".into()],
            masked: vec![],
        }
    }

    fn opened() -> Event {
        Event::Opened(Opened {
            root: "/home/u/app".into(),
            policy: policy(),
            env: vec![("PATH".into(), "/usr/bin".into())],
            version: "0.1.0".into(),
        })
    }

    fn step(parent: StateId) -> Event {
        Event::Stepped(Step {
            head: "main".into(),
            parent,
            program: Program::Shell("echo \"hi\"\n\tthere, ¿qué tal?".into()),
            cwd: "/home/u/app".into(),
            env: vec![("PIRCA_LANE".into(), "2".into())],
            keep: Keep::IfSucceeded,
            started_us: 1_700_000_000_000_000,
            exit: Exit::Code(3),
            usage: Usage {
                wall_ms: 1200,
                user_ms: 30,
                system_ms: 12,
                max_rss_kb: 4096,
            },
            layer: Some(LayerRef {
                id: "k3f9x2ab".into(),
                digest: Digest::of(b"layer"),
                written: 4,
                deleted: 1,
                bytes: 99,
            }),
            shell: Some(ShellState {
                cwd: "/home/u/app/src".into(),
                env: vec![("A".into(), "b=c".into())],
            }),
            output: Some(Output {
                id: "o1".into(),
                stdout_bytes: 10,
                stderr_bytes: 0,
            }),
        })
    }

    fn journal(events: &[Event]) -> String {
        let mut text = String::new();
        let mut prev = NO_PREVIOUS;
        for (seq, event) in events.iter().enumerate() {
            let (line, hash) = encode(seq as u64, 1000 + seq as u64, prev, event);
            text.push_str(&line);
            text.push('\n');
            prev = hash;
        }
        text
    }

    fn all_events() -> Vec<Event> {
        let state = Digest::of(b"state");
        vec![
            opened(),
            step(state),
            Event::Stepped(Step {
                program: Program::Argv(vec!["make".into(), "test".into()]),
                env: vec![],
                keep: Keep::Never,
                exit: Exit::Signal(9),
                layer: None,
                shell: None,
                output: None,
                ..match step(state) {
                    Event::Stepped(step) => step,
                    _ => unreachable!(),
                }
            }),
            Event::Moved {
                head: "main".into(),
                to: state,
            },
            Event::Forked {
                head: "lane-1".into(),
                at: state,
            },
            Event::Dropped {
                head: "lane-1".into(),
            },
            Event::Committing {
                head: "main".into(),
            },
            Event::Committed { state },
            Event::Discarded,
        ]
    }

    #[test]
    fn every_event_survives_a_round_trip() {
        let events = all_events();
        let contents = parse(&journal(&events)).unwrap();
        let read: Vec<Event> = contents
            .records
            .into_iter()
            .map(|record| record.event)
            .collect();
        assert_eq!(read, events);
    }

    #[test]
    fn every_exit_survives_a_round_trip() {
        for exit in [
            Exit::Code(0),
            Exit::Code(255),
            Exit::Signal(15),
            Exit::TimedOut,
            Exit::Interrupted(2),
        ] {
            assert_eq!(exit_from_json(&exit_to_json(exit)).unwrap(), exit);
        }
    }

    #[test]
    fn a_changed_byte_is_detected() {
        let text = journal(&[opened(), step(Digest::of(b"s"))]);
        let tampered = text.replacen("\"code\":3", "\"code\":0", 1);
        assert_ne!(text, tampered);
        let error = parse(&tampered).err().unwrap();
        assert_eq!(error.kind, Kind::Corrupt);
        assert!(error.message.contains("line 2"), "{}", error.message);
    }

    #[test]
    fn a_removed_or_reordered_line_is_detected() {
        let text = journal(&all_events());
        let lines: Vec<&str> = text.lines().collect();
        let without_second = format!("{}\n{}\n", lines[0], lines[2]);
        assert_eq!(parse(&without_second).err().unwrap().kind, Kind::Corrupt);
        let swapped = format!("{}\n{}\n{}\n", lines[0], lines[2], lines[1]);
        assert_eq!(parse(&swapped).err().unwrap().kind, Kind::Corrupt);
    }

    #[test]
    fn a_torn_last_line_is_ignored_and_not_counted() {
        let text = journal(&[opened(), step(Digest::of(b"s"))]);
        let whole = parse(&text).unwrap();
        let first_line_len = text.find('\n').unwrap() + 1;
        let torn = &text[..text.len() - 20];
        let contents = parse(torn).unwrap();
        assert_eq!(contents.records.len(), 1);
        assert_eq!(contents.end.bytes as usize, first_line_len);
        assert_eq!(whole.records.len(), 2);
    }

    #[test]
    fn a_second_read_takes_only_what_was_appended_and_ends_where_a_whole_read_ends() {
        let dir = crate::testing::TempDir::new("journal");
        let path = dir.path().join("journal");
        let events = all_events();
        let lines: Vec<String> = journal(&events)
            .lines()
            .map(|line| format!("{line}\n"))
            .collect();
        std::fs::write(&path, lines[..3].concat()).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let first = read(&mut file).unwrap();
        assert_eq!(first.records.len(), 3);

        // Nothing was appended.
        let nothing = read_after(&mut file, &first.end).unwrap().unwrap();
        assert!(nothing.records.is_empty());
        assert_eq!(nothing.end, first.end);

        // Two whole lines and the start of a third were appended.
        std::fs::write(&path, format!("{}{}", lines[..5].concat(), &lines[5][..30])).unwrap();
        let more = read_after(&mut file, &first.end).unwrap().unwrap();
        assert_eq!(
            more.records
                .iter()
                .map(|record| record.event.clone())
                .collect::<Vec<_>>(),
            events[3..5]
        );
        assert_eq!(more.end, read(&mut file).unwrap().end);

        // What `append` says the end is, is where a read finds it. The partial line goes.
        let appended = append(&mut file, &more.end, &follow(&more.end, 9, &events[5..6])).unwrap();
        let whole = read(&mut file).unwrap();
        assert_eq!(whole.records.len(), 6);
        assert_eq!(appended, whole.end);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), whole.end.bytes);
    }

    #[test]
    fn a_second_read_of_a_journal_that_is_not_the_one_read_before_starts_over() {
        let dir = crate::testing::TempDir::new("journal");
        let path = dir.path().join("journal");
        let text = journal(&all_events());
        std::fs::write(&path, &text).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let end = read(&mut file).unwrap().end;

        // The last record with another hash, a journal that is shorter, and one whose last
        // line moved because a byte was added before it.
        let flipped = if text.ends_with("0\"}\n") {
            "1\"}\n"
        } else {
            "0\"}\n"
        };
        let other_hash = format!("{}{flipped}", &text[..text.len() - 4]);
        let other = journal(&[opened(), step(Digest::of(b"other"))]);
        for replaced in [other_hash, other, format!(" {text}")] {
            std::fs::write(&path, &replaced).unwrap();
            assert!(read_after(&mut file, &end).unwrap().is_none(), "{replaced}");
        }
    }

    #[test]
    fn the_hash_of_a_record_names_its_bytes() {
        let (line, hash) = encode(0, 5, NO_PREVIOUS, &opened());
        assert_eq!(decode(&line).unwrap().hash, hash);
        assert!(line.ends_with(&format!("\"hash\":\"{hash}\"}}")));
    }
}

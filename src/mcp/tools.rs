//! The tools, declared in one table. What the client is told about a tool, the check of a
//! call's arguments and the call itself all come from the same entry.
//!
//! Most tools are a verb of the command line under the same name. Their arguments become
//! that verb's arguments, and the verb's own function does the work. A verb therefore says
//! the same thing to a person at a terminal and to an agent.

use super::{Server, MAX_OUTPUT};
use crate::cli::{self, Within};
use crate::error::{Context, Error, Kind, Result};
use crate::jail::Exit;
use crate::json::Json;
use crate::ops;
use crate::ops::capture::{self, Channel, Lines, Reader};
use crate::ops::diff::{self, Span};
use crate::ops::race::{self, Progress, RaceLines, RaceRequest};
use crate::ops::step::{self, Caller, Io, Keep, StepRequest};
use crate::show;
use crate::store::journal::Program;
use crate::store::Workspace;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Tool {
    pub name: &'static str,
    /// A few words for a list that people read.
    title: &'static str,
    /// What the agent is told the tool does.
    about: &'static str,
    args: &'static [Arg],
    pub effect: Effect,
    does: Does,
}

/// How a tool does its work.
#[derive(Clone, Copy)]
enum Does {
    /// The verb of the command line with the tool's name does it.
    Verb,
    /// A function of this module does it.
    Own(fn(&mut Server, &Args) -> Result<Reply>),
}

/// What calling a tool can change. The client is told, so that it can decide what to ask a
/// person about first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Nothing.
    Reads,
    /// Whatever a command can reach. In the workspace, that is a change that can be taken
    /// back. Outside of it, it is what the workspace's policy lets commands reach.
    Runs,
    /// Which step the workspace is at. Nothing is lost.
    Moves,
    /// The workspace ends. Offered only when the server was started with `--allow-commit`.
    Ends,
}

struct Arg {
    name: &'static str,
    takes: Takes,
    required: bool,
    about: &'static str,
    place: Place,
}

/// What kind of value an argument takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Takes {
    Text,
    /// A whole number, zero or more.
    Count,
    /// A number of seconds, more than zero.
    Seconds,
    Switch,
    Texts,
    OneOf(&'static [&'static str]),
}

/// Where an argument goes when the tool is a verb of the command line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// Nowhere. The tool does its own work with it.
    Own,
    /// It is an argument of the verb.
    Word,
    /// It is this option of the verb.
    Flag(&'static str),
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "exec",
        title: "Run a command",
        about: "Run a line of shell (bash) as one step and return what it printed. The line starts where the last one ended: the working directory and the exported variables carry over, and nothing else does. The files it changes are changed in the workspace only, and the real directory stays as it is. The command reads nothing from standard input, and a process it leaves running is killed when the line ends. Long output comes back with its middle left out, and `output` reads the rest.",
        args: &[
            Arg { name: "command", takes: Takes::Text, required: true, about: "The line to run, as you would type it in a shell.", place: Place::Own },
            Arg { name: "timeout_seconds", takes: Takes::Seconds, required: false, about: "Stop the command after this long. Left out, the server's own limit applies.", place: Place::Own },
            Arg { name: "atomic", takes: Takes::Switch, required: false, about: "Keep what the command changed only if it exits with status 0.", place: Place::Own },
        ],
        effect: Effect::Runs,
        does: Does::Own(exec),
    },
    Tool {
        name: "race",
        title: "Try several lines at once",
        about: "Try several ways of doing one thing at the same time, and keep the first that works. Each line in `commands` runs in a lane of its own, as `exec` would run it. Every lane starts from the current state, and no lane sees what another changes. When a lane's line has ended, `judge` runs in that lane, and exit status 0 says that the lane passes. The first lane that passes becomes the next step, and the other lanes are stopped. If none passes, nothing changes. What the judge itself changes is dropped. Each line and each run of the judge is a step, which `output` and `diff` can look at afterwards.",
        args: &[
            Arg { name: "commands", takes: Takes::Texts, required: true, about: "One line of shell for each lane. Lane 1 runs the first.", place: Place::Own },
            Arg { name: "judge", takes: Takes::Text, required: false, about: "A line of shell that decides whether a lane passes, for example the one that runs the tests. Left out, a lane passes when its own line exits with status 0.", place: Place::Own },
            Arg { name: "timeout_seconds", takes: Takes::Seconds, required: false, about: "Stop a lane's line after this long, and the judge after as long again. Left out, the server's own limit applies.", place: Place::Own },
        ],
        effect: Effect::Runs,
        does: Does::Own(race),
    },
    Tool {
        name: "undo",
        title: "Take steps back",
        about: "Take back the last step, or the last few. Every file is again as it was before they ran. The steps stay in the log, and `redo` or `goto` brings them back.",
        args: &[Arg { name: "steps", takes: Takes::Count, required: false, about: "How many steps to take back. Left out, one.", place: Place::Word }],
        effect: Effect::Moves,
        does: Does::Verb,
    },
    Tool {
        name: "redo",
        title: "Bring steps back",
        about: "Bring back steps that `undo` took back.",
        args: &[Arg { name: "steps", takes: Takes::Count, required: false, about: "How many steps to bring back. Left out, one.", place: Place::Word }],
        effect: Effect::Moves,
        does: Does::Verb,
    },
    Tool {
        name: "goto",
        title: "Go to a step",
        about: "Make every file what it was right after a step, any step that `log` lists. Step 0 is the directory as it was when the workspace opened.",
        args: &[Arg { name: "step", takes: Takes::Count, required: true, about: "The number of the step.", place: Place::Word }],
        effect: Effect::Moves,
        does: Does::Verb,
    },
    Tool {
        name: "status",
        title: "Show the workspace",
        about: "Show which directory the workspace covers, which step it is at, and which paths a commit would write to the real directory.",
        args: &[],
        effect: Effect::Reads,
        does: Does::Verb,
    },
    Tool {
        name: "diff",
        title: "Show the changes",
        about: "Show changes as a patch. Without `step`, everything a commit would write to the real directory. With it, what that one step changed.",
        args: &[
            Arg { name: "step", takes: Takes::Count, required: false, about: "Show what this one step changed.", place: Place::Flag("--step") },
            Arg { name: "paths", takes: Takes::Texts, required: false, about: "Show only these files, or what is under these directories. A path that is not absolute starts where the shell is.", place: Place::Word },
            Arg { name: "summary", takes: Takes::Switch, required: false, about: "List the changed paths without their content.", place: Place::Flag("--summary") },
        ],
        effect: Effect::Reads,
        does: Does::Verb,
    },
    Tool {
        name: "log",
        title: "List the steps",
        about: "List the steps that led to the current one: the number of each, how it ended, how long it took, how many files it changed, and its command.",
        args: &[Arg { name: "all", takes: Takes::Switch, required: false, about: "Also list the steps that were undone.", place: Place::Flag("--all") }],
        effect: Effect::Reads,
        does: Does::Verb,
    },
    Tool {
        name: "output",
        title: "Read a step's output",
        about: "Read what the command of a step printed, by lines. Use it when `exec` left out the middle of long output.",
        args: &[
            Arg { name: "step", takes: Takes::Count, required: true, about: "The number of the step.", place: Place::Own },
            Arg { name: "stream", takes: Takes::OneOf(&["stdout", "stderr"]), required: false, about: "Which of the command's two outputs. Left out, stdout.", place: Place::Own },
            Arg { name: "start_line", takes: Takes::Count, required: false, about: "The first line to read, counted from 1. Left out, 1.", place: Place::Own },
            Arg { name: "line_count", takes: Takes::Count, required: false, about: "The most lines to return. Left out, as many as fit in one answer.", place: Place::Own },
            Arg { name: "contains", takes: Takes::Text, required: false, about: "Return only the lines that contain this text, each with its number in front.", place: Place::Own },
        ],
        effect: Effect::Reads,
        does: Does::Own(output),
    },
    Tool {
        name: "commit",
        title: "Write the changes for real",
        about: "Write the workspace's state to the real directory and end the workspace. It refuses when a real file changed after the step that replaced it had started.",
        args: &[Arg { name: "force", takes: Takes::Switch, required: false, about: "Write over real files that changed after the steps that replaced them.", place: Place::Flag("--force") }],
        effect: Effect::Ends,
        does: Does::Verb,
    },
    Tool {
        name: "discard",
        title: "Drop every change",
        about: "End the workspace and drop every change. The real directory stays as it is.",
        args: &[],
        effect: Effect::Ends,
        does: Does::Verb,
    },
];

/// The tools this server offers. The ones that end the workspace are the operator's to allow.
pub fn offered(may_end: bool) -> impl Iterator<Item = &'static Tool> {
    TOOLS
        .iter()
        .filter(move |tool| may_end || tool.effect != Effect::Ends)
}

/// What a tool answers with.
pub struct Reply {
    pub text: String,
    /// True when the tool did not do what was asked, or the command it ran failed.
    pub failed: bool,
}

impl Tool {
    /// The tool as the client is told about it. `host_network` and `shares` say what the
    /// workspace's policy lets a command reach outside of the workspace.
    pub fn describe(&self, host_network: bool, shares: bool) -> Json {
        let properties = self.args.iter().map(|arg| (arg.name, arg.schema()));
        let required: Vec<Json> = self
            .args
            .iter()
            .filter(|arg| arg.required)
            .map(|arg| arg.name.into())
            .collect();
        let schema = Json::object([
            ("type", "object".into()),
            ("properties", Json::object(properties)),
            ("required", required.into()),
            ("additionalProperties", false.into()),
        ]);
        // A hint that is left out counts as the worst case, so each one is spelled out.
        let reaches_out = self.effect == Effect::Runs && host_network;
        let destroys = match self.effect {
            Effect::Reads | Effect::Moves => false,
            Effect::Runs => host_network || shares,
            Effect::Ends => true,
        };
        let hints = Json::object([
            ("title", Json::from(self.title)),
            ("readOnlyHint", (self.effect == Effect::Reads).into()),
            ("destructiveHint", destroys.into()),
            ("idempotentHint", (self.effect == Effect::Reads).into()),
            ("openWorldHint", reaches_out.into()),
        ]);
        Json::object([
            ("name", self.name.into()),
            ("title", self.title.into()),
            ("description", self.about.into()),
            ("inputSchema", schema),
            ("annotations", hints),
        ])
    }

    /// Checks the arguments of a call and runs it. An `Err` is a call the tool could not
    /// make sense of. A reply that failed is a call it understood and could not carry out.
    pub fn call(
        &'static self,
        server: &mut Server,
        given: &Json,
    ) -> std::result::Result<Reply, String> {
        let args = Args::check(self, given)?;
        let reply = match self.does {
            Does::Verb => verb(server, &args),
            Does::Own(own) => own(server, &args),
        };
        Ok(reply.unwrap_or_else(|error| Reply {
            text: format!("{}\n", describe_error(&error)),
            failed: true,
        }))
    }
}

/// An error in the words that suit an agent, which has tools and no command line.
fn describe_error(error: &Error) -> String {
    match error.kind {
        Kind::NoWorkspace => "No workspace is open. Nothing has run yet, or the last workspace was committed or discarded. `exec` opens one.".to_string(),
        _ => error.message.clone(),
    }
}

impl Arg {
    fn schema(&self) -> Json {
        let mut fields: Vec<(&str, Json)> = match self.takes {
            Takes::Text => vec![("type", "string".into())],
            Takes::Count => vec![("type", "integer".into()), ("minimum", 0u64.into())],
            Takes::Seconds => vec![("type", "number".into()), ("exclusiveMinimum", 0u64.into())],
            Takes::Switch => vec![("type", "boolean".into())],
            Takes::Texts => vec![
                ("type", "array".into()),
                ("items", Json::object([("type", Json::from("string"))])),
            ],
            Takes::OneOf(choices) => vec![
                ("type", "string".into()),
                (
                    "enum",
                    choices
                        .iter()
                        .map(|choice| Json::from(*choice))
                        .collect::<Vec<_>>()
                        .into(),
                ),
            ],
        };
        fields.push(("description", self.about.into()));
        Json::object(fields)
    }

    /// Says what is wrong with a value, if anything is.
    fn check(&self, value: &Json) -> std::result::Result<(), String> {
        let fits = match self.takes {
            Takes::Text => value.as_str().is_some(),
            Takes::Count => value.as_u64().is_some(),
            // A year is far more than any command gets, and still a duration that can be kept.
            Takes::Seconds => value
                .as_f64()
                .is_some_and(|seconds| seconds > 0.0 && seconds <= 31_536_000.0),
            Takes::Switch => value.as_bool().is_some(),
            Takes::Texts => value
                .as_array()
                .is_some_and(|items| items.iter().all(|item| item.as_str().is_some())),
            Takes::OneOf(choices) => value.as_str().is_some_and(|text| choices.contains(&text)),
        };
        if fits {
            return Ok(());
        }
        let wanted = match self.takes {
            Takes::Text => "a string".to_string(),
            Takes::Count => "a whole number, zero or more".to_string(),
            Takes::Seconds => {
                "a number of seconds, more than zero and no more than a year".to_string()
            }
            Takes::Switch => "true or false".to_string(),
            Takes::Texts => "a list of strings".to_string(),
            Takes::OneOf(choices) => format!("one of {}", choices.join(", ")),
        };
        Err(format!(
            "`{}` must be {wanted}, and it is {value}",
            self.name
        ))
    }
}

/// The arguments of one call, checked against the tool's table entry.
pub struct Args<'a> {
    tool: &'static Tool,
    given: &'a [(String, Json)],
}

impl<'a> Args<'a> {
    fn check(tool: &'static Tool, given: &'a Json) -> std::result::Result<Args<'a>, String> {
        let given: &[(String, Json)] = match given {
            Json::Object(fields) => fields,
            Json::Null => &[],
            other => {
                return Err(format!(
                    "the arguments of `{}` must be an object, and they are {other}",
                    tool.name
                ))
            }
        };
        for (name, value) in given {
            let Some(arg) = tool.args.iter().find(|arg| arg.name == name) else {
                let known: Vec<&str> = tool.args.iter().map(|arg| arg.name).collect();
                let takes = if known.is_empty() {
                    "It takes none.".to_string()
                } else {
                    format!("It takes {}.", known.join(", "))
                };
                return Err(format!("`{}` has no argument `{name}`. {takes}", tool.name));
            };
            // A model that has nothing to say about an optional argument may send null.
            if !value.is_null() {
                arg.check(value)?;
            }
        }
        let args = Args { tool, given };
        match tool
            .args
            .iter()
            .find(|arg| arg.required && args.get(arg.name).is_none())
        {
            Some(missing) => Err(format!(
                "`{}` needs the argument `{}`: {}",
                tool.name, missing.name, missing.about
            )),
            None => Ok(args),
        }
    }

    fn get(&self, name: &str) -> Option<&'a Json> {
        self.given
            .iter()
            .rev()
            .find(|(given, value)| given == name && !value.is_null())
            .map(|(_, value)| value)
    }

    fn text(&self, name: &str) -> Option<&'a str> {
        self.get(name).and_then(Json::as_str)
    }

    fn count(&self, name: &str) -> Option<usize> {
        self.get(name)
            .and_then(Json::as_u64)
            .map(|count| count as usize)
    }

    fn switch(&self, name: &str) -> bool {
        self.get(name).and_then(Json::as_bool).unwrap_or(false)
    }

    /// The call as the words of the command line: the verb, its options, its arguments.
    fn words(&self) -> Vec<String> {
        // An argument that starts with a dash would be read as an option. It can only be a
        // path, and `./` in front leaves a path what it is.
        let word = |value: &Json| match value {
            Json::Str(text) if text.starts_with('-') => format!("./{text}"),
            Json::Str(text) => text.clone(),
            other => other.to_string(),
        };
        let mut words = vec![self.tool.name.to_string()];
        let mut plain = Vec::new();
        for arg in self.tool.args {
            match (arg.place, self.get(arg.name)) {
                (Place::Flag(flag), Some(Json::Bool(true))) => words.push(flag.to_string()),
                (Place::Flag(_), Some(Json::Bool(false))) => {}
                (Place::Flag(flag), Some(value)) => words.push(format!("{flag}={}", word(value))),
                (Place::Word, Some(Json::Array(items))) => plain.extend(items.iter().map(word)),
                (Place::Word, Some(value)) => plain.push(word(value)),
                (Place::Own, _) | (_, None) => {}
            }
        }
        words.extend(plain);
        words
    }
}

/// Calls the verb of the command line that the tool is named after.
fn verb(server: &mut Server, args: &Args) -> Result<Reply> {
    let workspace = server.open_workspace()?;
    let tree = workspace.load()?;
    let dir = PathBuf::from(tree.shell(tree.head(&server.options.head)?).cwd);
    let within = Within {
        workspace: &workspace,
        dir: &dir,
        head: &server.options.head,
    };
    let mut text = String::new();
    match cli::call_within(&within, &args.words(), &mut text) {
        Ok(status) => Ok(Reply {
            text,
            failed: status != 0,
        }),
        // What the verb said before it failed is part of the answer.
        Err(error) => Ok(Reply {
            text: format!("{text}{}\n", describe_error(&error)),
            failed: true,
        }),
    }
}

fn exec(server: &mut Server, args: &Args) -> Result<Reply> {
    let line = args.text("command").unwrap_or_default();
    if line.trim().is_empty() {
        return Err(Error::new(
            Kind::Usage,
            "`command` is empty, so there is nothing to run",
        ));
    }
    let limit = args
        .get("timeout_seconds")
        .and_then(Json::as_f64)
        .map_or(server.options.timeout, Duration::from_secs_f64);
    let (workspace, opened) = server.workspace_to_run_in()?;
    let request = StepRequest {
        head: server.options.head.clone(),
        program: Program::Shell(line.to_string()),
        cwd: None,
        caller_dir: Some(server.options.dir.clone()),
        io: Io::Recorded { echo: false },
        caller: Some(&mut server.wire),
        timeout: Some(limit),
        keep: Keep::atomic(args.switch("atomic")),
        env: Vec::new(),
    };
    let report = step::step(&workspace, request).inspect_err(|_| {
        // An empty workspace that nobody asked for is not left behind.
        if opened && ops::drop_unused(&workspace) {
            eprintln!(
                "pirca: nothing ran, so the workspace on {} was closed again.",
                workspace.root.display()
            );
        }
    })?;
    if let Exit::Interrupted(signal) = report.exit {
        // When it was not the client that called the command off, pirca itself was told
        // to stop, and it does once this call is answered.
        if server.wire.called_off() != Some(signal) {
            server.stopped_by = Some(signal);
        }
    }

    let mut text = String::new();
    if let Some(captured) = &report.output {
        for stream in [&captured.stdout, &captured.stderr] {
            let bounded = stream
                .bounded(MAX_OUTPUT, report.number, Reader::Agent)
                .context(|| format!("reading {}", stream.path.display()))?;
            if bounded.text.is_empty() {
                continue;
            }
            if stream.channel == Channel::Stderr {
                text.push_str("[pirca: standard error]\n");
            }
            text.push_str(&bounded.text);
            if !text.ends_with('\n') {
                text.push('\n');
            }
        }
    }
    let mut note = cli::step_outcome(&report);
    if report.layer.is_some() {
        match changed(&workspace, report.number) {
            Ok(paths) if paths.is_empty() => note.push('.'),
            Ok(paths) => note.push_str(&format!(": {paths}.")),
            Err(error) => note.push_str(&format!(". Which paths could not be told: {error}.")),
        }
    } else {
        note.push('.');
    }
    if report.exit == Exit::TimedOut {
        note.push_str(&format!(
            " The limit was {}, and `timeout_seconds` sets another.",
            show::duration(limit.as_millis() as u64)
        ));
    }
    if report.cwd != report.started_in {
        note.push_str(&format!(" The shell is now in {}.", report.cwd));
    }
    text.push_str(&format!("[pirca: {note}]\n"));
    Ok(Reply {
        text,
        failed: !report.exit.succeeded(),
    })
}

fn race(server: &mut Server, args: &Args) -> Result<Reply> {
    let commands: Vec<String> = args
        .get("commands")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(Json::as_str)
        .map(str::to_string)
        .collect();
    let lanes = commands.len();
    let lines = RaceLines::new(commands, args.text("judge").map(str::to_string))?;
    let limit = args
        .get("timeout_seconds")
        .and_then(Json::as_f64)
        .map_or(server.options.timeout, Duration::from_secs_f64);
    let (workspace, opened) = server.workspace_to_run_in()?;
    let head = server.options.head.clone();
    let request = RaceRequest {
        head: head.clone(),
        lines,
        timeout: Some(limit),
        caller_dir: Some(server.options.dir.clone()),
        slots: server.store.dir().join("slots"),
        limits: server.options.limits,
    };

    let mut text = String::new();
    let mut tell = |progress: Progress| {
        if !matches!(progress, Progress::Started { .. }) {
            text.push_str(&format!(
                "{}\n",
                cli::progress_line(&progress, &head, lanes)
            ));
        }
    };
    let raced = race::race(&workspace, &request, Some(&mut server.wire), &mut tell);
    // A race in which no line ran has left nothing in a workspace that it opened itself.
    if opened && ops::drop_unused(&workspace) {
        eprintln!(
            "pirca: nothing ran, so the workspace on {} was closed again.",
            workspace.root.display()
        );
    }
    let report = raced?;
    if let Some(signal) = report.interrupted {
        // When it was not the client that called the race off, pirca itself was told to
        // stop, and it does once this call is answered.
        if server.wire.called_off() != Some(signal) {
            server.stopped_by = Some(signal);
        }
    }

    let note = match (report.winner, report.interrupted) {
        (Some((lane, step)), _) => {
            let wrote = match changed(&workspace, step) {
                Ok(paths) if paths.is_empty() => "It changed no file.".to_string(),
                Ok(paths) => format!("It changed {paths}."),
                Err(error) => format!("Which paths it changed could not be told: {error}."),
            };
            format!("lane {lane} won after {}. Its line is step {step}, and the workspace is there now. {wrote}", show::duration(report.wall_ms))
        }
        (None, Some(signal)) => format!("the race was stopped by signal {signal}, so the workspace stays at step {}.", report.from),
        (None, None) => format!("no lane passed, so the workspace stays at step {}. `output` reads what a line or the judge printed, by its step. `goto` takes a lane's step all the same.", report.from),
    };
    text.push_str(&format!("[pirca: {note}]\n"));
    Ok(Reply {
        text,
        failed: report.winner.is_none(),
    })
}

/// How many of the paths that a step changed the answer to `exec` names.
const PATHS_NAMED: usize = 6;

/// The paths a step changed, the first few by name: `A new.txt, M notes.txt and 3 more`.
/// A plain shell cannot say this about a command. Here every command is told what it
/// touched, and so is the agent that ran it.
fn changed(workspace: &Workspace, step: usize) -> Result<String> {
    let tree = workspace.load()?;
    let changes = diff::changes(workspace, &tree, Span::Step(step), &[])?;
    let named: Vec<String> = changes
        .iter()
        .take(PATHS_NAMED)
        .map(|change| {
            format!(
                "{} {}",
                change.letter(),
                diff::quoted("", Path::new(&change.path))
            )
        })
        .collect();
    let more = match changes.len().saturating_sub(PATHS_NAMED) {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    Ok(format!("{}{more}", named.join(", ")))
}

fn output(server: &mut Server, args: &Args) -> Result<Reply> {
    let workspace = server.open_workspace()?;
    let tree = workspace.load()?;
    let number = args.count("step").unwrap_or_default();
    let step = tree
        .nodes
        .get(number)
        .and_then(|node| node.step.as_ref())
        .ok_or_else(|| {
            Error::new(
                Kind::Usage,
                format!(
                    "there is no step {number}. Steps go from 1 to {}.",
                    tree.nodes.len() - 1
                ),
            )
        })?;
    let recorded = step.output.as_ref().ok_or_else(|| {
        Error::new(
            Kind::Usage,
            format!("step {number} ran attached to a terminal, so its output was not recorded."),
        )
    })?;
    let (channel, total) = match args.text("stream") {
        Some("stderr") => (Channel::Stderr, recorded.stderr_bytes),
        _ => (Channel::Stdout, recorded.stdout_bytes),
    };
    let stream = capture::recorded(&workspace.out_dir(), &recorded.id, channel, total)
        .context(|| format!("reading the {} of step {number}", channel.name()))?;
    let lines = Lines {
        first: args.count("start_line").unwrap_or(1).max(1),
        count: args.count("line_count"),
        containing: args.text("contains"),
    };
    let excerpt = stream
        .excerpt(&lines, MAX_OUTPUT)
        .context(|| format!("reading {}", stream.path.display()))?;

    let of = format!("the {} of step {number}", channel.name());
    let in_all = show::count(excerpt.lines as u64, "line", "lines");
    let mut note = match (excerpt.shown, lines.containing) {
        (None, None) if excerpt.lines == 0 => {
            format!("step {number} wrote nothing to {}.", channel.name())
        }
        (None, None) => format!(
            "{of} has {in_all}, and line {} is past the last.",
            lines.first
        ),
        (None, Some(wanted)) => format!(
            "none of the lines of {of} from line {} on contains {wanted:?}. It has {in_all}.",
            lines.first
        ),
        (Some(shown), None) => format!(
            "lines {} to {} of {of}, which has {in_all}.",
            shown.first, shown.last
        ),
        (Some(shown), Some(wanted)) => format!(
            "{} of the {} of {of} that contain {wanted:?}, from line {} on. It has {in_all}.",
            shown.count,
            show::count(excerpt.fitting as u64, "line", "lines"),
            lines.first
        ),
    };
    if let Some(shown) = excerpt.shown.filter(|shown| excerpt.fitting > shown.count) {
        note.push_str(&format!(
            " `start_line` {} goes on from here.",
            shown.last + 1
        ));
    }
    if let Some(cut) = excerpt.cut {
        note.push_str(&format!(
            " Line {cut} is longer than one answer can be, and its end is left out."
        ));
    }
    if stream.total > stream.stored {
        note.push_str(&format!(
            " The command wrote {}, and only the first {} were stored.",
            show::bytes(stream.total),
            show::bytes(stream.stored)
        ));
    }
    Ok(Reply {
        text: format!("{}[pirca: {note}]\n", excerpt.text),
        failed: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> &'static Tool {
        TOOLS.iter().find(|tool| tool.name == name).unwrap()
    }

    fn words(name: &str, arguments: &str) -> std::result::Result<Vec<String>, String> {
        let given = Json::parse(arguments).unwrap();
        Args::check(tool(name), &given).map(|args| args.words())
    }

    /// The table says which option of a verb an argument becomes. The verb has to have it.
    #[test]
    fn every_tool_that_is_a_verb_names_options_the_verb_has() {
        for tool in TOOLS {
            let is_verb = matches!(tool.does, Does::Verb);
            assert!(
                !is_verb || cli::verbs_within().any(|(name, ..)| name == tool.name),
                "there is no verb {} that can be called from within",
                tool.name
            );
            for arg in tool.args {
                match arg.place {
                    Place::Flag(flag) => {
                        let takes_value = cli::option_of(tool.name, flag).unwrap_or_else(|| {
                            panic!("`pirca {}` has no option {flag}", tool.name)
                        });
                        assert_eq!(
                            takes_value,
                            arg.takes != Takes::Switch,
                            "{} {flag}",
                            tool.name
                        );
                    }
                    Place::Word => assert!(
                        is_verb,
                        "{} is not a verb, so `{}` is no argument of one",
                        tool.name, arg.name
                    ),
                    Place::Own => assert!(
                        !is_verb,
                        "the verb {} would never see `{}`",
                        tool.name, arg.name
                    ),
                }
            }
        }
    }

    #[test]
    fn arguments_become_the_words_of_the_command_line() {
        assert_eq!(words("undo", "{}").unwrap(), ["undo"]);
        assert_eq!(words("undo", r#"{"steps":3}"#).unwrap(), ["undo", "3"]);
        assert_eq!(words("goto", r#"{"step":0}"#).unwrap(), ["goto", "0"]);
        assert_eq!(words("log", r#"{"all":true}"#).unwrap(), ["log", "--all"]);
        assert_eq!(words("log", r#"{"all":false}"#).unwrap(), ["log"]);
        assert_eq!(
            words(
                "diff",
                r#"{"paths":["src","-odd name"],"summary":true,"step":2}"#
            )
            .unwrap(),
            ["diff", "--step=2", "--summary", "src", "./-odd name"]
        );
        // Arguments that were left out, as nothing or as null, are the same thing.
        assert_eq!(
            words("diff", r#"{"step":null,"paths":null}"#).unwrap(),
            ["diff"]
        );
        assert_eq!(
            Args::check(tool("status"), &Json::Null)
                .map(|args| args.words())
                .unwrap(),
            ["status"]
        );
    }

    #[test]
    fn a_call_with_the_wrong_arguments_is_told_what_is_wrong() {
        let said = |name, arguments| words(name, arguments).unwrap_err();
        assert_eq!(
            said("goto", "{}"),
            "`goto` needs the argument `step`: The number of the step."
        );
        assert_eq!(
            said("goto", r#"{"step":null}"#),
            "`goto` needs the argument `step`: The number of the step."
        );
        assert_eq!(
            said("goto", r#"{"step":"2"}"#),
            "`step` must be a whole number, zero or more, and it is \"2\""
        );
        assert_eq!(
            said("undo", r#"{"steps":-1}"#),
            "`steps` must be a whole number, zero or more, and it is -1"
        );
        assert_eq!(
            said("undo", r#"{"count":2}"#),
            "`undo` has no argument `count`. It takes steps."
        );
        assert_eq!(
            said("status", r#"{"verbose":true}"#),
            "`status` has no argument `verbose`. It takes none."
        );
        assert_eq!(
            said("output", r#"{"step":1,"stream":"both"}"#),
            "`stream` must be one of stdout, stderr, and it is \"both\""
        );
        assert_eq!(said("exec", r#"{"command":"true","timeout_seconds":0}"#), "`timeout_seconds` must be a number of seconds, more than zero and no more than a year, and it is 0");
        assert_eq!(
            said("diff", r#"{"paths":"src"}"#),
            "`paths` must be a list of strings, and it is \"src\""
        );
        assert_eq!(
            said("diff", "[]"),
            "the arguments of `diff` must be an object, and they are []"
        );
    }

    #[test]
    fn the_tools_that_end_the_workspace_are_offered_only_when_allowed() {
        let names = |may_end| offered(may_end).map(|tool| tool.name).collect::<Vec<_>>();
        assert_eq!(
            names(false),
            ["exec", "race", "undo", "redo", "goto", "status", "diff", "log", "output"]
        );
        assert_eq!(
            names(true),
            [
                "exec", "race", "undo", "redo", "goto", "status", "diff", "log", "output",
                "commit", "discard"
            ]
        );
    }

    #[test]
    fn a_tool_is_described_with_a_schema_and_with_what_it_can_change() {
        let described = tool("goto").describe(false, false);
        assert_eq!(
            described.get("inputSchema").unwrap().to_string(),
            r#"{"type":"object","properties":{"step":{"type":"integer","minimum":0,"description":"The number of the step."}},"required":["step"],"additionalProperties":false}"#
        );
        let hint = |name: &str, host_network, shares, hint: &str| {
            tool(name)
                .describe(host_network, shares)
                .get("annotations")
                .and_then(|hints| hints.get(hint))
                .and_then(Json::as_bool)
                .unwrap()
        };
        assert!(hint("status", true, true, "readOnlyHint"));
        assert!(!hint("goto", true, true, "destructiveHint"));
        assert!(hint("commit", false, false, "destructiveHint"));
        // A command changes the workspace only, where every change can be taken back, unless
        // the operator let commands reach further.
        assert!(
            !hint("exec", false, false, "destructiveHint")
                && !hint("exec", false, false, "openWorldHint")
        );
        assert!(
            hint("exec", false, true, "destructiveHint")
                && !hint("exec", false, true, "openWorldHint")
        );
        assert!(
            hint("exec", true, false, "destructiveHint")
                && hint("exec", true, false, "openWorldHint")
        );
    }
}

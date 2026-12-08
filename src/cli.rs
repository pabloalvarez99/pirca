//! The command line: one table of verbs, one table of flags, and the functions they call.
//!
//! The help text and the argument parser are both derived from the two tables, so a verb or a
//! flag is declared in exactly one place.

use crate::error::{Error, Kind, Result};
use crate::jail;
use crate::json::Json;
use crate::mcp;
use crate::ops::admit::{Limits, Wait};
use crate::ops::capture::{self, Channel};
use crate::ops::diff::{Counts, Paint, Span};
use crate::ops::race::{Lane, Progress, RaceLines, RaceReport, RaceRequest, Ran, Verdict};
use crate::ops::replay::{self, ReplayRequest};
use crate::ops::step::Io;
use crate::ops::{self, commit, diff, nav, race, step, verify};
use crate::policy;
use crate::selftest;
use crate::shell;
use crate::show;
use crate::store::journal::{exit_to_json, LayerRef, Program};
use crate::store::tree::{Status, MAIN};
use crate::store::{now_ms, Store, Workspace};
use crate::sys;
use std::io::{IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// Adds a line to what a verb answers with.
macro_rules! say {
    ($out:expr) => {
        $out.push('\n')
    };
    ($out:expr, $($arg:tt)*) => {{
        $out.push_str(&format!($($arg)*));
        $out.push('\n');
    }};
}

struct Verb {
    name: &'static str,
    /// What follows the verb on the command line.
    synopsis: &'static str,
    about: &'static str,
    flags: &'static [&'static str],
    /// The first plain argument starts a command, and everything after it belongs to it.
    takes_command: bool,
    /// Does the work and returns the exit status. What the verb has to say goes into the
    /// text, which the caller prints or hands on. Only the verbs that pass a command's own
    /// output through write to standard output themselves.
    call: fn(&Invocation, &mut String) -> Result<i32>,
}

/// A `pirca shell` that a verb was typed in. It settles what a verb otherwise takes from the
/// process it runs in: which workspace is meant, where relative paths start, and which head
/// is meant when none is named.
pub struct Within<'a> {
    pub workspace: &'a Workspace,
    /// The directory the shell is in.
    pub dir: &'a Path,
    pub head: &'a str,
}

/// Verbs that are not called from within the shell or by the MCP server. Both run a command
/// in their own way, and neither starts a second one of itself.
const NOT_WITHIN: &[&str] = &["run", "exec", "race", "replay", "shell", "mcp", "selftest"];

struct Flag {
    name: &'static str,
    /// The placeholder for its value, or `None` when it is a switch.
    value: Option<&'static str>,
    about: &'static str,
}

const OPENING: &[&str] = &["--root", "--net", "--ro", "--share", "--mask", "--env"];

const FLAGS: &[Flag] = &[
    Flag { name: "--root", value: Some("DIR"), about: "the directory a new workspace covers (default: the enclosing git repository, else the current directory)" },
    Flag { name: "--net", value: Some("none|host"), about: "what network a new workspace's commands get (default: none)" },
    Flag { name: "--ro", value: Some("PATH"), about: "also show this host path, read-only (repeatable)" },
    Flag { name: "--share", value: Some("PATH"), about: "also show this host path, writable for real and outside the transaction (repeatable)" },
    Flag { name: "--mask", value: Some("PATH"), about: "hide this path inside the jail (repeatable)" },
    Flag { name: "--env", value: Some("NAME[=VALUE]"), about: "pass a variable from your environment, or set one (repeatable)" },
    Flag { name: "--head", value: Some("NAME"), about: "the head to act on (default: main)" },
    Flag { name: "--timeout", value: Some("SECONDS"), about: "stop the command after this long" },
    Flag { name: "--atomic", value: None, about: "keep the command's changes only if it exits with status 0" },
    Flag { name: "--at", value: Some("STEP"), about: "the step to start from (default: where the head is)" },
    Flag { name: "--all", value: None, about: "show every state, not only the ones behind the head" },
    Flag { name: "--step", value: Some("STEP"), about: "show what this one step changed, instead of everything a commit would write" },
    Flag { name: "--summary", value: None, about: "list the changed paths without their content" },
    Flag { name: "--force", value: None, about: "write over real files that changed after the steps that replaced them" },
    Flag { name: "--json", value: None, about: "print the result as one JSON object on standard output, with the command's output inside it" },
    Flag { name: "--max-output", value: Some("BYTES"), about: "with --json, how much of each output stream to include (default 16384)" },
    Flag { name: "--allow-commit", value: None, about: "let the agent end the workspace itself, with the tools `commit` and `discard`" },
    Flag { name: "--lanes", value: Some("N"), about: "how many lanes run the line at once (default 2). `-n N` says the same" },
    Flag { name: "--judge", value: Some("LINE"), about: "a line that runs after each lane's own and says, by its exit status, whether the lane passes" },
    Flag { name: "--max-load", value: Some("LOAD"), about: "start one more lane of a race only while the load average is under this (default: the number of processors). `none` sets no limit" },
];

/// Short spellings of flags.
const SHORT: &[(&str, &str)] = &[("-n", "--lanes")];

const VERBS: &[Verb] = &[
    Verb {
        name: "run",
        synopsis: "[options] [--] COMMAND [ARG...]",
        about: "Run a command in the jail as one step, attached to your terminal",
        flags: &[
            "--root",
            "--net",
            "--ro",
            "--share",
            "--mask",
            "--env",
            "--head",
            "--timeout",
            "--atomic",
        ],
        takes_command: true,
        call: run,
    },
    Verb {
        name: "exec",
        synopsis: "[options] [--] LINE | COMMAND ARG...",
        about: "Run a shell line as one step, where the last one left off, and record its output",
        flags: &[
            "--root",
            "--net",
            "--ro",
            "--share",
            "--mask",
            "--env",
            "--head",
            "--timeout",
            "--atomic",
            "--json",
            "--max-output",
        ],
        takes_command: true,
        call: exec,
    },
    Verb {
        name: "race",
        synopsis: "[options] [--] LINE | COMMAND ARG...",
        about: "Run a shell line in several lanes at once, and keep the first lane that passes",
        flags: &[
            "--root",
            "--net",
            "--ro",
            "--share",
            "--mask",
            "--env",
            "--head",
            "--timeout",
            "--lanes",
            "--judge",
            "--max-load",
            "--json",
        ],
        takes_command: true,
        call: run_race,
    },
    Verb {
        name: "shell",
        synopsis: "[options]",
        about: "Open a prompt where every line is a step and `:undo` takes the last one back",
        flags: &[
            "--root",
            "--net",
            "--ro",
            "--share",
            "--mask",
            "--env",
            "--head",
            "--timeout",
        ],
        takes_command: false,
        call: open_shell,
    },
    Verb {
        name: "mcp",
        synopsis: "[options]",
        about:
            "Serve an agent's client over the Model Context Protocol, on standard input and output",
        flags: &[
            "--root",
            "--net",
            "--ro",
            "--share",
            "--mask",
            "--env",
            "--head",
            "--timeout",
            "--max-load",
            "--allow-commit",
        ],
        takes_command: false,
        call: serve_agent,
    },
    Verb {
        name: "output",
        synopsis: "STEP",
        about: "Print what the command of a step printed",
        flags: &[],
        takes_command: false,
        call: output,
    },
    Verb {
        name: "status",
        synopsis: "",
        about: "Show the workspace that covers this directory and what a commit would write",
        flags: &["--head"],
        takes_command: false,
        call: status,
    },
    Verb {
        name: "diff",
        synopsis: "[--step STEP] [--summary] [PATH...]",
        about: "Show the changes as a patch",
        flags: &["--head", "--step", "--summary"],
        takes_command: false,
        call: show_diff,
    },
    Verb {
        name: "commit",
        synopsis: "[--force]",
        about: "Write the head's state to the real directory and end the workspace",
        flags: &["--head", "--force"],
        takes_command: false,
        call: commit_head,
    },
    Verb {
        name: "log",
        synopsis: "[--all]",
        about: "List the steps behind the head",
        flags: &["--head", "--all"],
        takes_command: false,
        call: log,
    },
    Verb {
        name: "undo",
        synopsis: "[N]",
        about: "Move the head back N steps (default 1)",
        flags: &["--head"],
        takes_command: false,
        call: undo,
    },
    Verb {
        name: "redo",
        synopsis: "[N]",
        about: "Bring back N steps that the head went back from (default 1)",
        flags: &["--head"],
        takes_command: false,
        call: redo,
    },
    Verb {
        name: "goto",
        synopsis: "STEP",
        about: "Point the head at any step",
        flags: &["--head"],
        takes_command: false,
        call: goto,
    },
    Verb {
        name: "fork",
        synopsis: "NAME [--at STEP]",
        about: "Create a second head that shares everything so far",
        flags: &["--head", "--at"],
        takes_command: false,
        call: fork,
    },
    Verb {
        name: "heads",
        synopsis: "",
        about: "List the heads and what runs on them",
        flags: &[],
        takes_command: false,
        call: heads,
    },
    Verb {
        name: "drop",
        synopsis: "NAME",
        about: "Remove a head",
        flags: &[],
        takes_command: false,
        call: drop_head,
    },
    Verb {
        name: "policy",
        synopsis: "",
        about: "Show what commands in this workspace can see and reach",
        flags: &[],
        takes_command: false,
        call: show_policy,
    },
    Verb {
        name: "replay",
        synopsis: "[STEP...]",
        about: "Run steps again on the states they ran on, and say which change the same files",
        flags: &["--head", "--timeout"],
        takes_command: false,
        call: run_again,
    },
    Verb {
        name: "verify",
        synopsis: "",
        about: "Read every layer again and compare it with what the journal recorded",
        flags: &["--head"],
        takes_command: false,
        call: check,
    },
    Verb {
        name: "discard",
        synopsis: "[--force]",
        about: "End the workspace and drop every change",
        flags: &["--force"],
        takes_command: false,
        call: discard,
    },
    Verb {
        name: "ls",
        synopsis: "",
        about: "List every open workspace",
        flags: &[],
        takes_command: false,
        call: list,
    },
    Verb {
        name: "selftest",
        synopsis: "",
        about: "Try, from inside a jail on this machine, what a jail is there to refuse",
        flags: &[],
        takes_command: false,
        call: test_the_jail,
    },
];

/// The arguments of one verb, parsed.
struct Invocation<'a> {
    flags: Vec<(&'static str, String)>,
    plain: Vec<String>,
    command: Vec<String>,
    /// The shell the verb was typed in, when it was typed in one.
    within: Option<&'a Within<'a>>,
}

impl<'a> Invocation<'a> {
    fn parse(
        verb: &Verb,
        args: &[String],
        within: Option<&'a Within<'a>>,
    ) -> Result<Invocation<'a>> {
        let mut invocation = Invocation {
            flags: Vec::new(),
            plain: Vec::new(),
            command: Vec::new(),
            within,
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if arg == "--" {
                invocation.command.extend(args.cloned());
                break;
            }
            if !arg.starts_with('-') || arg == "-" {
                if verb.takes_command {
                    invocation.command.push(arg.clone());
                    invocation.command.extend(args.cloned());
                    break;
                }
                invocation.plain.push(arg.clone());
                continue;
            }
            let (name, inline) = match arg.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (arg.as_str(), None),
            };
            let name = SHORT
                .iter()
                .find(|(short, _)| *short == name)
                .map_or(name, |(_, long)| long);
            let flag = FLAGS
                .iter()
                .find(|flag| flag.name == name && verb.flags.contains(&flag.name))
                .ok_or_else(|| {
                    Error::new(
                        Kind::Usage,
                        format!(
                            "`pirca {}` has no option {name}. See `pirca help {}`.",
                            verb.name, verb.name
                        ),
                    )
                })?;
            let value = match (flag.value, inline) {
                (None, None) => String::new(),
                (None, Some(_)) => {
                    return Err(Error::new(Kind::Usage, format!("{name} takes no value")))
                }
                (Some(_), Some(value)) => value,
                (Some(placeholder), None) => args.next().cloned().ok_or_else(|| {
                    Error::new(
                        Kind::Usage,
                        format!("{name} needs a value: {name} {placeholder}"),
                    )
                })?,
            };
            invocation.flags.push((flag.name, value));
        }
        Ok(invocation)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.flags
            .iter()
            .rev()
            .find(|(flag, _)| *flag == name)
            .map(|(_, value)| value.as_str())
    }

    fn values(&self, name: &str) -> Vec<PathBuf> {
        self.flags
            .iter()
            .filter(|(flag, _)| *flag == name)
            .map(|(_, value)| PathBuf::from(value))
            .collect()
    }

    fn has(&self, name: &str) -> bool {
        self.flags.iter().any(|(flag, _)| *flag == name)
    }

    fn head(&self) -> &str {
        self.value("--head")
            .or(self.within.map(|within| within.head))
            .unwrap_or(MAIN)
    }

    /// The open workspace the verb acts on.
    fn workspace(&self) -> Result<Workspace> {
        match self.within {
            Some(within) => Ok(within.workspace.clone()),
            None => ops::require(&Store::locate()?, &here()?),
        }
    }

    /// The directory that relative paths among the arguments start at.
    fn dir(&self) -> Result<PathBuf> {
        self.within
            .map_or_else(here, |within| Ok(within.dir.to_path_buf()))
    }

    fn number(&self, name: &str) -> Result<Option<usize>> {
        self.value(name)
            .map(|text| {
                text.parse()
                    .map_err(|_| Error::new(Kind::Usage, format!("{name} {text}: not a number")))
            })
            .transpose()
    }

    /// The one plain argument a verb takes, as a number, or `default` when it was left out.
    fn count(&self, default: usize) -> Result<usize> {
        match self.plain.as_slice() {
            [] => Ok(default),
            [text] => text
                .parse()
                .map_err(|_| Error::new(Kind::Usage, format!("{text}: not a number"))),
            _ => Err(Error::new(Kind::Usage, "too many arguments")),
        }
    }

    fn name(&self, what: &str) -> Result<&str> {
        match self.plain.as_slice() {
            [name] => Ok(name),
            _ => Err(Error::new(
                Kind::Usage,
                format!("expected one argument: {what}"),
            )),
        }
    }

    fn timeout(&self) -> Result<Option<Duration>> {
        let Some(text) = self.value("--timeout") else {
            return Ok(None);
        };
        let seconds: f64 = text
            .parse()
            .ok()
            .filter(|seconds: &f64| seconds.is_finite() && *seconds > 0.0)
            .ok_or_else(|| {
                Error::new(
                    Kind::Usage,
                    format!("--timeout {text}: not a positive number of seconds"),
                )
            })?;
        Ok(Some(Duration::from_secs_f64(seconds)))
    }

    fn policy_request(&self) -> Result<policy::Request> {
        let host_network = match self.value("--net") {
            None | Some("none") => false,
            Some("host") => true,
            Some(other) => {
                return Err(Error::new(
                    Kind::Usage,
                    format!("--net {other}: expected none or host"),
                ))
            }
        };
        Ok(policy::Request {
            host_network,
            read_only: self.values("--ro"),
            shared: self.values("--share"),
            masked: self.values("--mask"),
            env: self
                .flags
                .iter()
                .filter(|(flag, _)| *flag == "--env")
                .map(|(_, value)| value.clone())
                .collect(),
        })
    }
}

/// Runs pirca with the given arguments and returns its exit status.
pub fn main(args: &[String]) -> i32 {
    match dispatch(args) {
        Ok(status) => status,
        Err(error) => {
            eprintln!("pirca: {error}");
            error.exit_code()
        }
    }
}

fn dispatch(args: &[String]) -> Result<i32> {
    let Some(name) = args.first() else {
        print!("{}", help());
        return Ok(0);
    };
    match name.as_str() {
        "help" | "--help" | "-h" => {
            match args
                .get(1)
                .and_then(|name| VERBS.iter().find(|verb| verb.name == name))
            {
                Some(verb) => print!("{}", verb_help(verb)),
                None => print!("{}", help()),
            }
            return Ok(0);
        }
        // The half of `selftest` that runs inside its jail. It is not a verb for people.
        "selftest" if args.get(1).is_some_and(|arg| arg == "--inside") => {
            return Ok(selftest::inside(&args[2..]))
        }
        "version" | "--version" | "-V" => {
            println!("pirca {}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
        _ => {}
    }
    let verb = VERBS.iter().find(|verb| verb.name == name).ok_or_else(|| {
        Error::new(
            Kind::Usage,
            format!("there is no `pirca {name}`. See `pirca help`."),
        )
    })?;
    let rest = &args[1..];
    if rest
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--help" || arg == "-h")
        && !verb.takes_command
    {
        print!("{}", verb_help(verb));
        return Ok(0);
    }
    let invocation = Invocation::parse(verb, rest, None)?;
    reach_own_files()?;
    let mut said = String::new();
    let status = (verb.call)(&invocation, &mut said);
    print!("{said}");
    status
}

/// The verbs that can be typed inside `pirca shell`: name, arguments, what it does, options.
pub fn verbs_within() -> impl Iterator<
    Item = (
        &'static str,
        &'static str,
        &'static str,
        &'static [&'static str],
    ),
> {
    VERBS
        .iter()
        .filter(|verb| !NOT_WITHIN.contains(&verb.name))
        .map(|verb| (verb.name, verb.synopsis, verb.about, verb.flags))
}

/// Runs a verb for a caller that has settled which workspace is meant: `pirca shell`, where
/// the verb was typed after a colon, or the MCP server. `words` are the verb and its
/// arguments. What the verb has to say is added to `said`, also when it then fails.
pub fn call_within(within: &Within, words: &[String], said: &mut String) -> Result<i32> {
    let (name, rest) = words.split_first().ok_or_else(|| {
        Error::new(
            Kind::Usage,
            "a pirca command is missing after the colon. See `:help`.",
        )
    })?;
    if NOT_WITHIN.contains(&name.as_str()) {
        return Err(Error::new(Kind::Usage, format!("`{name}` is for the command line. Here, a line that does not start with a colon is run as a step.")));
    }
    let verb = VERBS
        .iter()
        .find(|verb| verb.name == name)
        .ok_or_else(|| Error::new(Kind::Usage, format!("there is no `:{name}`. See `:help`.")))?;
    if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
        said.push_str(&verb_help(verb));
        return Ok(0);
    }
    (verb.call)(&Invocation::parse(verb, rest, Some(within))?, said)
}

/// Commands leave files and directories with any mode they like, and some modes shut the
/// files' own owner out. pirca has to hash, compare, copy and delete them all the same. It
/// does not change modes to get in. It works from a user namespace of its own, where the
/// kernel lets it reach the caller's files whatever their modes say. Root already can.
fn reach_own_files() -> Result<()> {
    if sys::uid() == 0 {
        return Ok(());
    }
    sys::enter_user_namespace()
        .map_err(|error| jail::namespace_failure("create a user namespace", error))
}

pub fn help() -> String {
    let mut text = String::from(
        "pirca: a transactional shell for AI agents\n\n\
         Every command runs in a jail the kernel enforces, on a copy-on-write view of one\n\
         directory. Nothing reaches the real files until you commit.\n\n\
         Usage: pirca VERB [options]\n\n",
    );
    for verb in VERBS {
        text.push_str(&format!("  {:<9} {}\n", verb.name, verb.about));
    }
    text.push_str("\n`pirca help VERB` shows the options of one verb.\n");
    text
}

fn verb_help(verb: &Verb) -> String {
    let mut text = format!(
        "{}\n\nUsage: pirca {} {}\n",
        verb.about, verb.name, verb.synopsis
    );
    if !verb.flags.is_empty() {
        text.push_str("\nOptions:\n");
    }
    for flag in FLAGS.iter().filter(|flag| verb.flags.contains(&flag.name)) {
        let left = match flag.value {
            Some(placeholder) => format!("{} {placeholder}", flag.name),
            None => flag.name.to_string(),
        };
        text.push_str(&format!("  {left:<22} {}\n", flag.about));
    }
    if verb.flags.iter().any(|flag| OPENING.contains(flag)) {
        text.push_str("\nThe options from --root to --env apply only when this command opens a new workspace.\n");
    }
    if verb.flags.contains(&"--allow-commit") {
        text.push_str(&format!("\nWith --timeout, a command of the agent that names no limit of its own gets this one.\nWithout it, that limit is {} seconds.\n", mcp::DEFAULT_TIMEOUT.as_secs()));
    }
    if verb.flags.contains(&"--atomic") {
        text.push_str(
            "\nThe exit status is the command's own, or 128 plus the signal that ended it. It is\n\
             127 when the command is not found, 126 when it cannot be run, 2 for a mistake in the\n\
             arguments and 125 for any other failure of pirca itself.\n",
        );
    }
    if verb.flags.contains(&"--max-output") {
        text.push_str(
            "With --json the exit status is 0 whenever the step ran, and the object holds the\n\
             command's status. A failure of pirca itself is an object too, with its kind and\n\
             its message.\n",
        );
    }
    if verb.flags.contains(&"--judge") {
        text.push_str(
            "\nEvery lane starts from the head's state and runs the line with PIRCA_LANE set to its\n\
             number, from 1. Nothing a lane does reaches another lane. The first lane that passes\n\
             becomes the head's next step, and the others are stopped. What the judge changes is\n\
             dropped. Without --judge, a lane passes when its line exits with status 0.\n\
             --timeout limits the line, and the judge.\n\n\
             The exit status is 0 when a lane won, 1 when none did, and 128 plus the signal\n\
             when the race was stopped.\n\n\
             Over all races on this machine, as many lanes run at once as it has processors.\n\
             PIRCA_SLOTS sets another number. One of them runs whatever the load is.\n",
        );
    }
    text
}

/// Whether a verb has an option, and if so whether the option takes a value.
#[cfg(test)]
pub fn option_of(verb: &str, flag: &str) -> Option<bool> {
    let verb = VERBS.iter().find(|candidate| candidate.name == verb)?;
    FLAGS
        .iter()
        .find(|candidate| candidate.name == flag && verb.flags.contains(&candidate.name))
        .map(|flag| flag.value.is_some())
}

fn here() -> Result<PathBuf> {
    std::env::current_dir().map_err(|error| {
        Error::new(
            Kind::Io,
            format!("cannot read the current directory: {error}"),
        )
    })
}

// ───────────────────────────── verbs ─────────────────────────────

/// The workspace a `run`, an `exec` or a `shell` acts on, opened if there is none yet. The
/// second value says whether this call opened it.
fn workspace_for(invocation: &Invocation, cwd: &Path) -> Result<(Workspace, bool)> {
    let root = invocation.value("--root").map(Path::new);
    let (workspace, opened) =
        ops::find_or_open(&Store::locate()?, cwd, root, &invocation.policy_request()?)?;
    if opened {
        ops::announce(&workspace);
    }
    Ok((workspace, opened))
}

/// Runs a step for a verb that opens the workspace when there is none. If it did open it and
/// the command then could not run, the workspace is closed again: it would be an empty one
/// that nobody asked for.
fn step_in(
    workspace: &Workspace,
    opened: bool,
    request: step::StepRequest,
) -> Result<step::StepReport> {
    step::step(workspace, request).inspect_err(|_| {
        if opened && ops::drop_unused(workspace) {
            eprintln!(
                "pirca: nothing ran, so the workspace on {} was closed again.",
                workspace.root.display()
            );
        }
    })
}

fn run(invocation: &Invocation, _: &mut String) -> Result<i32> {
    if invocation.command.is_empty() {
        return Err(Error::new(
            Kind::Usage,
            "nothing to run. Usage: pirca run [options] COMMAND [ARG...]",
        ));
    }
    let cwd = here()?;
    let (workspace, opened) = workspace_for(invocation, &cwd)?;
    let cwd = if cwd.starts_with(&workspace.root) {
        cwd
    } else {
        workspace.root.clone()
    };
    let request = step::StepRequest {
        head: invocation.head().to_string(),
        program: Program::Argv(invocation.command.clone()),
        cwd: Some(cwd),
        caller_dir: None,
        io: Io::Terminal,
        caller: None,
        timeout: invocation.timeout()?,
        keep: step::Keep::atomic(invocation.has("--atomic")),
        env: Vec::new(),
    };
    let report = step_in(&workspace, opened, request)?;
    eprintln!("pirca: {}", step_summary(&report, &workspace.root));
    Ok(report.exit.status())
}

/// One argument as a shell word that means exactly that argument.
fn shell_word(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&byte));
    if plain {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// The shell line an `exec` or a `race` runs. One argument is a line, taken as written.
/// Several are a command and its arguments, and each is quoted so that the shell passes it
/// on unchanged.
fn shell_line(verb: &str, command: &[String]) -> Result<String> {
    match command {
        [] => Err(Error::new(
            Kind::Usage,
            format!("nothing to run. Usage: pirca {verb} [options] LINE"),
        )),
        [line] => Ok(line.clone()),
        words => Ok(words
            .iter()
            .map(|word| shell_word(word))
            .collect::<Vec<_>>()
            .join(" ")),
    }
}

const DEFAULT_MAX_OUTPUT: usize = 16 * 1024;

fn exec(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let json = invocation.has("--json");
    let ran: Result<i32> = (|| {
        let line = shell_line("exec", &invocation.command)?;
        let max_output = invocation
            .number("--max-output")?
            .unwrap_or(DEFAULT_MAX_OUTPUT);
        let here = here()?;
        let (workspace, opened) = workspace_for(invocation, &here)?;
        let request = step::StepRequest {
            head: invocation.head().to_string(),
            program: Program::Shell(line),
            cwd: None,
            caller_dir: Some(here),
            io: Io::Recorded { echo: !json },
            caller: None,
            timeout: invocation.timeout()?,
            keep: step::Keep::atomic(invocation.has("--atomic")),
            env: Vec::new(),
        };
        let report = step_in(&workspace, opened, request)?;
        if json {
            say!(out, "{}", report.to_json(max_output)?);
            return Ok(0);
        }
        eprintln!("pirca: {}", step_summary(&report, &workspace.root));
        Ok(report.exit.status())
    })();
    match ran {
        Err(error) if json => Ok(error_as_json(&error, out)),
        other => other,
    }
}

/// With --json the caller reads one object from standard output whatever happened, so an
/// error is one too. Returns the exit status that goes with it.
fn error_as_json(error: &Error, out: &mut String) -> i32 {
    say!(
        out,
        "{}",
        Json::object([(
            "error",
            Json::object([
                ("kind", error.kind.name().into()),
                ("message", error.message.as_str().into())
            ])
        )])
    );
    error.exit_code()
}

fn open_shell(invocation: &Invocation, _: &mut String) -> Result<i32> {
    if !invocation.plain.is_empty() {
        return Err(Error::new(
            Kind::Usage,
            "`pirca shell` takes no arguments. `pirca exec LINE` runs one line.",
        ));
    }
    let caller_dir = here()?;
    let (workspace, opened) = workspace_for(invocation, &caller_dir)?;
    shell::run(
        &workspace,
        shell::Options {
            head: invocation.head().to_string(),
            timeout: invocation.timeout()?,
            opened,
            caller_dir,
        },
    )
}

fn serve_agent(invocation: &Invocation, _: &mut String) -> Result<i32> {
    if !invocation.plain.is_empty() {
        return Err(Error::new(
            Kind::Usage,
            "`pirca mcp` takes no arguments. The agent's client sends what to run.",
        ));
    }
    mcp::serve(mcp::Options {
        head: invocation.head().to_string(),
        timeout: invocation.timeout()?.unwrap_or(mcp::DEFAULT_TIMEOUT),
        may_end: invocation.has("--allow-commit"),
        limits: race_limits(invocation)?,
        root: invocation.value("--root").map(PathBuf::from),
        policy: invocation.policy_request()?,
        dir: here()?,
    })
}

fn output(invocation: &Invocation, _: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let tree = workspace.load()?;
    let number: usize = invocation
        .name("the step number")?
        .parse()
        .map_err(|_| Error::new(Kind::Usage, "the step must be a number"))?;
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
    let recorded = step.output.as_ref().ok_or_else(|| Error::new(Kind::Usage, format!("step {number} ran attached to a terminal, so its output was not recorded. `pirca exec` records it.")))?;
    for (channel, total) in [
        (Channel::Stdout, recorded.stdout_bytes),
        (Channel::Stderr, recorded.stderr_bytes),
    ] {
        let path = capture::path(&workspace.out_dir(), &recorded.id, channel);
        let mut file = std::fs::File::open(&path).map_err(|error| {
            Error::new(Kind::Io, format!("opening {}: {error}", path.display()))
        })?;
        let mut to: Box<dyn Write> = match channel {
            Channel::Stdout => Box::new(std::io::stdout().lock()),
            Channel::Stderr => Box::new(std::io::stderr().lock()),
        };
        let (mut buffer, mut stored) = (vec![0u8; 64 * 1024], 0u64);
        loop {
            let count = file.read(&mut buffer).map_err(|error| {
                Error::new(Kind::Io, format!("reading {}: {error}", path.display()))
            })?;
            // A reader that stops early, such as `head`, is not an error.
            if count == 0 || to.write_all(&buffer[..count]).is_err() {
                break;
            }
            stored += count as u64;
        }
        let _ = to.flush();
        if file
            .metadata()
            .is_ok_and(|metadata| metadata.len() == stored)
            && stored < total
        {
            eprintln!(
                "pirca: the command wrote {} to {}, and only the first {} were stored.",
                show::bytes(total),
                channel.name(),
                show::bytes(stored)
            );
        }
    }
    Ok(0)
}

/// One line that says what a step did and that the real directory is as it was.
pub fn step_summary(report: &step::StepReport, root: &Path) -> String {
    format!("{}. {} is untouched.", step_outcome(report), root.display())
}

/// What a step's layer holds, in words.
fn changed(layer: Option<&LayerRef>) -> String {
    match layer.map(|layer| (layer.written, layer.deleted)) {
        None => "changed nothing".to_string(),
        Some((0, 0)) => "changed only directories".to_string(),
        Some((written, 0)) => format!("wrote {}", show::count(written, "file", "files")),
        Some((0, deleted)) => format!("deleted {}", show::count(deleted, "path", "paths")),
        Some((written, deleted)) => format!(
            "wrote {}, deleted {}",
            show::count(written, "file", "files"),
            show::count(deleted, "path", "paths")
        ),
    }
}

/// How a step ended and what it changed, without a full stop.
pub fn step_outcome(report: &step::StepReport) -> String {
    let did = if report.rolled_back {
        "its changes were dropped (--atomic)".to_string()
    } else {
        changed(report.layer.as_ref())
    };
    format!(
        "step {} {} after {}, {did}",
        report.number,
        show::exit(report.exit),
        show::duration(report.usage.wall_ms)
    )
}

/// What the lanes of races may use on this machine: as many slots as it has processors,
/// or as `PIRCA_SLOTS` says, and a load under the number of processors, or as `--max-load`
/// says.
fn race_limits(invocation: &Invocation) -> Result<Limits> {
    let processors = std::thread::available_parallelism().map_or(1, usize::from);
    let slots = match std::env::var("PIRCA_SLOTS") {
        Ok(text) => text
            .parse()
            .ok()
            .filter(|slots| *slots >= 1)
            .ok_or_else(|| {
                Error::new(
                    Kind::Usage,
                    format!("PIRCA_SLOTS={text}: not a number of slots, which is 1 or more"),
                )
            })?,
        Err(_) => processors,
    };
    let max_load = match invocation.value("--max-load") {
        None => Some(processors as f64),
        Some("none") => None,
        Some(text) => Some(
            text.parse()
                .ok()
                .filter(|load: &f64| load.is_finite() && *load >= 0.0)
                .ok_or_else(|| {
                    Error::new(
                        Kind::Usage,
                        format!("--max-load {text}: expected a load average, such as 8, or `none`"),
                    )
                })?,
        ),
    };
    Ok(Limits { slots, max_load })
}

/// One line about what happened in a race of `lanes` lanes on `head`.
pub fn progress_line(progress: &Progress, head: &str, lanes: usize) -> String {
    match progress {
        Progress::Started { from } => format!("{} race from step {from} of {head}.", show::count(lanes as u64, "lane", "lanes")),
        Progress::Waits { lane, wait: Wait::Slots { slots } } => format!("lane {lane} waits. Every slot of this machine is taken, and it has {slots}. PIRCA_SLOTS sets how many."),
        Progress::Waits { lane, wait: Wait::Load { load, limit, .. } } => {
            format!("lane {lane} waits. The load is {load:.1}, and only one lane runs while it is {limit} or more. --max-load sets that limit.")
        }
        Progress::Broke { lane, why } => format!("lane {lane}: {why}"),
        Progress::Ended(lane) => lane_line(lane),
    }
}

/// What is said about a lane that has ended.
pub fn lane_line(lane: &Lane) -> String {
    let ran = |what: &str, ran: &Ran| {
        // `show::exit` words an exit for a table. Two of them need a verb in a sentence.
        let was = if matches!(ran.exit, jail::Exit::Signal(_) | jail::Exit::Interrupted(_)) {
            "was "
        } else {
            ""
        };
        format!(
            "{what} {was}{} after {}",
            show::exit(ran.exit),
            show::duration(ran.wall_ms)
        )
    };
    let ended = match lane.verdict {
        Verdict::Passed => "passed".to_string(),
        Verdict::Failed => "failed".to_string(),
        Verdict::Stopped if lane.attempt.is_none() => "was stopped before it ran".to_string(),
        Verdict::Stopped => "was stopped".to_string(),
        Verdict::Broken(_) if lane.attempt.is_none() => "could not run".to_string(),
        Verdict::Broken(_) => "could not be judged".to_string(),
    };
    let mut line = format!("lane {} {ended}.", lane.number);
    if let Some(attempt) = &lane.attempt {
        line.push_str(&format!(
            " {} and {} (step {}).",
            ran("Its line", attempt),
            changed(attempt.layer.as_ref()),
            attempt.step
        ));
    }
    if let Some(judgment) = &lane.judgment {
        line.push_str(&format!(
            " {} (step {}).",
            ran("The judge", judgment),
            judgment.step
        ));
    }
    line
}

/// A race as one JSON object.
fn race_json(report: &RaceReport) -> Json {
    let ran = |ran: &Ran| {
        let (wrote, deleted) = ran
            .layer
            .as_ref()
            .map_or((0, 0), |layer| (layer.written, layer.deleted));
        Json::object([
            ("step", Json::from(ran.step as u64)),
            ("exit", exit_to_json(ran.exit)),
            ("status", Json::from(ran.exit.status() as i64)),
            ("wrote", wrote.into()),
            ("deleted", deleted.into()),
            ("wall_ms", ran.wall_ms.into()),
        ])
    };
    let lanes: Vec<Json> = report
        .lanes
        .iter()
        .map(|lane| {
            let verdict = match lane.verdict {
                Verdict::Passed => "passed",
                Verdict::Failed => "failed",
                Verdict::Stopped => "stopped",
                Verdict::Broken(_) => "broken",
            };
            Json::object([
                ("lane", Json::from(lane.number as u64)),
                ("verdict", verdict.into()),
                ("attempt", lane.attempt.as_ref().map_or(Json::Null, ran)),
                ("judgment", lane.judgment.as_ref().map_or(Json::Null, ran)),
            ])
        })
        .collect();
    Json::object([
        (
            "winner",
            report
                .winner
                .map_or(Json::Null, |(lane, _)| Json::from(lane as u64)),
        ),
        (
            "step",
            report
                .winner
                .map_or(Json::Null, |(_, step)| Json::from(step as u64)),
        ),
        ("from", Json::from(report.from as u64)),
        (
            "stopped_by_signal",
            report
                .interrupted
                .map_or(Json::Null, |signal| Json::from(signal as i64)),
        ),
        ("wall_ms", report.wall_ms.into()),
        ("lanes", lanes.into()),
    ])
}

fn run_race(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let json = invocation.has("--json");
    match race_lanes(invocation, json, out) {
        Err(error) if json => Ok(error_as_json(&error, out)),
        other => other,
    }
}

fn race_lanes(invocation: &Invocation, json: bool, out: &mut String) -> Result<i32> {
    let line = shell_line("race", &invocation.command)?;
    let lanes = invocation.number("--lanes")?.unwrap_or(2);
    let lines = RaceLines::same(line, lanes, invocation.value("--judge").map(str::to_string))?;
    let limits = race_limits(invocation)?;
    let here = here()?;
    let slots = Store::locate()?.dir().join("slots");
    let (workspace, opened) = workspace_for(invocation, &here)?;
    let head = invocation.head();
    let request = RaceRequest {
        head: head.to_string(),
        lines,
        timeout: invocation.timeout()?,
        caller_dir: Some(here),
        slots,
        limits,
    };

    let mut tell = |progress: Progress| {
        if !json {
            eprintln!("pirca: {}", progress_line(&progress, head, lanes));
        }
    };
    let raced = race::race(&workspace, &request, None, &mut tell);
    // A race in which no line ran has left nothing in a workspace that it opened itself.
    if opened && ops::drop_unused(&workspace) {
        eprintln!(
            "pirca: nothing ran, so the workspace on {} was closed again.",
            workspace.root.display()
        );
    }
    let report = raced?;

    if json {
        say!(out, "{}", race_json(&report));
    } else if let Some((lane, step)) = report.winner {
        say!(
            out,
            "lane {lane} won after {}.",
            show::duration(report.wall_ms)
        );
        report_move(
            &workspace,
            head,
            nav::Moved {
                from: report.from,
                to: step,
            },
            out,
        );
    } else if let Some(signal) = report.interrupted {
        say!(
            out,
            "the race was stopped by signal {signal}, so {head} stays at step {}.",
            report.from
        );
    } else {
        say!(out, "no lane passed, so {head} stays at step {}. `pirca log --all` lists what every lane did, and `pirca goto STEP` takes one of them all the same.", report.from);
    }
    Ok(
        match (&report.winner, report.interrupted, report.lanes.as_slice()) {
            (Some(_), _, _) => 0,
            (None, Some(signal), _) => 128 + signal,
            // When pirca could run no lane at all, its status says why, as it does for `exec`.
            (
                None,
                None,
                [Lane {
                    verdict: Verdict::Broken(sys::WaitStatus::Exited(status)),
                    ..
                }, rest @ ..],
            ) if rest
                .iter()
                .all(|lane| lane.verdict == Verdict::Broken(sys::WaitStatus::Exited(*status))) =>
            {
                *status
            }
            (None, None, _) => 1,
        },
    )
}

/// How many changed paths `status` lists before it points at `diff --summary`.
const STATUS_LINES: usize = 20;

fn status(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let tree = workspace.load()?;
    let head = tree.head(invocation.head())?;
    say!(out, "workspace  {}", workspace.root.display());
    say!(
        out,
        "opened     {}, {} since",
        show::ago(tree.nodes[0].at_ms, now_ms()),
        show::count(tree.nodes.len() as u64 - 1, "step", "steps")
    );
    for (name, at) in &tree.heads {
        let busy = workspace
            .head_activity(name)
            .map(|note| {
                format!(
                    ", running {}",
                    note.get("doing")
                        .map(|doing| doing.to_string())
                        .unwrap_or_default()
                )
            })
            .unwrap_or_default();
        say!(out, "head       {name} at step {at}{busy}");
    }
    say!(out);

    ops::require_layers(&workspace, &tree, head, None)?;
    let changes = diff::changes(&workspace, &tree, Span::Since(head), &[])?;
    let conflicts = commit::conflicts(&changes);
    let paint = Paint {
        color: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
    };
    let of_head = if tree.heads.len() > 1 {
        format!(" of {}", invocation.head())
    } else {
        String::new()
    };
    if changes.is_empty() {
        say!(out, "A commit{of_head} would write nothing.");
    } else {
        say!(
            out,
            "A commit{of_head} would write {}:",
            Counts::of(&changes).describe()
        );
        let conflicting: Vec<&Path> = conflicts
            .iter()
            .map(|change| change.path.as_path())
            .collect();
        for line in diff::summary(&changes[..changes.len().min(STATUS_LINES)], paint).lines() {
            say!(out, "  {line}");
        }
        if changes.len() > STATUS_LINES {
            say!(
                out,
                "  and {} more. `pirca diff --summary` lists them all.",
                changes.len() - STATUS_LINES
            );
        }
        if !conflicting.is_empty() {
            say!(
                out,
                "\n{} changed in {} after the step that replaced {} had started:",
                show::count(conflicting.len() as u64, "path", "paths"),
                workspace.root.display(),
                if conflicting.len() == 1 { "it" } else { "them" }
            );
            for path in conflicting.iter().take(STATUS_LINES) {
                say!(out, "  {}", path.display());
            }
            say!(
                out,
                "`pirca commit` will refuse to write over {}.",
                if conflicting.len() == 1 { "it" } else { "them" }
            );
        }
    }
    match &tree.status {
        Status::Committing(head) => say!(out, "\nA commit of head {head:?} was interrupted. `pirca commit --head {head}` finishes it. `pirca discard --force` gives up the rest and leaves what is written."),
        _ => say!(out, "Nothing has been written to {}.", workspace.root.display()),
    }
    Ok(0)
}

/// Turns the paths given on the command line into paths relative to the workspace root.
fn under_root(root: &Path, cwd: &Path, given: &[String]) -> Result<Vec<PathBuf>> {
    given
        .iter()
        .map(|text| {
            let mut full = PathBuf::new();
            for part in cwd.join(text).components() {
                match part {
                    Component::CurDir => {}
                    Component::ParentDir => {
                        full.pop();
                    }
                    other => full.push(other),
                }
            }
            full.strip_prefix(root).map(Path::to_path_buf).map_err(|_| {
                Error::new(
                    Kind::Usage,
                    format!("{text} is outside the workspace on {}", root.display()),
                )
            })
        })
        .collect()
}

fn show_diff(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let tree = workspace.load()?;
    let span = match invocation.number("--step")? {
        Some(step) if step == 0 || step >= tree.nodes.len() => {
            return Err(Error::new(
                Kind::Usage,
                format!(
                    "there is no step {step}. Steps go from 1 to {}.",
                    tree.nodes.len() - 1
                ),
            ))
        }
        Some(step) => Span::Step(step),
        None => Span::Since(tree.head(invocation.head())?),
    };
    let (Span::Step(state) | Span::Since(state)) = span;
    ops::require_layers(&workspace, &tree, state, None)?;
    let under = under_root(&workspace.root, &invocation.dir()?, &invocation.plain)?;
    let changes = diff::changes(&workspace, &tree, span, &under)?;
    let paint = Paint {
        color: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
    };
    let text = if invocation.has("--summary") {
        diff::summary(&changes, paint)
    } else {
        diff::patch(&changes, paint)?
    };
    out.push_str(&text);
    Ok(0)
}

fn commit_head(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let report = commit::commit(&workspace, invocation.head(), invocation.has("--force"))?;
    say!(
        out,
        "committed step {}: wrote {} to {}.",
        report.state,
        report.counts.describe(),
        workspace.root.display()
    );
    if !report.skipped.is_empty() {
        let names: Vec<String> = report
            .skipped
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        say!(
            out,
            "not written, because a socket or a device cannot be copied: {}",
            names.join(", ")
        );
    }
    for (name, steps) in &report.dropped {
        say!(
            out,
            "head {name} was dropped with {} that were not committed.",
            show::count(*steps as u64, "step", "steps")
        );
    }
    Ok(0)
}

fn log(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let tree = workspace.load()?;
    let head = tree.head(invocation.head())?;
    let mut shown: Vec<usize> = if invocation.has("--all") {
        (0..tree.nodes.len()).collect()
    } else {
        tree.ancestry(head)
    };
    shown.sort_unstable();
    let now = now_ms();
    say!(
        out,
        "  step  parent  when      result                    time     files  command"
    );
    for number in shown {
        let node = &tree.nodes[number];
        let heads: Vec<&str> = tree
            .heads
            .iter()
            .filter(|(_, at)| **at == number)
            .map(|(name, _)| name.as_str())
            .collect();
        let marker = if number == head { "*" } else { " " };
        let parent = node
            .parent
            .map_or("-".to_string(), |parent| parent.to_string());
        let (result, time, changed, command) = match &node.step {
            None => (
                String::new(),
                String::new(),
                String::new(),
                "(the directory as it is)".to_string(),
            ),
            Some(step) => (
                show::exit(step.exit),
                show::duration(step.usage.wall_ms),
                step.layer.as_ref().map_or("-".to_string(), |layer| {
                    (layer.written + layer.deleted).to_string()
                }),
                show::clip(&step.program.display(), 60),
            ),
        };
        let names = if heads.is_empty() {
            String::new()
        } else {
            format!("  [{}]", heads.join(", "))
        };
        say!(out, "{marker} {number:>4}  {parent:>6}  {:<8}  {result:<24}  {time:>7}  {changed:>5}  {command}{names}", show::ago(node.at_ms, now));
    }
    Ok(0)
}

/// Says where a head went and what a commit would write from there.
fn report_move(workspace: &Workspace, head: &str, moved: nav::Moved, out: &mut String) -> i32 {
    if moved.from == moved.to {
        say!(out, "{head} stays at step {}.", moved.to);
        return 0;
    }
    let pending = workspace
        .load()
        .and_then(|tree| diff::changes(workspace, &tree, Span::Since(moved.to), &[]));
    match pending {
        Ok(changes) => say!(
            out,
            "{head} moved from step {} to step {}. A commit would write {}.",
            moved.from,
            moved.to,
            Counts::of(&changes).describe()
        ),
        // The move itself is done and recorded. Only the courtesy of counting failed.
        Err(error) => {
            say!(
                out,
                "{head} moved from step {} to step {}.",
                moved.from,
                moved.to
            );
            say!(out, "pirca: {error}");
        }
    }
    0
}

fn undo(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let moved = nav::undo(&workspace, invocation.head(), invocation.count(1)?)?;
    Ok(report_move(&workspace, invocation.head(), moved, out))
}

fn redo(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let moved = nav::redo(&workspace, invocation.head(), invocation.count(1)?)?;
    Ok(report_move(&workspace, invocation.head(), moved, out))
}

fn goto(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let number = invocation
        .name("the step number")?
        .parse()
        .map_err(|_| Error::new(Kind::Usage, "the step must be a number"))?;
    let moved = nav::goto(&workspace, invocation.head(), number)?;
    Ok(report_move(&workspace, invocation.head(), moved, out))
}

fn fork(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let name = invocation.name("the name of the new head")?;
    let at = nav::fork(
        &workspace,
        name,
        invocation.head(),
        invocation.number("--at")?,
    )?;
    match invocation.within {
        Some(_) => say!(
            out,
            "head {name} created at step {at}. `:head {name}` switches this shell to it."
        ),
        None => say!(
            out,
            "head {name} created at step {at}. Use it with --head {name}."
        ),
    }
    Ok(0)
}

fn heads(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let tree = workspace.load()?;
    for (name, at) in &tree.heads {
        let activity = match workspace.head_activity(name) {
            Some(note) => format!(
                "running {} (process {})",
                note.get("doing")
                    .map(|doing| doing.to_string())
                    .unwrap_or_default(),
                note.get("pid")
                    .map(|pid| pid.to_string())
                    .unwrap_or_default()
            ),
            None => "idle".to_string(),
        };
        say!(out, "{name:<16} step {at:<5} {activity}");
    }
    Ok(0)
}

fn drop_head(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let name = invocation.name("the head to remove")?;
    nav::drop_head(&workspace, name)?;
    say!(out, "head {name} removed");
    Ok(0)
}

fn show_policy(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let tree = workspace.load()?;
    for line in policy::describe(&tree.opened.policy, &workspace.root) {
        say!(out, "{line}");
    }
    say!(out, "landlock     {}", jail::fence_support().describe());
    let names: Vec<&str> = tree
        .opened
        .env
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    say!(out, "environment  {}", names.join(" "));
    Ok(0)
}

fn test_the_jail(invocation: &Invocation, _: &mut String) -> Result<i32> {
    if !invocation.plain.is_empty() {
        return Err(Error::new(
            Kind::Usage,
            "`pirca selftest` takes no arguments",
        ));
    }
    selftest::run(&Store::locate()?)
}

fn run_again(invocation: &Invocation, _: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let steps = invocation
        .plain
        .iter()
        .map(|text| {
            text.parse()
                .map_err(|_| Error::new(Kind::Usage, format!("{text}: not a step number")))
        })
        .collect::<Result<Vec<usize>>>()?;
    let request = ReplayRequest {
        head: invocation.head().to_string(),
        steps,
        timeout: invocation.timeout()?,
    };
    // A replay takes as long as the steps took, so each line is printed when its step ends.
    let mut first = true;
    let report = replay::replay(&workspace, &request, &mut |replayed, recorded| {
        if std::mem::take(&mut first) {
            println!("  step  again       time  command");
        }
        let (word, time) = match &replayed.verdict {
            replay::Verdict::Same => ("same", show::duration(replayed.wall_ms)),
            replay::Verdict::Differs { .. } => ("differs", show::duration(replayed.wall_ms)),
            replay::Verdict::Skipped(_) => ("skipped", String::new()),
        };
        println!(
            "  {:>4}  {word:<7}  {time:>7}  {}",
            replayed.step,
            show::clip(&recorded.program.display(), 60)
        );
        match &replayed.verdict {
            replay::Verdict::Same => {}
            replay::Verdict::Differs { exit, paths } => {
                if let Some(exit) = exit {
                    println!(
                        "          this time it {}, and the first time it {}",
                        show::exit(*exit),
                        show::exit(recorded.exit)
                    );
                }
                for path in paths {
                    println!("          {path}");
                }
            }
            replay::Verdict::Skipped(why) => println!("          {why}"),
        }
    })?;
    let count = |wanted: fn(&replay::Verdict) -> bool| {
        report
            .steps
            .iter()
            .filter(|replayed| wanted(&replayed.verdict))
            .count() as u64
    };
    let (same, differ, skipped) = (
        count(|verdict| *verdict == replay::Verdict::Same),
        count(|verdict| matches!(verdict, replay::Verdict::Differs { .. })),
        count(|verdict| matches!(verdict, replay::Verdict::Skipped(_))),
    );
    let mut summary = format!(
        "{} run again: {same} came out the same, {differ} did not.",
        show::count(same + differ, "step", "steps")
    );
    if skipped > 0 {
        summary.push_str(&format!(
            " {} not run again.",
            show::count(skipped, "step was", "steps were")
        ));
    }
    println!("{summary} Nothing was recorded.");
    Ok(match report.stopped {
        Some(signal) => {
            eprintln!("pirca: the replay was stopped by signal {signal}");
            128 + signal
        }
        None => i32::from(differ > 0),
    })
}

fn check(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let (tree, report) = verify::verify(&workspace)?;
    let head = invocation.head();
    let at = tree.head(head)?;
    say!(
        out,
        "journal  {}, each holding the hash of the one before",
        show::count(report.records as u64, "record", "records")
    );
    say!(out, "         the last one hashes to {}", report.seal);
    for (name, checked, damaged) in [
        ("layers ", report.layers, &report.damaged_layers),
        ("outputs", report.outputs, &report.damaged_outputs),
        ("squash ", report.squashes, &report.damaged_squashes),
    ] {
        // Most workspaces never have enough layers to need a squash.
        if name == "squash " && checked == 0 {
            continue;
        }
        let steps: std::collections::BTreeSet<usize> =
            damaged.iter().map(|damage| damage.step).collect();
        say!(out, "{name}  {} of {checked} whole", checked - steps.len());
        for damage in damaged {
            say!(out, "         step {}: {}", damage.step, damage.what);
            for path in &damage.paths {
                say!(out, "           {path}");
            }
        }
    }
    if report.is_whole() {
        say!(out, "Everything is as the journal recorded it.");
        return Ok(0);
    }
    match report.first_damaged_behind(&tree, at) {
        Some(damaged) => {
            let whole = tree.nodes[damaged].parent.unwrap_or(0);
            say!(out, "Step {whole} is the last one behind {head} with every layer whole. `pirca goto {whole}` continues from there.");
        }
        None if report.damaged_layers.is_empty() => say!(out, "Every layer is whole, so the files of every step are as they were."),
        None => say!(out, "Every layer behind {head} is whole. The damage is in steps that {head} does not stand on."),
    }
    Ok(1)
}

fn discard(invocation: &Invocation, out: &mut String) -> Result<i32> {
    let workspace = invocation.workspace()?;
    let dropped = ops::discard(&workspace, invocation.has("--force"))?;
    let steps = show::count(dropped.steps as u64, "step", "steps");
    match dropped.given_up {
        None => say!(
            out,
            "discarded {steps} on {}. The directory is as it was.",
            workspace.root.display()
        ),
        Some((head, left)) => {
            let left = left.map_or("The rest of it".to_string(), |left| {
                format!(
                    "{} it had not written",
                    show::count(left as u64, "path", "paths")
                )
            });
            say!(out, "discarded {steps} on {}. A commit of head {head:?} had begun there. {left} will not be written, and what it wrote stays.", workspace.root.display());
        }
    }
    Ok(0)
}

fn list(_: &Invocation, out: &mut String) -> Result<i32> {
    let store = Store::locate()?;
    let workspaces = store.list()?;
    if workspaces.is_empty() {
        say!(out, "no open workspaces in {}", store.dir().display());
    }
    let now = now_ms();
    for workspace in workspaces {
        let tree = workspace.load()?;
        say!(
            out,
            "{}  {}, opened {}",
            workspace.root.display(),
            show::count(tree.nodes.len() as u64 - 1, "step", "steps"),
            show::ago(tree.nodes[0].at_ms, now)
        );
    }
    Ok(0)
}

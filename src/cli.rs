//! The command line: one table of verbs, one table of flags, and the functions they call.
//!
//! The help text and the argument parser are both derived from the two tables, so a verb or a
//! flag is declared in exactly one place.

use crate::error::{Error, Kind, Result};
use crate::jail::{NoSink, Stdio};
use crate::ops::{self, nav, step};
use crate::policy;
use crate::show;
use crate::store::journal::Program;
use crate::store::tree::{Status, Tree, MAIN};
use crate::store::{now_ms, Store, Workspace};
use std::path::{Path, PathBuf};
use std::time::Duration;

struct Verb {
    name: &'static str,
    /// What follows the verb on the command line.
    synopsis: &'static str,
    about: &'static str,
    flags: &'static [&'static str],
    /// The first plain argument starts a command, and everything after it belongs to it.
    takes_command: bool,
    call: fn(&Invocation) -> Result<i32>,
}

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
];

const VERBS: &[Verb] = &[
    Verb {
        name: "run",
        synopsis: "[options] [--] COMMAND [ARG...]",
        about: "Run a command in the jail as one step, attached to your terminal",
        flags: &["--root", "--net", "--ro", "--share", "--mask", "--env", "--head", "--timeout", "--atomic"],
        takes_command: true,
        call: run,
    },
    Verb { name: "status", synopsis: "", about: "Show the workspace that covers this directory", flags: &[], takes_command: false, call: status },
    Verb { name: "log", synopsis: "[--all]", about: "List the steps behind the head", flags: &["--head", "--all"], takes_command: false, call: log },
    Verb { name: "undo", synopsis: "[N]", about: "Move the head back N steps (default 1)", flags: &["--head"], takes_command: false, call: undo },
    Verb { name: "redo", synopsis: "[N]", about: "Move the head forward N steps (default 1)", flags: &["--head"], takes_command: false, call: redo },
    Verb { name: "goto", synopsis: "STEP", about: "Point the head at any step", flags: &["--head"], takes_command: false, call: goto },
    Verb { name: "fork", synopsis: "NAME [--at STEP]", about: "Create a second head that shares everything so far", flags: &["--head", "--at"], takes_command: false, call: fork },
    Verb { name: "heads", synopsis: "", about: "List the heads and what runs on them", flags: &[], takes_command: false, call: heads },
    Verb { name: "drop", synopsis: "NAME", about: "Remove a head", flags: &[], takes_command: false, call: drop_head },
    Verb { name: "policy", synopsis: "", about: "Show what commands in this workspace can see and reach", flags: &[], takes_command: false, call: show_policy },
    Verb { name: "discard", synopsis: "", about: "End the workspace and drop every change", flags: &[], takes_command: false, call: discard },
    Verb { name: "ls", synopsis: "", about: "List every open workspace", flags: &[], takes_command: false, call: list },
];

/// The arguments of one verb, parsed.
struct Invocation {
    flags: Vec<(&'static str, String)>,
    plain: Vec<String>,
    command: Vec<String>,
}

impl Invocation {
    fn parse(verb: &Verb, args: &[String]) -> Result<Invocation> {
        let mut invocation = Invocation { flags: Vec::new(), plain: Vec::new(), command: Vec::new() };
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
            let flag = FLAGS.iter().find(|flag| flag.name == name && verb.flags.contains(&flag.name)).ok_or_else(|| {
                Error::new(Kind::Usage, format!("`pirca {}` has no option {name}. See `pirca help {}`.", verb.name, verb.name))
            })?;
            let value = match (flag.value, inline) {
                (None, None) => String::new(),
                (None, Some(_)) => return Err(Error::new(Kind::Usage, format!("{name} takes no value"))),
                (Some(_), Some(value)) => value,
                (Some(placeholder), None) => args.next().cloned().ok_or_else(|| Error::new(Kind::Usage, format!("{name} needs a value: {name} {placeholder}")))?,
            };
            invocation.flags.push((flag.name, value));
        }
        Ok(invocation)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.flags.iter().rev().find(|(flag, _)| *flag == name).map(|(_, value)| value.as_str())
    }

    fn values(&self, name: &str) -> Vec<PathBuf> {
        self.flags.iter().filter(|(flag, _)| *flag == name).map(|(_, value)| PathBuf::from(value)).collect()
    }

    fn has(&self, name: &str) -> bool {
        self.flags.iter().any(|(flag, _)| *flag == name)
    }

    fn head(&self) -> &str {
        self.value("--head").unwrap_or(MAIN)
    }

    fn number(&self, name: &str) -> Result<Option<usize>> {
        self.value(name).map(|text| text.parse().map_err(|_| Error::new(Kind::Usage, format!("{name} {text}: not a number")))).transpose()
    }

    /// The one plain argument a verb takes, as a number, or `default` when it was left out.
    fn count(&self, default: usize) -> Result<usize> {
        match self.plain.as_slice() {
            [] => Ok(default),
            [text] => text.parse().map_err(|_| Error::new(Kind::Usage, format!("{text}: not a number"))),
            _ => Err(Error::new(Kind::Usage, "too many arguments")),
        }
    }

    fn name(&self, what: &str) -> Result<&str> {
        match self.plain.as_slice() {
            [name] => Ok(name),
            _ => Err(Error::new(Kind::Usage, format!("expected one argument: {what}"))),
        }
    }

    fn timeout(&self) -> Result<Option<Duration>> {
        let Some(text) = self.value("--timeout") else { return Ok(None) };
        let seconds: f64 = text.parse().ok().filter(|seconds: &f64| seconds.is_finite() && *seconds > 0.0).ok_or_else(|| Error::new(Kind::Usage, format!("--timeout {text}: not a positive number of seconds")))?;
        Ok(Some(Duration::from_secs_f64(seconds)))
    }

    fn policy_request(&self) -> Result<policy::Request> {
        let host_network = match self.value("--net") {
            None | Some("none") => false,
            Some("host") => true,
            Some(other) => return Err(Error::new(Kind::Usage, format!("--net {other}: expected none or host"))),
        };
        Ok(policy::Request {
            host_network,
            read_only: self.values("--ro"),
            shared: self.values("--share"),
            masked: self.values("--mask"),
            env: self.flags.iter().filter(|(flag, _)| *flag == "--env").map(|(_, value)| value.clone()).collect(),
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
            match args.get(1).and_then(|name| VERBS.iter().find(|verb| verb.name == name)) {
                Some(verb) => print!("{}", verb_help(verb)),
                None => print!("{}", help()),
            }
            return Ok(0);
        }
        "version" | "--version" | "-V" => {
            println!("pirca {}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
        _ => {}
    }
    let verb = VERBS.iter().find(|verb| verb.name == name).ok_or_else(|| Error::new(Kind::Usage, format!("there is no `pirca {name}`. See `pirca help`.")))?;
    let rest = &args[1..];
    if rest.iter().take_while(|arg| *arg != "--").any(|arg| arg == "--help" || arg == "-h") && !verb.takes_command {
        print!("{}", verb_help(verb));
        return Ok(0);
    }
    (verb.call)(&Invocation::parse(verb, rest)?)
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
    let mut text = format!("{}\n\nUsage: pirca {} {}\n", verb.about, verb.name, verb.synopsis);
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
    text
}

fn here() -> Result<PathBuf> {
    std::env::current_dir().map_err(|error| Error::new(Kind::Io, format!("cannot read the current directory: {error}")))
}

fn current() -> Result<Workspace> {
    ops::require(&Store::locate()?, &here()?)
}

// ───────────────────────────── verbs ─────────────────────────────

fn run(invocation: &Invocation) -> Result<i32> {
    if invocation.command.is_empty() {
        return Err(Error::new(Kind::Usage, "nothing to run. Usage: pirca run [options] COMMAND [ARG...]"));
    }
    let store = Store::locate()?;
    let cwd = here()?;
    let root = invocation.value("--root").map(Path::new);
    let (workspace, opened) = ops::find_or_open(&store, &cwd, root, &invocation.policy_request()?)?;
    if opened {
        eprintln!("pirca: opened a workspace on {}", workspace.root.display());
    }
    let cwd = if cwd.starts_with(&workspace.root) { cwd } else { workspace.root.clone() };
    let request = step::StepRequest {
        head: invocation.head().to_string(),
        program: Program::Argv(invocation.command.clone()),
        cwd: Some(cwd),
        stdio: Stdio::Inherit,
        timeout: invocation.timeout()?,
        atomic: invocation.has("--atomic"),
        output: None,
    };
    let report = step::step(&workspace, request, &mut NoSink)?;
    eprintln!("pirca: {}", step_summary(&report, &workspace.root));
    Ok(report.exit.status())
}

/// One line that says what a step did and that the real directory is as it was.
pub fn step_summary(report: &step::StepReport, root: &Path) -> String {
    let changed = match (&report.layer, report.rolled_back) {
        (Some(layer), _) if layer.deleted > 0 => format!("{} changed, {} of them deleted", show::count(layer.entries, "path", "paths"), layer.deleted),
        (Some(layer), _) => format!("{} changed", show::count(layer.entries, "path", "paths")),
        (None, true) => "its changes were dropped (--atomic)".to_string(),
        (None, false) => "nothing changed".to_string(),
    };
    format!("step {} {} after {}, {changed}. {} is untouched.", report.number, show::exit(report.exit), show::duration(report.usage.wall_ms), root.display())
}

/// The total number of paths that differ from the real directory at a state, counted per layer.
fn pending(tree: &Tree, node: usize) -> (usize, u64) {
    let chain = tree.chain(node);
    (chain.len(), chain.iter().map(|layer| layer.entries).sum())
}

fn status(_: &Invocation) -> Result<i32> {
    let workspace = current()?;
    let tree = workspace.load()?;
    let now = now_ms();
    println!("workspace  {}", workspace.root.display());
    println!("opened     {}, {} since", show::ago(tree.nodes[0].at_ms, now), show::count(tree.nodes.len() as u64 - 1, "step", "steps"));
    for (name, at) in &tree.heads {
        let (layers, paths) = pending(&tree, *at);
        let busy = workspace.head_activity(name).map(|note| format!(", running {}", note.get("doing").map(|doing| doing.to_string()).unwrap_or_default())).unwrap_or_default();
        println!("head       {name} at step {at}, {} in {}{busy}", show::count(paths, "changed path", "changed paths"), show::count(layers as u64, "layer", "layers"));
    }
    match &tree.status {
        Status::Committing(head) => println!("\nA commit of head {head:?} was interrupted. Run `pirca commit` again to finish it."),
        _ => println!("\nNothing has been written to {}.", workspace.root.display()),
    }
    Ok(0)
}

fn log(invocation: &Invocation) -> Result<i32> {
    let workspace = current()?;
    let tree = workspace.load()?;
    let head = tree.head(invocation.head())?;
    let mut shown: Vec<usize> = if invocation.has("--all") { (0..tree.nodes.len()).collect() } else { tree.ancestry(head) };
    shown.sort_unstable();
    let now = now_ms();
    println!("  step  parent  when      result                time     changed  command");
    for number in shown {
        let node = &tree.nodes[number];
        let heads: Vec<&str> = tree.heads.iter().filter(|(_, at)| **at == number).map(|(name, _)| name.as_str()).collect();
        let marker = if number == head { "*" } else { " " };
        let parent = node.parent.map_or("-".to_string(), |parent| parent.to_string());
        let (result, time, changed, command) = match &node.step {
            None => (String::new(), String::new(), String::new(), "(the directory as it is)".to_string()),
            Some(step) => (
                show::exit(step.exit),
                show::duration(step.usage.wall_ms),
                step.layer.as_ref().map_or("-".to_string(), |layer| layer.entries.to_string()),
                show::clip(&step.program.display(), 60),
            ),
        };
        let names = if heads.is_empty() { String::new() } else { format!("  [{}]", heads.join(", ")) };
        println!("{marker} {number:>4}  {parent:>6}  {:<8}  {result:<20}  {time:>7}  {changed:>7}  {command}{names}", show::ago(node.at_ms, now));
    }
    Ok(0)
}

fn report_move(moved: nav::Moved, tree: &Tree) -> i32 {
    if moved.from == moved.to {
        println!("the head stays at step {}", moved.to);
    } else {
        let (_, paths) = pending(tree, moved.to);
        println!("the head moved from step {} to step {} ({})", moved.from, moved.to, show::count(paths, "changed path", "changed paths"));
    }
    0
}

fn undo(invocation: &Invocation) -> Result<i32> {
    let workspace = current()?;
    let moved = nav::undo(&workspace, invocation.head(), invocation.count(1)?)?;
    Ok(report_move(moved, &workspace.load()?))
}

fn redo(invocation: &Invocation) -> Result<i32> {
    let workspace = current()?;
    let moved = nav::redo(&workspace, invocation.head(), invocation.count(1)?)?;
    Ok(report_move(moved, &workspace.load()?))
}

fn goto(invocation: &Invocation) -> Result<i32> {
    let workspace = current()?;
    let number = invocation.name("the step number")?.parse().map_err(|_| Error::new(Kind::Usage, "the step must be a number"))?;
    let moved = nav::goto(&workspace, invocation.head(), number)?;
    Ok(report_move(moved, &workspace.load()?))
}

fn fork(invocation: &Invocation) -> Result<i32> {
    let workspace = current()?;
    let name = invocation.name("the name of the new head")?;
    let at = nav::fork(&workspace, name, invocation.head(), invocation.number("--at")?)?;
    println!("head {name} created at step {at}. Use it with --head {name}.");
    Ok(0)
}

fn heads(_: &Invocation) -> Result<i32> {
    let workspace = current()?;
    let tree = workspace.load()?;
    for (name, at) in &tree.heads {
        let activity = match workspace.head_activity(name) {
            Some(note) => format!("running {} (process {})", note.get("doing").map(|doing| doing.to_string()).unwrap_or_default(), note.get("pid").map(|pid| pid.to_string()).unwrap_or_default()),
            None => "idle".to_string(),
        };
        println!("{name:<16} step {at:<5} {activity}");
    }
    Ok(0)
}

fn drop_head(invocation: &Invocation) -> Result<i32> {
    let workspace = current()?;
    let name = invocation.name("the head to remove")?;
    nav::drop_head(&workspace, name)?;
    println!("head {name} removed");
    Ok(0)
}

fn show_policy(_: &Invocation) -> Result<i32> {
    let workspace = current()?;
    let tree = workspace.load()?;
    for line in policy::describe(&tree.opened.policy, &workspace.root) {
        println!("{line}");
    }
    let names: Vec<&str> = tree.opened.env.iter().map(|(name, _)| name.as_str()).collect();
    println!("environment  {}", names.join(" "));
    Ok(0)
}

fn discard(_: &Invocation) -> Result<i32> {
    let workspace = current()?;
    let steps = ops::discard(&workspace)?;
    println!("discarded {} on {}. The directory is as it was.", show::count(steps as u64, "step", "steps"), workspace.root.display());
    Ok(0)
}

fn list(_: &Invocation) -> Result<i32> {
    let store = Store::locate()?;
    let workspaces = store.list()?;
    if workspaces.is_empty() {
        println!("no open workspaces in {}", store.dir().display());
    }
    let now = now_ms();
    for workspace in workspaces {
        let tree = workspace.load()?;
        println!("{}  {}, opened {}", workspace.root.display(), show::count(tree.nodes.len() as u64 - 1, "step", "steps"), show::ago(tree.nodes[0].at_ms, now));
    }
    Ok(0)
}

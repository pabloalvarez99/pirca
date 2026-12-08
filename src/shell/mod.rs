//! `pirca shell`: a prompt where every line is a step.
//!
//! The shell keeps nothing of its own. Before every prompt it reads the journal for the
//! head's position, the directory and the exported variables. So `:undo` takes the shell back
//! along with the files, and what a second pirca does to the same workspace shows at the next
//! prompt.
//!
//! A line is run by a real shell inside the jail, a new one for every line. What carries
//! over from one line to the next is what the journal records: the directory and the exported
//! variables. Functions, aliases and variables that are not exported do not. There is no job
//! control.
//!
//! A line that starts with a colon and a letter is a pirca command, such as `:undo` or
//! `:diff`. It does what `pirca undo` or `pirca diff` does, on this shell's workspace and head.

pub mod complete;
pub mod inside;
pub mod syntax;

use crate::cli::{self, Within};
use crate::edit::history::History;
use crate::edit::{Assist, Completion, Editor, Input};
use crate::error::{Error, Kind, Result};
use crate::jail::Exit;
use crate::ops;
use crate::ops::step::{self, Io, Keep, StepReport, StepRequest};
use crate::show;
use crate::store::journal::Program;
use crate::store::tree::{Status, Tree, MAIN};
use crate::store::{Store, Workspace};
use crate::sys;
use complete::Scene;
use inside::Inside;
use std::io::{self, BufRead, IsTerminal, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Options {
    /// The head the shell starts on.
    pub head: String,
    /// How long one line may run.
    pub timeout: Option<Duration>,
    /// True when this shell opened the workspace. It closes it again if nothing ran in it.
    pub opened: bool,
    /// Where pirca was started. The first line of a new workspace runs there.
    pub caller_dir: PathBuf,
}

/// Commands that exist only inside the shell: name, arguments, what it does.
const OWN_COMMANDS: &[(&str, &str, &str)] = &[
    (
        "head",
        "[NAME]",
        "Show which head this shell is on, or switch to another",
    ),
    ("help", "", "Show this list"),
    ("quit", "", "Leave the shell. The workspace stays open"),
];

const CONTINUATION: &str = "> ";

enum After {
    Next,
    Leave(i32),
}

struct Session<'a> {
    workspace: &'a Workspace,
    head: String,
    options: Options,
    io: Io,
    /// The status of the last line. The shell exits with it, as any shell does.
    last: i32,
    /// True when the lines come from a person, who is told what each step changed.
    attended: bool,
    color: bool,
    /// Set once a command of this shell has ended the workspace.
    ended: bool,
}

/// Runs the shell on `workspace` until its input ends, and returns the status to exit with.
pub fn run(workspace: &Workspace, options: Options) -> Result<i32> {
    let attended = io::stdin().is_terminal();
    // The editor draws with control sequences, which a dumb terminal would print as text.
    let drawable = attended
        && io::stderr().is_terminal()
        && std::env::var("TERM").is_ok_and(|term| !term.is_empty() && term != "dumb");
    let mut session = Session {
        workspace,
        head: options.head.clone(),
        options,
        // Without a terminal the lines themselves arrive on standard input, so a command
        // cannot have it, and what it prints is kept with its step.
        io: if attended {
            Io::Terminal
        } else {
            Io::Recorded { echo: true }
        },
        last: 0,
        attended,
        color: drawable && std::env::var_os("NO_COLOR").is_none(),
        ended: false,
    };
    // A head that does not exist is an error before the first prompt, not after the first line.
    let named = workspace.load().and_then(|tree| tree.head(&session.head));
    let status = named.and_then(|_| {
        if drawable {
            session.edited()
        } else {
            session.plain()
        }
    });
    session.farewell();
    status
}

/// What a person is told after a step: nothing when it succeeded and changed no files.
fn note(report: &StepReport) -> Option<String> {
    let changed = report
        .layer
        .as_ref()
        .and_then(|layer| match (layer.written, layer.deleted) {
            (0, 0) => None,
            (written, 0) => Some(format!("wrote {}", show::count(written, "file", "files"))),
            (0, deleted) => Some(format!("deleted {}", show::count(deleted, "path", "paths"))),
            (written, deleted) => Some(format!(
                "wrote {}, deleted {}",
                show::count(written, "file", "files"),
                show::count(deleted, "path", "paths")
            )),
        });
    let ended = (!report.exit.succeeded()).then(|| show::exit(report.exit));
    let parts: Vec<String> = ended.into_iter().chain(changed).collect();
    (!parts.is_empty()).then(|| format!("[step {}: {}]", report.number, parts.join(", ")))
}

/// The status a line asks the shell to leave with, when the line is `exit` and nothing else.
/// Any other line that calls `exit` only ends the shell that runs that one line.
fn leaving(line: &str, last: i32) -> Option<i32> {
    let mut words = line.split_whitespace();
    if words.next() != Some("exit") {
        return None;
    }
    match (words.next(), words.next()) {
        (None, _) => Some(last),
        (Some(status), None) => status
            .parse::<i64>()
            .ok()
            .map(|status| (status & 0xff) as i32),
        _ => None,
    }
}

impl Session<'_> {
    /// The journal as it stands and where this shell's head is. `None` once the workspace
    /// has ended, which another pirca can bring about at any time.
    fn state(&mut self) -> Result<Option<(Tree, usize)>> {
        let tree = if self.workspace.dir.join("journal").exists() {
            Some(self.workspace.load()?)
        } else {
            None
        };
        let Some(tree) =
            tree.filter(|tree| matches!(tree.status, Status::Open | Status::Committing(_)))
        else {
            eprintln!(
                "pirca: the workspace on {} has ended.",
                self.workspace.root.display()
            );
            self.ended = true;
            return Ok(None);
        };
        if !tree.heads.contains_key(&self.head) {
            eprintln!(
                "pirca: head {} is gone. This shell is on {MAIN} now.",
                self.head
            );
            self.head = MAIN.to_string();
        }
        let at = tree.head(&self.head)?;
        Ok(Some((tree, at)))
    }

    fn dir(&self, tree: &Tree, at: usize) -> PathBuf {
        step::shell_dir(
            tree,
            at,
            &self.workspace.root,
            Some(&self.options.caller_dir),
        )
    }

    /// `pirca:3 src $ `: the step the head is at and the directory, relative to the root.
    fn prompt(&self, tree: &Tree, at: usize) -> String {
        let dir = self.dir(tree, at);
        let place = match dir.strip_prefix(&self.workspace.root) {
            Ok(below) if below.as_os_str().is_empty() => String::new(),
            Ok(below) => format!(" {}", below.display()),
            Err(_) => format!(" {}", dir.display()),
        };
        // A directory can be named anything. Its name must not reach the terminal as commands.
        let place: String = place
            .chars()
            .map(|ch| if ch.is_control() { '?' } else { ch })
            .collect();
        let head = if self.head == MAIN {
            String::new()
        } else {
            format!("@{}", self.head)
        };
        if !self.color {
            return format!("pirca{head}:{at}{place} $ ");
        }
        let sign = if self.last == 0 {
            "$"
        } else {
            "\x1b[31m$\x1b[0m"
        };
        format!("\x1b[2mpirca{head}:{at}\x1b[0m{place} {sign} ")
    }

    /// Reads lines with the line editor, from a person at a terminal.
    fn edited(&mut self) -> Result<i32> {
        // The shell reads its signals from a descriptor for as long as it lives, so that one
        // that arrives while a line is edited or a pirca command runs is seen and acted on
        // at a point where nothing is half done.
        let watched = sys::SigSet::empty()
            .with(sys::SIGINT)
            .with(sys::SIGQUIT)
            .with(sys::SIGTERM)
            .with(sys::SIGHUP)
            .with(sys::SIGWINCH);
        sys::block_signals(&watched)?;
        let signals = sys::signal_fd(&watched)?;
        let mut editor = Editor::new(History::load(Store::locate()?.dir().join("history")))?;
        loop {
            let Some((tree, at)) = self.state()? else {
                return Ok(self.last);
            };
            let prompt = self.prompt(&tree, at);
            let mut helper = Helper {
                workspace: self.workspace,
                head: self.head.clone(),
                caller_dir: self.options.caller_dir.clone(),
            };
            match editor.read(&prompt, CONTINUATION, &mut helper, signals.as_fd())? {
                Input::Line(text) => {
                    if let After::Leave(status) = self.line(&text) {
                        return Ok(status);
                    }
                }
                Input::Interrupted => self.last = 128 + sys::SIGINT,
                Input::End => return Ok(self.last),
                Input::Killed(signal) => return Ok(128 + signal),
            }
            // The keys that interrupt a command send their signal to pirca too. It has done
            // its work on the command and means nothing for the next prompt.
            while let Some(signal) = sys::read_signal(signals.as_fd())? {
                if signal == sys::SIGTERM || signal == sys::SIGHUP {
                    return Ok(128 + signal);
                }
            }
        }
    }

    /// Reads lines as they come: a script on standard input, or a terminal that cannot be
    /// drawn on.
    fn plain(&mut self) -> Result<i32> {
        let mut input = io::stdin().lock();
        loop {
            let Some((tree, at)) = self.state()? else {
                return Ok(self.last);
            };
            let prompt = self.prompt(&tree, at);
            let mut text = String::new();
            // A line that is not complete goes on with the next one, as in any shell.
            loop {
                if self.attended {
                    eprint!(
                        "{}",
                        if text.is_empty() {
                            &prompt
                        } else {
                            CONTINUATION
                        }
                    );
                    io::stderr().flush().ok();
                }
                let mut bytes = Vec::new();
                if input.read_until(b'\n', &mut bytes)? == 0 {
                    break;
                }
                text.push_str(&String::from_utf8_lossy(&bytes));
                if syntax::is_complete(&text) {
                    break;
                }
            }
            if text.is_empty() {
                return Ok(self.last);
            }
            if let After::Leave(status) = self.line(&text) {
                return Ok(status);
            }
        }
    }

    fn line(&mut self, text: &str) -> After {
        let line = text.trim();
        if line.is_empty() {
            return After::Next;
        }
        if let Some(command) = syntax::command(line) {
            return match self.command(command) {
                Ok(after) => after,
                Err(error) => {
                    eprintln!("pirca: {error}");
                    self.last = error.exit_code();
                    After::Next
                }
            };
        }
        if let Some(status) = leaving(line, self.last) {
            return After::Leave(status);
        }
        let request = StepRequest {
            head: self.head.clone(),
            program: Program::Shell(text.trim_end_matches('\n').to_string()),
            cwd: None,
            caller_dir: Some(self.options.caller_dir.clone()),
            io: self.io,
            caller: None,
            timeout: self.options.timeout,
            keep: Keep::Always,
            env: Vec::new(),
        };
        match step::step(self.workspace, request) {
            Ok(report) => {
                self.last = report.exit.status();
                if let Some(note) = note(&report).filter(|_| self.attended) {
                    eprintln!(
                        "{}",
                        if self.color {
                            format!("\x1b[2m{note}\x1b[0m")
                        } else {
                            note
                        }
                    );
                }
                // pirca itself was told to stop. It stopped the line, and now it stops.
                if let Exit::Interrupted(signal) = report.exit {
                    return After::Leave(128 + signal);
                }
            }
            Err(error) => {
                eprintln!("pirca: {error}");
                self.last = error.exit_code();
            }
        }
        After::Next
    }

    /// Runs a pirca command: what follows the colon.
    fn command(&mut self, typed: &str) -> Result<After> {
        let words = syntax::words(typed).map_err(|problem| Error::new(Kind::Usage, problem))?;
        let (name, arguments) = words.split_first().expect("a command starts with a letter");
        match (name.as_str(), arguments) {
            ("help", _) => print!("{}", help()),
            ("quit", _) => return Ok(After::Leave(self.last)),
            ("head", []) => println!("{}", self.head),
            ("head", [name]) => {
                let at = self.workspace.load()?.head(name)?;
                self.head = name.clone();
                println!("this shell is on head {name} now, at step {at}.");
            }
            ("head", _) => {
                return Err(Error::new(
                    Kind::Usage,
                    "expected one argument: the head to switch to",
                ))
            }
            _ => {
                let Some((tree, at)) = self.state()? else {
                    return Ok(After::Leave(self.last));
                };
                let dir = self.dir(&tree, at);
                let mut said = String::new();
                let called = cli::call_within(
                    &Within {
                        workspace: self.workspace,
                        dir: &dir,
                        head: &self.head,
                    },
                    &words,
                    &mut said,
                );
                print!("{said}");
                self.last = called?;
                if matches!(name.as_str(), "commit" | "discard") && self.last == 0 {
                    self.ended = true;
                    return Ok(After::Leave(0));
                }
                return Ok(After::Next);
            }
        }
        self.last = 0;
        Ok(After::Next)
    }

    /// Says what leaving the shell leaves behind.
    fn farewell(&self) {
        if self.ended || !self.workspace.dir.join("journal").exists() {
            return;
        }
        let Ok(tree) = self.workspace.load() else {
            return;
        };
        let root = self.workspace.root.display();
        match tree.nodes.len() - 1 {
            0 if self.options.opened => {
                if ops::drop_unused(self.workspace) {
                    eprintln!("pirca: nothing ran, so the workspace on {root} was closed again.");
                }
            }
            steps => eprintln!("pirca: the workspace on {root} stays open, with {}. `pirca commit` writes its changes to the directory, `pirca discard` drops them.", show::count(steps as u64, "step", "steps")),
        }
    }
}

fn help() -> String {
    let mut text = String::from(
        "Every line you type runs in the jail as one step. Nothing reaches the real directory\n\
         until you commit. A line that starts with a colon is a pirca command:\n\n",
    );
    let own = OWN_COMMANDS
        .iter()
        .map(|(name, synopsis, about)| (*name, *synopsis, *about));
    let mut commands: Vec<(&str, &str, &str)> = cli::verbs_within()
        .map(|(name, synopsis, about, _)| (name, synopsis, about))
        .chain(own)
        .collect();
    commands.sort_unstable();
    for (name, synopsis, about) in commands {
        text.push_str(&format!(
            "  :{:<44} {about}\n",
            format!("{name} {synopsis}")
        ));
    }
    text.push_str("\n`exit` or Ctrl-D leaves the shell. Tab completes. Ctrl-R searches the lines typed before.\n");
    text
}

/// Answers the editor's questions about the line being typed.
struct Helper<'a> {
    workspace: &'a Workspace,
    head: String,
    caller_dir: PathBuf,
}

impl Helper<'_> {
    fn offers(&self, text: &str, cursor: usize) -> Result<Completion> {
        let tree = self.workspace.load()?;
        let at = tree.head(&self.head)?;
        let inside = Inside::at(self.workspace, &tree, &self.head, at)?;
        let dir = step::shell_dir(&tree, at, &self.workspace.root, Some(&self.caller_dir));
        let heads: Vec<String> = tree.heads.keys().cloned().collect();
        let commands: Vec<(&str, &[&str])> = cli::verbs_within()
            .map(|(name, _, _, options)| (name, options))
            .chain(OWN_COMMANDS.iter().map(|(name, _, _)| (*name, &[][..])))
            .collect();
        let list = |dir: &Path| inside.list(dir);
        Ok(complete::complete(
            &Scene {
                cwd: &dir,
                env: &tree.shell(at).env,
                heads: &heads,
                commands: &commands,
                list: &list,
            },
            text,
            cursor,
        ))
    }
}

impl Assist for Helper<'_> {
    fn is_complete(&self, text: &str) -> bool {
        syntax::is_complete(text)
    }

    fn complete(&mut self, text: &str, cursor: usize) -> Completion {
        // Completion is a convenience. When the journal cannot be read, Tab offers nothing,
        // and the line that is then run reports what is wrong.
        self.offers(text, cursor).unwrap_or(Completion {
            range: cursor..cursor,
            candidates: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_alone_leaves_the_shell_and_anything_more_is_a_line() {
        assert_eq!(leaving("exit", 3), Some(3));
        assert_eq!(leaving("exit 7", 3), Some(7));
        assert_eq!(leaving("  exit   0 ", 3), Some(0));
        assert_eq!(
            leaving("exit 300", 0),
            Some(44),
            "the status is one byte, as in any shell"
        );
        assert_eq!(leaving("exit 1; echo no", 0), None);
        assert_eq!(leaving("exit now", 0), None);
        assert_eq!(leaving("exitcode", 0), None);
        assert_eq!(leaving("echo exit", 0), None);
    }

    #[test]
    fn the_help_lists_every_command_once() {
        let text = help();
        for name in ["undo", "diff", "commit", "head", "quit", "status"] {
            assert_eq!(
                text.matches(&format!("  :{name} ")).count(),
                1,
                "{name} in\n{text}"
            );
        }
        assert!(!text.contains(":exec") && !text.contains(":shell") && !text.contains(":run"));
    }
}

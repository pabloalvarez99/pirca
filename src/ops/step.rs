//! Running one command as one step.

use super::capture::{Captured, Reader, Recorder};
use super::require_open;
use crate::crash;
use crate::error::{Context, Error, Kind, Result};
use crate::jail::{self, Exec, Exit, NoSink, Sink, Stdio, Usage};
use crate::json::Json;
use crate::policy::{self, Dirs, Scratch};
pub use crate::store::journal::Keep;
use crate::store::journal::{exit_to_json, Event, LayerRef, Output, Program, ShellState, Step};
use crate::store::tree::Tree;
use crate::store::{layer, random_name, squash, Workspace};
use crate::sys;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How a step's command is connected to the outside.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Io {
    /// The command uses pirca's own input and output, for example a terminal.
    Terminal,
    /// The command reads nothing, and its output is stored with the step. With `echo`, the
    /// output is also copied to pirca's own as it arrives.
    Recorded { echo: bool },
    /// The command reads nothing, and what it prints is dropped.
    Dropped,
}

/// Whoever asked for a recorded command, when they can call it off while it runs.
pub trait Caller {
    /// A descriptor that can be read when the caller has something to say, while there is
    /// one. It must stop being named once reading it would never block again, for example
    /// at its end, or the wait for the command would spin.
    fn speaks_on(&self) -> Option<RawFd>;
    /// Takes in what the caller has said. Called only when the descriptor can be read.
    fn hear(&mut self);
    /// Whether the caller has called the command off, and the signal that says why.
    fn called_off(&self) -> Option<i32>;
}

pub struct StepRequest<'a> {
    pub head: String,
    pub program: Program,
    /// Where the command starts. `None` means where the head's shell is.
    pub cwd: Option<PathBuf>,
    /// Where the caller is, for a shell line. See [`shell_dir`].
    pub caller_dir: Option<PathBuf>,
    pub io: Io,
    /// Who can call a recorded command off. A command at a terminal is called off there.
    pub caller: Option<&'a mut dyn Caller>,
    pub timeout: Option<Duration>,
    pub keep: Keep,
    /// Variables for this command alone. The head's shell does not carry them on, even when
    /// the command is a shell line that exports everything it has.
    pub env: Vec<(String, String)>,
}

/// Records a command's output and listens to the one who asked for it.
struct Attended<'a> {
    recorder: &'a mut Recorder,
    caller: &'a mut dyn Caller,
}

impl Sink for Attended<'_> {
    fn stdout(&mut self, bytes: &[u8]) {
        self.recorder.stdout(bytes);
    }

    fn stderr(&mut self, bytes: &[u8]) {
        self.recorder.stderr(bytes);
    }

    fn called_off(&self) -> Option<i32> {
        self.caller.called_off().or(self.recorder.called_off())
    }

    fn listens_on(&self) -> Option<RawFd> {
        self.caller.speaks_on()
    }

    fn listen(&mut self) {
        self.caller.hear();
    }
}

#[derive(Clone, Debug)]
pub struct StepReport {
    /// The step number of the new state.
    pub number: usize,
    pub exit: Exit,
    pub usage: Usage,
    pub layer: Option<LayerRef>,
    /// True when the command changed files and `atomic` dropped them.
    pub rolled_back: bool,
    /// What the command printed, when the request asked to record it.
    pub output: Option<Captured>,
    /// The directory the command started in.
    pub started_in: String,
    /// The directory the head's shell is in after this step.
    pub cwd: String,
}

impl StepReport {
    /// The report as one JSON object, the form `exec --json` prints and the MCP server
    /// returns. Each output stream is cut to about `max_output` bytes.
    pub fn to_json(&self, max_output: usize) -> Result<Json> {
        let mut fields = vec![
            ("step", Json::from(self.number as u64)),
            ("exit", exit_to_json(self.exit)),
            ("status", Json::from(self.exit.status() as i64)),
        ];
        let mut truncated = false;
        if let Some(captured) = &self.output {
            for (name, stream) in [("stdout", &captured.stdout), ("stderr", &captured.stderr)] {
                let bounded = stream
                    .bounded(max_output, self.number, Reader::CommandLine)
                    .context(|| format!("reading {}", stream.path.display()))?;
                truncated |= bounded.truncated;
                fields.push((name, bounded.text.into()));
            }
        }
        let (wrote, deleted) = self
            .layer
            .as_ref()
            .map_or((0, 0), |layer| (layer.written, layer.deleted));
        fields.extend([
            ("truncated", truncated.into()),
            ("wrote", wrote.into()),
            ("deleted", deleted.into()),
            ("rolled_back", self.rolled_back.into()),
            ("cwd", self.cwd.as_str().into()),
            ("wall_ms", self.usage.wall_ms.into()),
        ]);
        Ok(Json::object(fields))
    }
}

/// A shell line runs through this wrapper, which gets the line and the directory to start in.
///
/// The shell that evaluates the line is the one that then reports, on descriptor 3, the
/// directory and the exported variables it ended with, each terminated by a NUL byte.
/// Descriptor 3 is closed while the line itself runs, so that nothing the line starts writes
/// to it by accident. It is no secret: bash holds a copy at another number meanwhile, and a
/// line that writes a report of its own there and exits sets the directory and the variables
/// of the next line, which `cd` and `export` do as well. The directory to start in can be
/// gone, because an earlier line removed it. The line then runs where the shell already is,
/// and says so.
///
/// The report is what the shell does after the line, so a line that is killed, or that calls
/// `exit`, reports nothing, and the shell's state stays as it was. An `EXIT` trap would
/// report in the second case too, and it is not used on purpose. With an `EXIT` trap set,
/// bash catches SIGINT instead of dying of it. Every program bash starts inherits that
/// handler until the program replaces the process, and a Ctrl-C that arrives in between is
/// taken by the handler and lost. The status is kept in a positional parameter, which no
/// setting of the line can export.
///
/// The `eval` stands on the wrapper's first line. bash numbers the lines of what it evaluates
/// from the line the `eval` is on, so an error in the third line of what was given says
/// "line 3".
const SHELL_WRAPPER: &str = r##"cd -- "$2" 2>/dev/null || printf 'pirca: %s is gone, so this runs in %s\n' "$2" "$PWD" >&2; eval "$1" 3>&-
set -- "$?"
{ printf '%s\0' "$PWD"; env -0; } 2>/dev/null >&3
exit "$1""##;

/// Variables the shell sets by itself on every run. They are not part of what a line changed.
const SHELL_NOISE: &[&str] = &["PWD", "OLDPWD", "SHLVL", "_", "TERM"];

fn shell_program() -> &'static str {
    if Path::new("/bin/bash").exists() || Path::new("/usr/bin/bash").exists() {
        "bash"
    } else {
        "sh"
    }
}

/// Reads what the wrapper wrote on descriptor 3. Anything malformed means "no change known".
/// The variables named in `passing` were given to this one command and are left out.
fn parse_shell_state(bytes: &[u8], passing: &[(String, String)]) -> Option<ShellState> {
    let mut fields = bytes.split(|byte| *byte == 0);
    let cwd = String::from_utf8(fields.next()?.to_vec()).ok()?;
    if !cwd.starts_with('/') {
        return None;
    }
    let mut env = Vec::new();
    for field in fields.filter(|field| !field.is_empty()) {
        let text = String::from_utf8(field.to_vec()).ok()?;
        let (name, value) = text.split_once('=')?;
        if !SHELL_NOISE.contains(&name) && !passing.iter().any(|(given, _)| given == name) {
            env.push((name.to_string(), value.to_string()));
        }
    }
    env.sort();
    Some(ShellState { cwd, env })
}

/// The directory a shell line starts in at state `at`: where the line before it ended. A
/// head that no shell line has run on has no such place yet. Its first line starts where the
/// caller is, as a command typed in any shell would, if that is inside the workspace.
pub fn shell_dir(tree: &Tree, at: usize, root: &Path, caller_dir: Option<&Path>) -> PathBuf {
    match caller_dir {
        Some(dir) if dir.starts_with(root) && !tree.has_shell_line(at) => dir.to_path_buf(),
        _ => PathBuf::from(tree.shell(at).cwd),
    }
}

/// The precise wall clock, in microseconds since the epoch.
pub(crate) fn precise_clock_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_micros() as u64)
}

/// Waits until the clock the kernel stamps files with has passed `entered`, a reading of the
/// precise clock, and returns its reading. The wait is one or two timer ticks at most, a few
/// milliseconds.
///
/// `commit` compares the result with the change times of real files, and the wait is what
/// makes that comparison exact:
///
/// - A file changed before `entered` was read is stamped with that moment at the latest, so
///   its stamp is earlier than the result. The step sees that change, and it is no conflict.
/// - A file changed after this returns is stamped with the file clock or with something
///   later, so its stamp is the result or later. The step may not see it, and it is one.
///
/// The file clock runs up to a tick behind the precise one, and since Linux 6.13 a stamp can
/// be taken from the precise clock. That is why one reading of either clock is not enough.
pub(crate) fn tick_after(entered: u64) -> u64 {
    loop {
        let now = sys::file_clock_us();
        if now > entered {
            return now;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// Holds back the signals that ask pirca to stop, until this is dropped.
///
/// While a command runs, the jail reads those signals and stops the command. Between the
/// command's end and its record in the journal nobody reads them, and one that arrives
/// then would end pirca with a command that ran and no step to show for it. So such a
/// signal waits here. It is delivered once the step is recorded, and ends pirca then.
struct UntilRecorded(sys::SigSet);

impl UntilRecorded {
    fn hold() -> Result<UntilRecorded> {
        Ok(UntilRecorded(sys::block_signals(&sys::stop_signals())?))
    }
}

impl Drop for UntilRecorded {
    fn drop(&mut self) {
        let _ = sys::set_signal_mask(&self.0);
    }
}

/// A command to run on top of a state, apart from what becomes of what it changes.
pub(super) struct Run<'a, 'c> {
    pub program: &'a Program,
    /// Where the command starts. `None` means where the shell of the state is.
    pub cwd: Option<PathBuf>,
    pub caller_dir: Option<PathBuf>,
    pub io: Io,
    pub caller: Option<&'c mut dyn Caller>,
    pub timeout: Option<Duration>,
    pub env: &'a [(String, String)],
}

/// A command that has run and is not recorded.
pub(super) struct Ran {
    pub outcome: jail::Outcome,
    /// The directory that holds what the command changed.
    pub upper: PathBuf,
    pub output: Option<Captured>,
    pub started_us: u64,
    /// The directory the command started in.
    pub started_in: String,
    /// The directory and variables of the shell before the command, and after it when the
    /// command was a shell line that changed them.
    pub shell: ShellState,
    pub new_shell: Option<ShellState>,
    /// What the command ran on stays in place until this is dropped.
    _below: squash::Below,
    _signals: UntilRecorded,
}

/// Runs a command in the jail on top of state `at`, with the scratch space of `head`, whose
/// lock the caller holds. `entered` is a reading of the precise clock from before that lock
/// was taken.
///
/// If the jail cannot be built the command never runs, and the error says so.
pub(super) fn run_on(
    workspace: &Workspace,
    tree: &Tree,
    at: usize,
    head: &str,
    entered: u64,
    run: Run,
) -> Result<Ran> {
    let Run {
        program,
        cwd: start_dir,
        caller_dir,
        io,
        caller,
        timeout,
        env: passing,
    } = run;
    let words = match program {
        Program::Shell(line) => std::slice::from_ref(line),
        Program::Argv(argv) => argv.as_slice(),
    };
    if words.iter().any(|word| word.contains('\0')) {
        return Err(Error::new(
            Kind::Usage,
            "the command holds a NUL character, and no program can be given one in its arguments",
        ));
    }
    let below = squash::below(workspace, tree, at, &|| {
        super::require_layers(workspace, tree, at, None)
    })?;
    super::require_layers(workspace, tree, at, Some(below.layers.len()))?;
    let shell = tree.shell(at);
    let cwd =
        start_dir.unwrap_or_else(|| shell_dir(tree, at, &workspace.root, caller_dir.as_deref()));
    let cwd_text = cwd
        .to_str()
        .ok_or_else(|| Error::new(Kind::Refused, "the working directory is not valid UTF-8"))?
        .to_string();

    let (layers, home, tmp) = (
        workspace.layers_dir(),
        workspace.home_dir(),
        workspace.tmp_dir(head)?,
    );
    let mut upper = PathBuf::new();
    let dirs = Dirs {
        root: &workspace.root,
        layers: &layers,
        squash: below.squash.as_ref().map(|held| held.dir.as_path()),
        home: &home,
        tmp: &tmp,
    };
    let spec = policy::spec(
        &tree.opened.policy,
        &dirs,
        &below.layers,
        &mut |scratch| match scratch {
            Scratch::Root => {
                let dir = workspace.scratch(head, "root", false)?;
                upper = dir.join("upper");
                Ok(dir)
            }
            Scratch::Toolchain(index) => workspace.scratch(head, &format!("tool-{index}"), true),
        },
    )?;

    let (stdio, mut recorder) = match io {
        Io::Terminal => (Stdio::Inherit, None),
        Io::Recorded { echo } => (
            Stdio::Capture,
            Some(Recorder::create(
                &workspace.out_dir(),
                &random_name(8)?,
                echo,
            )?),
        ),
        Io::Dropped => (Stdio::Capture, None),
    };
    let mut env = shell.env.clone();
    env.retain(|(name, _)| !passing.iter().any(|(given, _)| given == name));
    env.extend(passing.iter().cloned());
    let term = match stdio {
        Stdio::Inherit => std::env::var("TERM").unwrap_or_else(|_| "dumb".into()),
        Stdio::Capture => "dumb".into(),
    };
    env.push(("TERM".into(), term));
    // A shell line starts in the root and changes directory itself, so that a directory that
    // no longer exists is something the shell reports and not a jail that cannot be built.
    let (argv, start_in, is_shell) = match program {
        Program::Shell(line) => (
            vec![
                shell_program().to_string(),
                "-c".into(),
                SHELL_WRAPPER.into(),
                "pirca".into(),
                line.clone(),
                cwd_text.clone(),
            ],
            workspace.root.clone(),
            true,
        ),
        Program::Argv(argv) => (argv.clone(), cwd.clone(), false),
    };
    let exec = Exec {
        argv,
        env,
        cwd: start_in,
        stdio,
        side_channel: is_shell,
        timeout,
    };
    let started_us = tick_after(entered);
    let signals = UntilRecorded::hold()?;
    let outcome = match (&mut recorder, caller) {
        (Some(recorder), Some(caller)) => {
            jail::run(&spec, &exec, &mut Attended { recorder, caller })
        }
        (Some(recorder), None) => jail::run(&spec, &exec, recorder),
        (None, _) => jail::run(&spec, &exec, &mut NoSink),
    };
    crash::point("step-ran", 1);
    workspace.tidy(head);
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            // The command never ran, so there is no step and no output to keep.
            if let Some(recorder) = recorder {
                recorder.abandon();
            }
            return Err(error);
        }
    };
    let output = recorder.map(Recorder::finish);
    let new_shell = if is_shell {
        parse_shell_state(&outcome.side_channel, passing).filter(|state| *state != shell)
    } else {
        None
    };
    Ok(Ran {
        outcome,
        upper,
        output,
        started_us,
        started_in: cwd_text,
        shell,
        new_shell,
        _below: below,
        _signals: signals,
    })
}

/// Runs the request's command in the jail, on top of the state its head points at, and records
/// the result as a new state.
///
/// If the jail cannot be built the command never runs and nothing is recorded.
pub fn step(workspace: &Workspace, request: StepRequest) -> Result<StepReport> {
    let StepRequest {
        head,
        program,
        cwd,
        caller_dir,
        io,
        caller,
        timeout,
        keep,
        env,
    } = request;
    let entered = precise_clock_us();
    let _lock = workspace.lock_head(&head, &program.display())?;
    let tree = workspace.load()?;
    require_open(&tree)?;
    let at = tree.head(&head)?;
    let parent = tree.nodes[at].id;
    let ran = run_on(
        workspace,
        &tree,
        at,
        &head,
        entered,
        Run {
            program: &program,
            cwd,
            caller_dir,
            io,
            caller,
            timeout,
            env: &env,
        },
    )?;

    // What will not be kept in any case is not read. Sealing hashes every file.
    let sealed = match keep {
        Keep::Never => None,
        Keep::Always | Keep::IfSucceeded => layer::seal(&ran.upper)?,
    };
    let exit = ran.outcome.exit;
    let kept = keep == Keep::Always || exit.succeeded();
    let layer = match &sealed {
        Some(manifest) if kept => Some(workspace.adopt_layer(&ran.upper, manifest)?),
        _ => None,
    };
    let rolled_back = sealed.is_some() && !kept;

    let ends_in = ran
        .new_shell
        .as_ref()
        .map_or(ran.shell.cwd.clone(), |state| state.cwd.clone());
    let recorded = ran.output.as_ref().map(|captured| Output {
        id: captured.id.clone(),
        stdout_bytes: captured.stdout.total,
        stderr_bytes: captured.stderr.total,
    });
    let step = Step {
        head: head.clone(),
        parent,
        program,
        cwd: ran.started_in.clone(),
        env,
        keep,
        started_us: ran.started_us,
        exit,
        usage: ran.outcome.usage,
        layer: layer.clone(),
        shell: ran.new_shell.clone(),
        output: recorded,
    };
    let (tree, ()) = workspace.transact(|tree| {
        // The head lock is held, so nothing else can have moved this head. Checking costs
        // nothing and turns a broken assumption into an error instead of a wrong journal.
        if tree.head(&step.head)? != at {
            return Err(Error::new(
                Kind::Busy,
                format!("head {:?} moved while the command ran", step.head),
            ));
        }
        Ok((vec![Event::Stepped(step)], ()))
    })?;
    let number = tree.head(&head)?;
    Ok(StepReport {
        number,
        exit,
        usage: ran.outcome.usage,
        layer,
        rolled_back,
        output: ran.output.clone(),
        started_in: ran.started_in.clone(),
        cwd: ends_in,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shell_state_is_the_directory_then_the_exported_variables() {
        let state = parse_shell_state(
            b"/r/src\0B=2\0A=x=y\0PWD=/r/src\0SHLVL=1\0_=/usr/bin/env\0",
            &[],
        )
        .unwrap();
        assert_eq!(state.cwd, "/r/src");
        assert_eq!(
            state.env,
            [
                ("A".to_string(), "x=y".to_string()),
                ("B".to_string(), "2".to_string())
            ]
        );
        // A variable that was given to this one command is not something the line set.
        let state = parse_shell_state(
            b"/r\0A=1\0PIRCA_LANE=2\0",
            &[("PIRCA_LANE".to_string(), "2".to_string())],
        )
        .unwrap();
        assert_eq!(state.env, [("A".to_string(), "1".to_string())]);
    }

    #[test]
    fn a_value_may_contain_newlines() {
        let state = parse_shell_state(b"/r\0MULTI=one\ntwo\0", &[]).unwrap();
        assert_eq!(state.env, [("MULTI".to_string(), "one\ntwo".to_string())]);
    }

    /// The change time of a file, as `commit` reads it.
    fn stamp(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).unwrap();
        meta.ctime() as u64 * 1_000_000 + meta.ctime_nsec() as u64 / 1000
    }

    #[test]
    fn a_step_start_falls_between_the_files_written_before_it_and_after_it() {
        let dir = crate::testing::TempDir::new("clock");
        let path = dir.path().join("probe");
        for round in 0..300 {
            std::fs::write(&path, "before").unwrap();
            // Looking at a file makes its next stamp a precise one on Linux 6.13 and later.
            // That is the case that a single reading of the file clock gets wrong.
            stamp(&path);
            std::fs::write(&path, "just before the step").unwrap();
            let before = stamp(&path);
            let started = tick_after(precise_clock_us());
            assert!(before < started, "round {round}: a file written before the step is stamped {before}, and the step started at {started}");
            std::fs::write(&path, "after the step started").unwrap();
            let after = stamp(&path);
            assert!(after >= started, "round {round}: a file written after the step started is stamped {after}, before {started}");
        }
    }

    #[test]
    fn garbage_on_the_side_channel_means_no_state() {
        assert!(parse_shell_state(b"", &[]).is_none());
        assert!(parse_shell_state(b"relative/path\0A=1\0", &[]).is_none());
        assert!(parse_shell_state(b"/r\0no-equals-sign\0", &[]).is_none());
        assert!(parse_shell_state(b"/r\0A=\xff\xfe\0", &[]).is_none());
    }
}

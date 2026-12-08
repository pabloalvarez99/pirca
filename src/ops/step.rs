//! Running one command as one step.

use super::require_open;
use crate::error::{Error, Kind, Result};
use crate::jail::{self, Exec, Exit, Sink, Stdio, Usage};
use crate::policy::{self, Dirs, Scratch};
use crate::store::journal::{Event, LayerRef, Output, Program, ShellState, Step};
use crate::store::{layer, Workspace};
use crate::sys;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub struct StepRequest {
    pub head: String,
    pub program: Program,
    /// Where the command starts. `None` means where the head's shell is.
    pub cwd: Option<PathBuf>,
    pub stdio: Stdio,
    pub timeout: Option<Duration>,
    /// Keep nothing the command changed unless it exits with status 0.
    pub atomic: bool,
    /// Where the captured output was stored, if the caller stored it.
    pub output: Option<Output>,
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
}

/// A shell line runs through this wrapper. The line is evaluated in the same shell that then
/// reports, on descriptor 3, the directory and the exported variables it ended with, each
/// terminated by a NUL byte. Descriptor 3 is closed while the line itself runs.
const SHELL_WRAPPER: &str = r#"trap '__pirca_status=$?; { printf "%s\0" "$PWD"; env -0; } >&3 2>/dev/null; exit $__pirca_status' EXIT; eval "$1" 3>&-"#;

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
fn parse_shell_state(bytes: &[u8]) -> Option<ShellState> {
    let mut fields = bytes.split(|byte| *byte == 0);
    let cwd = String::from_utf8(fields.next()?.to_vec()).ok()?;
    if !cwd.starts_with('/') {
        return None;
    }
    let mut env = Vec::new();
    for field in fields.filter(|field| !field.is_empty()) {
        let text = String::from_utf8(field.to_vec()).ok()?;
        let (name, value) = text.split_once('=')?;
        if !SHELL_NOISE.contains(&name) {
            env.push((name.to_string(), value.to_string()));
        }
    }
    env.sort();
    Some(ShellState { cwd, env })
}

/// The precise wall clock, in microseconds since the epoch.
pub(crate) fn precise_clock_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_micros() as u64)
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

/// Runs the request's command in the jail, on top of the state its head points at, and records
/// the result as a new state.
///
/// If the jail cannot be built the command never runs and nothing is recorded.
pub fn step(workspace: &Workspace, request: StepRequest, sink: &mut dyn Sink) -> Result<StepReport> {
    let entered = precise_clock_us();
    let display = request.program.display();
    let _lock = workspace.lock_head(&request.head, &display)?;
    let tree = workspace.load()?;
    require_open(&tree)?;
    let at = tree.head(&request.head)?;
    let parent = tree.nodes[at].id;
    super::require_layers(workspace, &tree, at)?;
    let chain: Vec<String> = tree.chain(at).iter().map(|layer| layer.id.clone()).collect();
    let shell = tree.shell(at);
    let cwd = request.cwd.clone().unwrap_or_else(|| PathBuf::from(&shell.cwd));

    let (layers, home, tmp) = (workspace.layers_dir(), workspace.home_dir(), workspace.tmp_dir());
    let mut upper = PathBuf::new();
    let spec = policy::spec(&tree.opened.policy, &Dirs { root: &workspace.root, layers: &layers, home: &home, tmp: &tmp }, &chain, &mut |scratch| match scratch {
        Scratch::Root => {
            let dir = workspace.scratch(&request.head, "root", false)?;
            upper = dir.join("upper");
            Ok(dir)
        }
        Scratch::Toolchain(index) => workspace.scratch(&request.head, &format!("tool-{index}"), true),
    })?;

    let mut env = shell.env.clone();
    let term = match request.stdio {
        Stdio::Inherit => std::env::var("TERM").unwrap_or_else(|_| "dumb".into()),
        Stdio::Capture => "dumb".into(),
    };
    env.push(("TERM".into(), term));
    let (argv, is_shell) = match &request.program {
        Program::Shell(line) => (vec![shell_program().to_string(), "-c".into(), SHELL_WRAPPER.into(), "pirca".into(), line.clone()], true),
        Program::Argv(argv) => (argv.clone(), false),
    };
    let exec = Exec { argv, env, cwd: cwd.clone(), stdio: request.stdio, side_channel: is_shell, timeout: request.timeout };
    let started_us = tick_after(entered);
    let outcome = jail::run(&spec, &exec, sink);
    workspace.tidy(&request.head);
    let outcome = outcome?;

    let sealed = layer::seal(&upper)?;
    let keep = !request.atomic || outcome.exit.succeeded();
    let layer = match &sealed {
        Some(manifest) if keep => Some(workspace.adopt_layer(&upper, manifest)?),
        _ => None,
    };
    let rolled_back = sealed.is_some() && !keep;

    let new_shell = if is_shell { parse_shell_state(&outcome.side_channel).filter(|state| *state != shell) } else { None };
    let cwd_text = cwd.to_str().ok_or_else(|| Error::new(Kind::Refused, "the working directory is not valid UTF-8"))?.to_string();
    let step = Step { head: request.head.clone(), parent, program: request.program, cwd: cwd_text, started_us, exit: outcome.exit, usage: outcome.usage, layer: layer.clone(), shell: new_shell, output: request.output };
    let (tree, ()) = workspace.transact(|tree| {
        // The head lock is held, so nothing else can have moved this head. Checking costs
        // nothing and turns a broken assumption into an error instead of a wrong journal.
        if tree.head(&step.head)? != at {
            return Err(Error::new(Kind::Busy, format!("head {:?} moved while the command ran", step.head)));
        }
        Ok((vec![Event::Stepped(step)], ()))
    })?;
    let number = tree.head(&request.head)?;
    Ok(StepReport { number, exit: outcome.exit, usage: outcome.usage, layer, rolled_back })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shell_state_is_the_directory_then_the_exported_variables() {
        let state = parse_shell_state(b"/r/src\0B=2\0A=x=y\0PWD=/r/src\0SHLVL=1\0_=/usr/bin/env\0").unwrap();
        assert_eq!(state.cwd, "/r/src");
        assert_eq!(state.env, [("A".to_string(), "x=y".to_string()), ("B".to_string(), "2".to_string())]);
    }

    #[test]
    fn a_value_may_contain_newlines() {
        let state = parse_shell_state(b"/r\0MULTI=one\ntwo\0").unwrap();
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
        assert!(parse_shell_state(b"").is_none());
        assert!(parse_shell_state(b"relative/path\0A=1\0").is_none());
        assert!(parse_shell_state(b"/r\0no-equals-sign\0").is_none());
        assert!(parse_shell_state(b"/r\0A=\xff\xfe\0").is_none());
    }
}

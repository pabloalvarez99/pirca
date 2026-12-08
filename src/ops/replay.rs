//! Running steps again, to see whether they do the same.
//!
//! The journal says what each command was, where it started, what its shell had set, and
//! which state it ran on. That is all it takes to run the command again on that state.
//! `replay` does so for the steps behind a head, and compares what each command changes
//! this time with the layer it left the first time, by their hashes.
//!
//! A step that comes out the same is one whose record explains its files: they are what the
//! command makes of the state before it. A step that does not depends on something no state
//! holds, such as the clock, the network or chance.
//!
//! Nothing is recorded and no state is made. The commands run in scratch space of their own,
//! with an empty `/tmp`, and what they write is dropped once it has been compared.

use super::require_open;
use super::step::{self, Io, Keep, Ran, Run};
use super::verify::a_few;
use crate::error::{Context, Error, Kind, Result};
use crate::jail::Exit;
use crate::store::journal::Step;
use crate::store::layer::{self, Difference, Manifest};
use crate::store::Workspace;
use std::path::PathBuf;
use std::time::Duration;

pub struct ReplayRequest {
    pub head: String,
    /// The steps to run again. Empty means every step behind the head, oldest first.
    pub steps: Vec<usize>,
    /// The longest any one command may run.
    pub timeout: Option<Duration>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The command ended the same way and changed the same paths to the same bytes.
    Same,
    Differs {
        /// How the command ended this time, when that is not how it ended the first time.
        exit: Option<Exit>,
        /// The paths that came out different, a few of them.
        paths: Vec<String>,
    },
    /// The step was not run again, and why.
    Skipped(&'static str),
}

#[derive(Clone, Debug)]
pub struct Replayed {
    pub step: usize,
    pub verdict: Verdict,
    pub wall_ms: u64,
}

#[derive(Debug)]
pub struct Report {
    pub steps: Vec<Replayed>,
    /// The signal that stopped the replay before it was through.
    pub stopped: Option<i32>,
}

/// The name of the scratch space a replay of `head` runs in. No person can give a head a
/// name with a dot in it.
fn scratch_head(head: &str) -> String {
    format!("{head}.replay")
}

/// Runs the steps again and calls `tell` with each one as it ends.
pub fn replay(
    workspace: &Workspace,
    request: &ReplayRequest,
    tell: &mut dyn FnMut(&Replayed, &Step),
) -> Result<Report> {
    let scratch = scratch_head(&request.head);
    let _lock = workspace.lock_head(&scratch, "replay")?;
    let tree = workspace.load()?;
    require_open(&tree)?;
    let mut numbers = request.steps.clone();
    if numbers.is_empty() {
        numbers = tree.ancestry(tree.head(&request.head)?);
        numbers.reverse();
    }
    let chosen: Vec<(usize, usize, &Step)> = numbers
        .into_iter()
        .filter_map(|number| {
            let node = tree.nodes.get(number)?;
            Some((number, node.parent?, node.step.as_ref()?))
        })
        .collect();
    if let Some(unknown) = request
        .steps
        .iter()
        .find(|number| !chosen.iter().any(|(known, _, _)| known == *number))
    {
        return Err(Error::new(
            Kind::Usage,
            format!("there is no step {unknown} to run again. `pirca log --all` lists the steps."),
        ));
    }

    let clear = || {
        layer::remove_tree(&workspace.head_dir(&scratch))
            .context(|| format!("clearing {}", workspace.head_dir(&scratch).display()))
    };
    clear()?;
    let mut report = Report {
        steps: Vec::new(),
        stopped: None,
    };
    for (number, parent, recorded) in chosen {
        // What a command had changed by the moment it was stopped is not a result.
        if matches!(recorded.exit, Exit::TimedOut | Exit::Interrupted(_)) {
            let replayed = Replayed {
                step: number,
                verdict: Verdict::Skipped(
                    "it was stopped before it ended, so what it had changed by then is chance",
                ),
                wall_ms: 0,
            };
            tell(&replayed, recorded);
            report.steps.push(replayed);
            continue;
        }
        let run = Run {
            program: &recorded.program,
            cwd: Some(PathBuf::from(&recorded.cwd)),
            caller_dir: None,
            io: Io::Dropped,
            caller: None,
            timeout: request.timeout,
            env: &recorded.env,
        };
        let ran = step::run_on(
            workspace,
            &tree,
            parent,
            &scratch,
            step::precise_clock_us(),
            run,
        )?;
        if let Exit::Interrupted(signal) = ran.outcome.exit {
            report.stopped = Some(signal);
            break;
        }
        let replayed = Replayed {
            step: number,
            verdict: compare(workspace, recorded, &ran)?,
            wall_ms: ran.outcome.usage.wall_ms,
        };
        tell(&replayed, recorded);
        report.steps.push(replayed);
    }
    clear()?;
    Ok(report)
}

/// Compares a command that ran again with the record of its first run.
fn compare(workspace: &Workspace, recorded: &Step, ran: &Ran) -> Result<Verdict> {
    let exit = (ran.outcome.exit != recorded.exit).then_some(ran.outcome.exit);
    // The record holds what the command changed only if that was kept.
    let files_recorded = match recorded.keep {
        Keep::Always => true,
        Keep::IfSucceeded => recorded.exit.succeeded(),
        Keep::Never => false,
    };
    let mut paths = Vec::new();
    if files_recorded {
        let now = layer::seal(&ran.upper)?.unwrap_or_default();
        let before = match &recorded.layer {
            Some(layer) if layer.digest == now.digest() => {
                return Ok(if exit.is_none() {
                    Verdict::Same
                } else {
                    Verdict::Differs { exit, paths }
                })
            }
            Some(layer) => workspace.manifest(layer)?,
            None => Manifest::default(),
        };
        paths = a_few(
            before
                .differences(&now)
                .into_iter()
                .map(|(path, difference)| {
                    let path = path.display();
                    match difference {
                        Difference::Missing => format!("{path} is left alone this time"),
                        Difference::Added => format!("{path} is changed this time only"),
                        Difference::Other => format!("{path} comes out different"),
                        Difference::Mode { here, there } => {
                            format!("{path} comes out with mode {there:o}, not {here:o}")
                        }
                    }
                }),
        );
    }
    Ok(if exit.is_none() && paths.is_empty() {
        Verdict::Same
    } else {
        Verdict::Differs { exit, paths }
    })
}

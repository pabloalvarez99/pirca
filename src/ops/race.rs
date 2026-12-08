//! A race: several attempts at one thing, all from the same state. The first attempt that
//! passes becomes the head's next step.
//!
//! A race adds nothing to what a workspace is. Each lane is a head of its own, forked where
//! the racing head stands. A lane runs the line as one step on its head, and then the judge
//! as a second step whose changes are dropped. When a lane passes, the racing head moves
//! onto that lane's first step and the lanes' heads are dropped. The journal records all of
//! it with the events it already had: forks, steps, a move and drops.
//!
//! The lanes run at the same time, each in a process of its own. pirca starts no thread, so
//! the supervisor forks. A lane is this program on a copy of its memory, and it does what
//! `pirca exec` on the lane's head would do. What a lane did is not sent back. It is in the
//! journal, and the supervisor reads it there once the lane's process has ended. A lane
//! says two things through a pipe while it runs, because they are in no journal: that it
//! has to wait for a slot, and that pirca could not run it. Only the supervisor speaks to
//! whoever started the race.
//!
//! The kernel ties everything a lane holds to the lane's process: its slot, the lock on its
//! head, and its jail. It also tells every lane when the supervisor dies. A race that is
//! killed at any point therefore leaves lanes that stop by themselves and heads that the
//! next race on the same head removes.

use super::admit::{self, Limits, Wait};
use super::step::{self, Caller, Io, Keep, StepRequest};
use super::{require_layers, require_open};
use crate::error::{Context, Error, Kind, Result};
use crate::jail::Exit;
use crate::json::Json;
use crate::store::journal::{Event, LayerRef, Program};
use crate::store::tree::Tree;
use crate::store::{layer, Workspace};
use crate::sys;
use std::io::{PipeReader, PipeWriter, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// The most lanes one race may have. Each lane is a process with a jail of its own.
pub const MOST_LANES: usize = 256;

/// The shell lines of a race. A value of this type has lines that make a race.
pub struct RaceLines {
    /// The line of each lane, lane 1 first.
    lanes: Vec<String>,
    /// The line that says whether a lane passes, by its exit status. Without one, the exit
    /// status of the lane's own line says.
    judge: Option<String>,
}

impl RaceLines {
    /// A race in which each lane has a line of its own.
    pub fn new(lanes: Vec<String>, judge: Option<String>) -> Result<RaceLines> {
        check_count(lanes.len())?;
        // An empty line exits with status 0. As a lane's line it would pass by doing
        // nothing, and as the judge it would pass every lane.
        if let Some(lane) = lanes.iter().position(|line| line.trim().is_empty()) {
            return Err(Error::new(
                Kind::Usage,
                format!("the line of lane {} is empty", lane + 1),
            ));
        }
        if judge.as_ref().is_some_and(|judge| judge.trim().is_empty()) {
            return Err(Error::new(Kind::Usage, "the judge is an empty line, which would pass every lane. Leave the judge out to let each lane's own exit status say."));
        }
        Ok(RaceLines { lanes, judge })
    }

    /// A race in which every lane runs the same line. The line is told the lane's number.
    pub fn same(line: String, lanes: usize, judge: Option<String>) -> Result<RaceLines> {
        check_count(lanes)?;
        RaceLines::new(vec![line; lanes], judge)
    }

    /// What the head is busy with, for whoever finds it held.
    fn display(&self) -> String {
        match self.lanes.as_slice() {
            [first, rest @ ..] if rest.iter().all(|line| line == first) => {
                format!("a race of {first}")
            }
            lanes => format!("a race of {} lines", lanes.len()),
        }
    }
}

fn check_count(lanes: usize) -> Result<()> {
    if (1..=MOST_LANES).contains(&lanes) {
        Ok(())
    } else {
        Err(Error::new(
            Kind::Usage,
            format!("a race has from 1 to {MOST_LANES} lanes, and this one asks for {lanes}"),
        ))
    }
}

pub struct RaceRequest {
    /// The head that races. It does not move unless a lane passes.
    pub head: String,
    pub lines: RaceLines,
    /// The time limit of a line, and of the judge.
    pub timeout: Option<Duration>,
    /// Where the caller is. See [`step::shell_dir`].
    pub caller_dir: Option<PathBuf>,
    /// The directory of the machine's slot files, and what they allow.
    pub slots: PathBuf,
    pub limits: Limits,
}

/// One command of a lane, as the journal recorded it.
#[derive(Clone, Debug, PartialEq)]
pub struct Ran {
    pub step: usize,
    pub exit: Exit,
    pub wall_ms: u64,
    pub layer: Option<LayerRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Passed,
    Failed,
    /// The lane was told to stop before there was a verdict.
    Stopped,
    /// pirca could not run the lane. Its process ended this way.
    Broken(sys::WaitStatus),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lane {
    /// Lanes are numbered from 1.
    pub number: usize,
    /// The line, if it ran far enough to be recorded.
    pub attempt: Option<Ran>,
    /// The judge, if the race has one and it ran far enough to be recorded.
    pub judgment: Option<Ran>,
    pub verdict: Verdict,
}

pub struct RaceReport {
    /// The step the race started from.
    pub from: usize,
    /// The lane that won and the step the head moved to, if a lane won.
    pub winner: Option<(usize, usize)>,
    /// The lanes in the order they ended.
    pub lanes: Vec<Lane>,
    pub wall_ms: u64,
    /// The signal that told pirca to stop the race, if one did.
    pub interrupted: Option<i32>,
}

/// What happens during a race, for whoever shows it. All of it is told by the supervisor.
pub enum Progress<'a> {
    Started {
        from: usize,
    },
    Waits {
        lane: usize,
        wait: Wait,
    },
    /// pirca could not run the lane, and this is why.
    Broke {
        lane: usize,
        why: &'a str,
    },
    Ended(&'a Lane),
}

/// The name of a lane's head. No person can give a head a name with a dot in it, so a head
/// with such a name is a lane, and a leftover one cannot be mistaken for someone's work.
pub fn lane_name(head: &str, lane: usize) -> String {
    format!("{head}.{lane}")
}

fn is_lane_of(name: &str, head: &str) -> bool {
    name.strip_prefix(head)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// The most bytes of one thing a lane says. The kernel keeps a write to a pipe whole up to
/// this size, so two lanes that speak at once do not run into each other.
const NEWS_LIMIT: usize = 4096;

/// Says one thing to the supervisor: the lane's number and these fields, as a line of JSON.
/// Returns false when that is too long to say in one write, and then nothing was said.
fn say(news: &PipeWriter, lane: usize, fields: Vec<(&'static str, Json)>) -> bool {
    let mut line = Json::object(
        [("lane", Json::from(lane as u64))]
            .into_iter()
            .chain(fields),
    )
    .to_string();
    line.push('\n');
    let fits = line.len() <= NEWS_LIMIT;
    if fits {
        let _ = (&*news).write_all(line.as_bytes());
    }
    fits
}

/// What the lanes have said, as the supervisor reads it.
struct News {
    from: PipeReader,
    /// The start of a line whose end has not arrived yet.
    partial: Vec<u8>,
    ended: bool,
}

impl News {
    /// Takes in what has arrived and tells it on.
    fn read(&mut self, tell: &mut dyn FnMut(Progress)) -> Result<()> {
        let mut buffer = [0u8; NEWS_LIMIT];
        while !self.ended {
            match sys::read_some(self.from.as_fd(), &mut buffer)? {
                Some(0) => self.ended = true,
                Some(count) => self.partial.extend_from_slice(&buffer[..count]),
                None => break,
            }
        }
        while let Some(end) = self.partial.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=end).collect();
            let Ok(said) = Json::parse(String::from_utf8_lossy(&line).trim_end()) else {
                continue;
            };
            let Some(lane) = said
                .get("lane")
                .and_then(Json::as_u64)
                .map(|lane| lane as usize)
            else {
                continue;
            };
            if let Some(wait) = Wait::from_fields(&said) {
                tell(Progress::Waits { lane, wait });
            } else if let Some(why) = said.get("broke").and_then(Json::as_str) {
                tell(Progress::Broke { lane, why });
            }
        }
        Ok(())
    }
}

/// A lane that is still running.
struct Runner {
    lane: usize,
    pid: sys::Pid,
    pidfd: OwnedFd,
    /// True once the supervisor has told it to stop.
    told: bool,
}

impl RaceRequest {
    fn lanes(&self) -> usize {
        self.lines.lanes.len()
    }
}

/// Runs the race and returns what every lane did. The head has moved if a lane won.
///
/// `caller` is whoever asked, when they can call the race off while it runs. A race that is
/// called off ends as one that a signal stopped.
pub fn race(
    workspace: &Workspace,
    request: &RaceRequest,
    caller: Option<&mut dyn Caller>,
    tell: &mut dyn FnMut(Progress),
) -> Result<RaceReport> {
    let started = Instant::now();
    // Held for the whole race. Nobody else steps on this head, and no second race makes
    // lanes for it.
    let lock = workspace.lock_head(&request.head, &request.lines.display())?;
    let from = set_out(workspace, request)?;
    tell(Progress::Started { from });

    // Signals aimed at the supervisor arrive through a descriptor, so that it can stop the
    // lanes and tidy up before it stops itself.
    let watched = sys::stop_signals();
    let previous = sys::block_signals(&watched)?;
    let signals = sys::signal_fd(&watched)?;
    let supervised = supervise(workspace, request, from, &previous, &signals, caller, tell);
    let settled = supervised.and_then(|(lanes, winner, interrupted)| {
        settle(workspace, request, winner.map(|(_, step)| step))?;
        Ok(RaceReport {
            from,
            winner,
            lanes,
            wall_ms: started.elapsed().as_millis() as u64,
            interrupted,
        })
    });
    sys::set_signal_mask(&previous)?;
    drop(lock);
    settled
}

/// Drops the lanes an earlier race on this head left behind, and forks this race's lanes
/// where the head stands. Returns that step.
fn set_out(workspace: &Workspace, request: &RaceRequest) -> Result<usize> {
    // The racing head is held, so a lane found here belongs to no running race. It is what
    // a race left when its supervisor was killed. Its process may still be stopping.
    let left: Vec<String> = workspace
        .load()?
        .heads
        .keys()
        .filter(|name| is_lane_of(name, &request.head))
        .cloned()
        .collect();
    let mut held = Vec::new();
    for name in &left {
        let lock = workspace.lock_head(name, "a race that is starting");
        held.push(lock.map_err(|error| {
            Error::new(
                error.kind,
                format!("a lane of an earlier race has not stopped yet. {error}"),
            )
        })?);
    }
    let (_, from) = workspace.transact(|tree| {
        require_open(tree)?;
        let from = tree.head(&request.head)?;
        require_layers(workspace, tree, from, None)?;
        let found: Vec<&String> = tree
            .heads
            .keys()
            .filter(|name| is_lane_of(name, &request.head))
            .collect();
        if found.iter().any(|name| !left.contains(name)) {
            return Err(Error::new(
                Kind::Busy,
                format!("another race on head {:?} has just started", request.head),
            ));
        }
        let mut events: Vec<Event> = found
            .into_iter()
            .map(|name| Event::Dropped { head: name.clone() })
            .collect();
        events.extend((1..=request.lanes()).map(|lane| Event::Forked {
            head: lane_name(&request.head, lane),
            at: tree.nodes[from].id,
        }));
        Ok((events, from))
    })?;
    drop(held);
    // A lane starts with nothing of its own: no half-written layer, no toolchain changes and
    // an empty /tmp.
    for name in left
        .into_iter()
        .chain((1..=request.lanes()).map(|lane| lane_name(&request.head, lane)))
    {
        let dir = workspace.head_dir(&name);
        layer::remove_tree(&dir).context(|| format!("clearing {}", dir.display()))?;
    }
    Ok(from)
}

/// Starts every lane and waits for them all. Returns the lanes in the order they ended, the
/// winner as lane and step, and the signal that stopped the race if one did.
#[allow(clippy::type_complexity)]
fn supervise(
    workspace: &Workspace,
    request: &RaceRequest,
    from: usize,
    previous: &sys::SigSet,
    signals: &OwnedFd,
    mut caller: Option<&mut dyn Caller>,
    tell: &mut dyn FnMut(Progress),
) -> Result<(Vec<Lane>, Option<(usize, usize)>, Option<i32>)> {
    std::io::stdout().flush().ok();
    std::io::stderr().flush().ok();
    let supervisor = std::process::id();
    let (from_lanes, to_supervisor) = std::io::pipe()?;
    sys::set_nonblocking(from_lanes.as_fd(), true)?;
    let mut news = News {
        from: from_lanes,
        partial: Vec::new(),
        ended: false,
    };
    let mut running: Vec<Runner> = Vec::new();
    // A lane that cannot be started ends the race. The lanes already running are stopped
    // and waited for like any others, so that what they did is recorded and tidied up.
    let mut failed = None;
    for lane in 1..=request.lanes() {
        match sys::clone3(0) {
            Ok(sys::Fork::Child) => sys::exit_now(lane_process(
                workspace,
                request,
                lane,
                supervisor,
                previous,
                &to_supervisor,
            )),
            Ok(sys::Fork::Parent { pid, pidfd }) => running.push(Runner {
                lane,
                pid,
                pidfd,
                told: false,
            }),
            Err(error) => {
                failed = Some(Error::new(
                    Kind::Io,
                    format!("starting lane {lane}: {error}"),
                ));
                stop(&mut running);
                break;
            }
        }
    }

    // Only the lanes write to the pipe from here on, so it ends when the last of them has.
    drop(to_supervisor);

    let (mut lanes, mut winner, mut interrupted) = (Vec::new(), None, None);
    while !running.is_empty() {
        const SIGNALS: usize = 0;
        const CALLER: usize = 1;
        const LANES: usize = 3;
        let mut fds = vec![
            sys::PollFd::readable(signals.as_raw_fd()),
            sys::PollFd::readable(
                caller
                    .as_ref()
                    .and_then(|caller| caller.speaks_on())
                    .unwrap_or(-1),
            ),
            // Watched so that the wait ends when a lane speaks. What the lanes said is read
            // after every wait, whether or not this one was ready.
            sys::PollFd::readable(if news.ended {
                -1
            } else {
                news.from.as_raw_fd()
            }),
        ];
        fds.extend(
            running
                .iter()
                .map(|runner| sys::PollFd::readable(runner.pidfd.as_raw_fd())),
        );
        sys::poll_fds(&mut fds, -1)?;
        // A lane speaks before it ends. A lane that is seen to have ended has said all it
        // had to say, so reading here tells what it said before its end is told.
        news.read(tell)?;
        if fds[SIGNALS].is_ready() {
            while let Some(signal) = sys::read_signal(signals.as_fd())? {
                interrupted.get_or_insert(signal);
            }
        }
        if let Some(caller) = &mut caller {
            if fds[CALLER].is_ready() {
                caller.hear();
            }
            if let Some(signal) = caller.called_off() {
                interrupted.get_or_insert(signal);
            }
        }
        if interrupted.is_some() {
            stop(&mut running);
        }
        // Lanes that ended in the same instant are taken in the order of their numbers.
        let ended: Vec<usize> = running
            .iter()
            .zip(&fds[LANES..])
            .filter(|(_, fd)| fd.is_ready())
            .map(|(runner, _)| runner.lane)
            .collect();
        for number in ended {
            let index = running
                .iter()
                .position(|runner| runner.lane == number)
                .expect("a lane that ended was running");
            let runner = running.remove(index);
            let (status, _) =
                sys::wait4_pid(runner.pid, false)?.expect("a wait that blocks returns a status");
            let lane = read_lane(
                &workspace.load()?,
                request,
                from,
                number,
                runner.told,
                status,
            );
            // A verdict that comes after the race was told to stop is too late to win.
            if let (Verdict::Passed, None, None, None, Some(attempt)) =
                (lane.verdict, winner, interrupted, &failed, &lane.attempt)
            {
                winner = Some((number, attempt.step));
                stop(&mut running);
            }
            tell(Progress::Ended(&lane));
            lanes.push(lane);
        }
    }
    if let Some(error) = failed {
        settle(workspace, request, None)?;
        return Err(error);
    }
    Ok((lanes, winner, interrupted))
}

/// Tells every lane that has not been told yet to stop. A lane that is running a command
/// stops it, records the step and ends, as any pirca command does on SIGTERM. A lane that
/// waits for a slot ends at once.
fn stop(running: &mut [Runner]) {
    for runner in running.iter_mut().filter(|runner| !runner.told) {
        sys::send_signal(runner.pid, sys::SIGTERM).ok();
        runner.told = true;
    }
}

/// What a lane's process does, from the fork to its exit status.
fn lane_process(
    workspace: &Workspace,
    request: &RaceRequest,
    lane: usize,
    supervisor: u32,
    previous: &sys::SigSet,
    news: &PipeWriter,
) -> i32 {
    // The lane takes signals as pirca does when it starts, and it must not outlive the
    // supervisor. If the supervisor died before the kernel was asked to tell, nobody will.
    let bound =
        sys::set_signal_mask(previous).and_then(|()| sys::set_parent_death_signal(sys::SIGTERM));
    if bound.is_err() || std::os::unix::process::parent_id() != supervisor {
        return 125;
    }
    match run_lane(workspace, request, lane, news) {
        Ok(()) => 0,
        Err(error) => {
            // A long explanation is cut until it fits in one write.
            let mut kept = error.message.chars().count();
            while !say(
                news,
                lane,
                vec![(
                    "broke",
                    error.message.chars().take(kept).collect::<String>().into(),
                )],
            ) && kept > 0
            {
                kept /= 2;
            }
            error.exit_code()
        }
    }
}

fn run_lane(
    workspace: &Workspace,
    request: &RaceRequest,
    lane: usize,
    news: &PipeWriter,
) -> Result<()> {
    let doing = format!("lane {lane} of a race on {}", workspace.root.display());
    let _slot = admit::admit(
        &request.slots,
        &request.limits,
        &doing,
        &mut admit::Host,
        |wait| {
            say(news, lane, wait.to_fields());
        },
    )?;
    let run = |line: &str, cwd: Option<PathBuf>, keep: Keep| {
        step::step(
            workspace,
            StepRequest {
                head: lane_name(&request.head, lane),
                program: Program::Shell(line.to_string()),
                cwd,
                caller_dir: request.caller_dir.clone(),
                io: Io::Recorded { echo: false },
                caller: None,
                timeout: request.timeout,
                keep,
                env: vec![("PIRCA_LANE".to_string(), lane.to_string())],
            },
        )
    };
    let attempt = run(&request.lines.lanes[lane - 1], None, Keep::Always)?;
    let Some(judge) = &request.lines.judge else {
        return Ok(());
    };
    if matches!(attempt.exit, Exit::Interrupted(_)) {
        return Ok(());
    }
    // The judge starts where the line started, in every lane, wherever the line went.
    run(judge, Some(PathBuf::from(&attempt.started_in)), Keep::Never)?;
    Ok(())
}

/// What a lane did, read from the journal after its process ended with `ended`.
fn read_lane(
    tree: &Tree,
    request: &RaceRequest,
    from: usize,
    number: usize,
    told: bool,
    ended: sys::WaitStatus,
) -> Lane {
    let steps = lane_steps(tree, &lane_name(&request.head, number), from);
    let ran = |index: usize| {
        let step = *steps.get(index)?;
        let recorded = tree.nodes[step].step.as_ref()?;
        Some(Ran {
            step,
            exit: recorded.exit,
            wall_ms: recorded.usage.wall_ms,
            layer: recorded.layer.clone(),
        })
    };
    let attempt = ran(0);
    let judgment = request.lines.judge.as_ref().and_then(|_| ran(1));
    let decisive = if request.lines.judge.is_some() {
        &judgment
    } else {
        &attempt
    };
    let verdict = verdict(
        decisive.as_ref().map(|ran| ran.exit),
        attempt.as_ref().map(|ran| ran.exit),
        told,
        ended,
    );
    Lane {
        number,
        attempt,
        judgment,
        verdict,
    }
}

/// The steps a lane made since the race started, oldest first.
fn lane_steps(tree: &Tree, name: &str, from: usize) -> Vec<usize> {
    let Some(at) = tree.heads.get(name) else {
        return Vec::new();
    };
    let path = tree.ancestry(*at);
    let Some(since) = path.iter().position(|step| *step == from) else {
        return Vec::new();
    };
    path[..since].iter().rev().copied().collect()
}

/// The verdict on a lane. `decisive` is how the command that decides ended: the judge when
/// the race has one, and the line otherwise.
fn verdict(
    decisive: Option<Exit>,
    attempt: Option<Exit>,
    told: bool,
    ended: sys::WaitStatus,
) -> Verdict {
    // A signal that asks a process to stop ends a lane that is not running a command, such
    // as one that waits for a slot. Ctrl-C reaches the lanes without the supervisor.
    let asked_to_stop = matches!(
        ended,
        sys::WaitStatus::Signaled(sys::SIGINT | sys::SIGTERM | sys::SIGHUP | sys::SIGQUIT)
    );
    match decisive {
        Some(Exit::Interrupted(_)) => Verdict::Stopped,
        Some(exit) if exit.succeeded() => Verdict::Passed,
        Some(_) => Verdict::Failed,
        None if told || asked_to_stop || matches!(attempt, Some(Exit::Interrupted(_))) => {
            Verdict::Stopped
        }
        None => Verdict::Broken(ended),
    }
}

/// Ends the race in the journal: the head moves onto the winner's step if there is one, and
/// every lane's head is dropped. The steps the lanes made stay in the tree.
fn settle(workspace: &Workspace, request: &RaceRequest, winner: Option<usize>) -> Result<()> {
    workspace.transact(|tree| {
        require_open(tree)?;
        let moved = winner.map(|step| Event::Moved {
            head: request.head.clone(),
            to: tree.nodes[step].id,
        });
        let dropped = tree
            .heads
            .keys()
            .filter(|name| is_lane_of(name, &request.head))
            .map(|name| Event::Dropped { head: name.clone() });
        Ok((moved.into_iter().chain(dropped).collect(), ()))
    })?;
    for lane in 1..=request.lanes() {
        layer::remove_tree(&workspace.head_dir(&lane_name(&request.head, lane))).ok();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sys::WaitStatus::{Exited, Signaled};

    #[test]
    fn a_lane_is_a_head_that_no_person_can_name() {
        assert_eq!(lane_name("main", 3), "main.3");
        assert!(crate::store::check_head_name(&lane_name("main", 3)).is_err());
        assert!(is_lane_of("main.3", "main") && is_lane_of("main.12", "main"));
        // Another head's lanes, a head whose name only starts the same, and the head itself.
        assert!(
            !is_lane_of("mainline.3", "main")
                && !is_lane_of("main-3", "main")
                && !is_lane_of("main", "main")
        );
        assert!(
            !is_lane_of("main.", "main")
                && !is_lane_of("main.x", "main")
                && !is_lane_of("main.1.2", "main")
        );
    }

    #[test]
    fn lines_that_make_no_race_are_refused() {
        let said =
            |lines: Result<RaceLines>| lines.err().map(|error| error.message).unwrap_or_default();
        assert!(RaceLines::new(
            vec!["make".into(), "ninja".into()],
            Some("make test".into())
        )
        .is_ok());
        assert_eq!(
            said(RaceLines::new(Vec::new(), None)),
            "a race has from 1 to 256 lanes, and this one asks for 0"
        );
        assert_eq!(
            said(RaceLines::same("true".into(), 257, None)),
            "a race has from 1 to 256 lanes, and this one asks for 257"
        );
        assert_eq!(
            said(RaceLines::new(vec!["true".into(), " ".into()], None)),
            "the line of lane 2 is empty"
        );
        assert!(said(RaceLines::same("true".into(), 2, Some(String::new())))
            .starts_with("the judge is an empty line, which would pass every lane."));
        // What the head is said to be busy with.
        assert_eq!(
            RaceLines::same("make".into(), 3, None).unwrap().display(),
            "a race of make"
        );
        assert_eq!(
            RaceLines::new(vec!["make".into(), "ninja".into()], None)
                .unwrap()
                .display(),
            "a race of 2 lines"
        );
    }

    #[test]
    fn the_command_that_decides_gives_the_verdict() {
        let ok = Exited(0);
        assert_eq!(
            verdict(Some(Exit::Code(0)), Some(Exit::Code(1)), false, ok),
            Verdict::Passed
        );
        assert_eq!(
            verdict(Some(Exit::Code(3)), Some(Exit::Code(0)), false, ok),
            Verdict::Failed
        );
        assert_eq!(
            verdict(Some(Exit::TimedOut), Some(Exit::Code(0)), false, ok),
            Verdict::Failed
        );
        assert_eq!(
            verdict(Some(Exit::Signal(9)), Some(Exit::Code(0)), false, ok),
            Verdict::Failed
        );
        // A lane that passed is not undone by having been told to stop a moment too late.
        assert_eq!(
            verdict(Some(Exit::Code(0)), Some(Exit::Code(0)), true, ok),
            Verdict::Passed
        );
    }

    #[test]
    fn a_lane_without_a_verdict_was_stopped_or_is_broken() {
        // Stopped while the judge ran, while the line ran, and before anything ran.
        assert_eq!(
            verdict(
                Some(Exit::Interrupted(15)),
                Some(Exit::Code(0)),
                true,
                Exited(0)
            ),
            Verdict::Stopped
        );
        assert_eq!(
            verdict(None, Some(Exit::Interrupted(15)), true, Exited(0)),
            Verdict::Stopped
        );
        assert_eq!(verdict(None, None, true, Signaled(15)), Verdict::Stopped);
        // Someone else stopped the line. The lane still knows that it was stopped.
        assert_eq!(
            verdict(None, Some(Exit::Interrupted(2)), false, Exited(0)),
            Verdict::Stopped
        );
        // Ctrl-C reached a lane that waited for a slot before the supervisor heard of it.
        assert_eq!(verdict(None, None, false, Signaled(2)), Verdict::Stopped);
        // Nobody stopped it, and there is nothing to judge by.
        assert_eq!(
            verdict(None, None, false, Exited(127)),
            Verdict::Broken(Exited(127))
        );
        assert_eq!(
            verdict(None, Some(Exit::Code(0)), false, Signaled(9)),
            Verdict::Broken(Signaled(9))
        );
    }
}

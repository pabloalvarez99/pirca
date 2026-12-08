//! Runs one command inside a view of the machine that the kernel enforces.
//!
//! The whole module is one function, [`run`]. The caller describes the view as data, a [`Spec`],
//! and the command as an [`Exec`]. Everything else stays in here: the namespaces, the mount
//! table, `pivot_root`, the Landlock rules, the system call filter, the init process and the
//! capture of output.
//!
//! ```text
//! pirca                 host namespaces, the caller's uid
//!  └─ init              pid 1 of a new pid namespace, inside new user, mount, ipc, uts,
//!      │                cgroup and (unless shared) network namespaces. Builds the view,
//!      │                gives up its capabilities, then only waits.
//!      └─ command       no capabilities, no way to gain any, writes fenced a second
//!                       time by Landlock, filtered system calls
//! ```
//!
//! When the command ends, init ends, and the kernel kills whatever else is left in the pid
//! namespace. Nothing survives a step.

mod fence;
mod init;
pub mod seccomp;

pub use fence::{support as fence_support, Support as FenceSupport};

use crate::error::{Error, Kind, Result};
use crate::sys;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// The view of the machine a command gets. Nothing exists inside the jail unless a mount here
/// puts it there.
#[derive(Clone, Debug)]
pub struct Spec {
    /// Applied in order onto an empty root, so a parent must come before what is mounted in it.
    pub mounts: Vec<Mount>,
    pub network: Network,
    pub hostname: String,
    pub limits: Limits,
}

/// One entry of the jail's mount table. Paths named `target` are paths inside the jail. Paths
/// named `source`, `base`, `lower_dir` and `scratch` are paths on the host.
#[derive(Clone, Debug)]
pub enum Mount {
    /// A host file or directory, with everything mounted below it.
    Bind {
        source: PathBuf,
        target: PathBuf,
        writable: bool,
    },
    /// A writable view of `base` whose changes land in `scratch/upper` and never in `base`.
    /// `lower_names` are directories inside `lower_dir`, newest first, each holding what an
    /// earlier step changed. `squash` is a directory that goes under all of them and holds
    /// what the steps before those changed. `scratch` must contain two directories: `upper`,
    /// which may hold what an earlier mount of the same view wrote, and `work`, which must be
    /// empty.
    Overlay {
        target: PathBuf,
        base: PathBuf,
        lower_dir: PathBuf,
        lower_names: Vec<String>,
        squash: Option<PathBuf>,
        scratch: PathBuf,
    },
    /// An empty in-memory filesystem.
    Tmpfs {
        target: PathBuf,
        size_mb: u32,
        mode: u32,
    },
    Symlink {
        target: PathBuf,
        points_to: PathBuf,
    },
    /// Hides whatever is at `target`: a directory becomes empty, a file becomes `/dev/null`.
    /// A target that does not exist is skipped.
    Mask {
        target: PathBuf,
    },
    /// A fresh `/proc` that shows only the jail's processes. The parts of it that speak for
    /// the whole machine are read-only, and the two that name what is outside are hidden.
    Proc,
    /// `/sys`, read-only.
    Sys,
    /// A minimal `/dev`: null, zero, full, random, urandom, tty, its own pseudo terminals and
    /// an in-memory `/dev/shm` of the given size.
    Dev {
        shm_mb: u32,
    },
}

impl Mount {
    /// Where in the jail this mount goes, for the kinds that are placed by path.
    pub fn target(&self) -> Option<&std::path::Path> {
        match self {
            Mount::Bind { target, .. }
            | Mount::Overlay { target, .. }
            | Mount::Tmpfs { target, .. }
            | Mount::Symlink { target, .. }
            | Mount::Mask { target } => Some(target),
            Mount::Proc | Mount::Sys | Mount::Dev { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Network {
    /// A new network namespace with loopback only. Nothing outside the jail is reachable.
    Isolated,
    /// The host's network, unchanged.
    Host,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The most processes and threads that may exist inside the jail at once.
    pub processes: u64,
}

/// The command to run and how it is connected to the outside.
#[derive(Clone, Debug)]
pub struct Exec {
    pub argv: Vec<String>,
    /// The complete environment. Nothing is inherited from pirca's own.
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    pub stdio: Stdio,
    /// Gives the command a pipe on descriptor 3. What it writes there comes back in
    /// [`Outcome::side_channel`]. The transactional shell uses it to learn the directory and
    /// environment a command line ended with.
    pub side_channel: bool,
    pub timeout: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stdio {
    /// The command uses pirca's own input and output, for example the terminal.
    Inherit,
    /// The command reads from `/dev/null`, and its output is delivered to the [`Sink`].
    Capture,
}

/// Receives the output of a captured command as it arrives, and can call the command off.
pub trait Sink {
    fn stdout(&mut self, bytes: &[u8]);
    fn stderr(&mut self, bytes: &[u8]);

    /// Whether the command should stop because whoever wanted its output no longer does,
    /// and the signal that says why. A pipe that pirca was writing to has closed, for
    /// example. A shell stops the left side of a pipeline the same way when the right side
    /// ends, with SIGPIPE.
    fn called_off(&self) -> Option<i32> {
        None
    }

    /// A descriptor to watch while the command runs. When it can be read, `listen` is
    /// called, and `called_off` is asked again.
    fn listens_on(&self) -> Option<RawFd> {
        None
    }

    fn listen(&mut self) {}
}

/// A sink for callers that inherit the terminal and so capture nothing.
pub struct NoSink;

impl Sink for NoSink {
    fn stdout(&mut self, _: &[u8]) {}
    fn stderr(&mut self, _: &[u8]) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
    /// The time limit passed and pirca killed everything in the jail.
    TimedOut,
    /// pirca itself was told to stop, by this signal, and killed everything in the jail.
    Interrupted(i32),
}

impl Exit {
    /// The status a shell would report for this exit.
    pub fn status(self) -> i32 {
        match self {
            Exit::Code(code) => code,
            Exit::Signal(signal) | Exit::Interrupted(signal) => 128 + signal,
            Exit::TimedOut => 124,
        }
    }

    pub fn succeeded(self) -> bool {
        self == Exit::Code(0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub wall_ms: u64,
    pub user_ms: u64,
    pub system_ms: u64,
    pub max_rss_kb: u64,
}

#[derive(Clone, Debug)]
pub struct Outcome {
    pub exit: Exit,
    pub usage: Usage,
    pub side_channel: Vec<u8>,
}

const NAMESPACES: u64 = sys::CLONE_NEWUSER
    | sys::CLONE_NEWNS
    | sys::CLONE_NEWPID
    | sys::CLONE_NEWIPC
    | sys::CLONE_NEWUTS
    | sys::CLONE_NEWCGROUP;

/// How long the jail gets to exit after it is asked to, before everything in it is killed.
const GRACE: Duration = Duration::from_secs(2);
/// How long to keep reading output after the jail is gone. The kernel closes the pipes when it
/// kills the last process, so this only bounds the wait.
const DRAIN: Duration = Duration::from_millis(500);
/// The side channel carries one directory and one environment. Anything longer is noise.
const SIDE_CHANNEL_LIMIT: usize = 1 << 20;

/// Builds the jail that `spec` describes, runs the command inside it and waits for it to end.
///
/// If any part of the jail cannot be built, the command does not run and the error says which
/// part failed. The calling process must have a single thread.
pub fn run(spec: &Spec, exec: &Exec, sink: &mut dyn Sink) -> Result<Outcome> {
    require_single_thread()?;
    if exec.argv.is_empty() {
        return Err(Error::new(Kind::Usage, "no command given"));
    }

    let (report_rx, report_tx) = std::io::pipe()?;
    let (side_rx, side_tx) = if exec.side_channel {
        Some(std::io::pipe()?).unzip()
    } else {
        (None, None)
    };
    let (out_rx, out_tx, err_rx, err_tx, null) = match exec.stdio {
        Stdio::Inherit => (None, None, None, None, None),
        Stdio::Capture => {
            let (out_rx, out_tx) = std::io::pipe()?;
            let (err_rx, err_tx) = std::io::pipe()?;
            (
                Some(out_rx),
                Some(out_tx),
                Some(err_rx),
                Some(err_tx),
                Some(std::fs::File::open("/dev/null")?),
            )
        }
    };

    // While a command runs, signals aimed at pirca arrive through a descriptor instead of
    // interrupting it, so the step can be recorded before pirca stops.
    let watched = sys::stop_signals();
    let previous_mask = sys::block_signals(&watched)?;
    let signals = sys::signal_fd(&watched)?;
    std::io::stdout().flush().ok();
    std::io::stderr().flush().ok();

    let identity = init::Identity {
        uid: sys::uid(),
        gid: sys::gid(),
    };
    let flags = NAMESPACES
        | if spec.network == Network::Isolated {
            sys::CLONE_NEWNET
        } else {
            0
        };
    let started = Instant::now();
    let forked = sys::clone3(flags)
        .map_err(|error| namespace_failure("create the jail's namespaces", error));
    let (pid, pidfd) = match forked {
        Ok(sys::Fork::Child) => {
            let stdio = [
                null.map(OwnedFd::from),
                out_tx.map(OwnedFd::from),
                err_tx.map(OwnedFd::from),
            ];
            init::main(
                spec,
                exec,
                identity,
                sys::starting_signal_mask(),
                stdio,
                side_tx.map(OwnedFd::from),
                report_tx.into(),
            )
        }
        Ok(sys::Fork::Parent { pid, pidfd }) => (pid, pidfd),
        Err(error) => {
            sys::set_signal_mask(&previous_mask)?;
            return Err(error);
        }
    };
    drop((report_tx, side_tx, out_tx, err_tx, null));

    let mut watch = Watch {
        pid,
        limit: exec.timeout,
        started: false,
        deadline: None,
        kill_at: None,
        forced: None,
        interactive: exec.stdio == Stdio::Inherit,
        report: Vec::new(),
        side_channel: Vec::new(),
    };
    let streams = [
        out_rx.map(OwnedFd::from),
        err_rx.map(OwnedFd::from),
        side_rx.map(OwnedFd::from),
        Some(report_rx.into()),
    ];
    let waited = watch.until_exit(&pidfd, &signals, &streams, sink);
    sys::set_signal_mask(&previous_mask)?;
    let (status, rusage) = waited?;

    let report = String::from_utf8_lossy(&watch.report).into_owned();
    if let Some(failure) = report.lines().find_map(|line| line.strip_prefix("E\t")) {
        return Err(setup_failure(failure));
    }
    let exit = match (watch.forced, report.lines().last()) {
        (Some(forced), _) => forced,
        (None, Some(line)) if line.starts_with("X\t") => {
            Exit::Code(line[2..].parse().unwrap_or(255))
        }
        (None, Some(line)) if line.starts_with("S\t") => {
            Exit::Signal(line[2..].parse().unwrap_or(0))
        }
        (None, _) => {
            return Err(Error::new(
                Kind::Jail,
                format!("the jail's init process ended without a report ({status:?})"),
            ))
        }
    };
    let usage = Usage {
        wall_ms: started.elapsed().as_millis() as u64,
        user_ms: rusage.user_ms,
        system_ms: rusage.system_ms,
        max_rss_kb: rusage.max_rss_kb,
    };
    Ok(Outcome {
        exit,
        usage,
        side_channel: watch.side_channel,
    })
}

/// What the supervising side tracks while the jail runs.
struct Watch {
    pid: sys::Pid,
    /// How long the command may run.
    limit: Option<Duration>,
    /// True once init has reported that the command's process exists.
    started: bool,
    /// When the command's time is up. Set when the command starts, so that a slow machine
    /// does not spend the command's time on building the jail.
    deadline: Option<Instant>,
    /// Set once the jail has been asked to stop. At this instant it is killed.
    kill_at: Option<Instant>,
    /// Why pirca stopped the jail, when it did.
    forced: Option<Exit>,
    interactive: bool,
    report: Vec<u8>,
    side_channel: Vec<u8>,
}

impl Watch {
    /// Pumps output and signals until init is gone and its pipes are drained.
    fn until_exit(
        &mut self,
        pidfd: &OwnedFd,
        signals: &OwnedFd,
        streams: &[Option<OwnedFd>; 4],
        sink: &mut dyn Sink,
    ) -> Result<(sys::WaitStatus, sys::Rusage)> {
        const PIDFD: usize = 4;
        const SIGNALS: usize = 5;
        const SINK: usize = 6;
        let mut fds = [sys::PollFd::readable(-1); 7];
        for (slot, stream) in fds.iter_mut().zip(streams) {
            if let Some(stream) = stream {
                sys::set_nonblocking(stream.as_fd(), true)?;
                *slot = sys::PollFd::readable(stream.as_raw_fd());
            }
        }
        fds[PIDFD] = sys::PollFd::readable(pidfd.as_raw_fd());
        fds[SIGNALS] = sys::PollFd::readable(signals.as_raw_fd());

        let mut ended = None;
        let mut drain_until = None;
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let now = Instant::now();
            if ended.is_none() {
                if self.deadline.is_some_and(|deadline| now >= deadline) && self.forced.is_none() {
                    self.stop(Exit::TimedOut, now);
                }
                if self.kill_at.is_some_and(|kill_at| now >= kill_at) {
                    sys::send_signal(self.pid, sys::SIGKILL).ok();
                    self.kill_at = None;
                }
            }
            let open_streams = fds[..PIDFD].iter().any(sys::PollFd::is_enabled);
            if ended.is_some() && (!open_streams || drain_until.is_some_and(|until| now >= until)) {
                break;
            }
            let wake = [
                self.deadline.filter(|_| self.forced.is_none()),
                self.kill_at,
                drain_until,
            ]
            .into_iter()
            .flatten()
            .min();
            let timeout_ms = wake.map_or(-1, |at| {
                at.saturating_duration_since(now).as_millis().min(60_000) as i32 + 1
            });
            // Once the jail is gone, nothing the sink hears can change how the command ended.
            fds[SINK] =
                sys::PollFd::readable(sink.listens_on().filter(|_| ended.is_none()).unwrap_or(-1));
            sys::poll_fds(&mut fds, timeout_ms)?;

            // Signals are looked at before init's report. A signal that was sent before the
            // command existed is then always seen while `started` is still false: if the
            // report of the start is here to be read, so is that signal.
            if fds[SIGNALS].is_ready() {
                while let Some(signal) = sys::read_signal(signals.as_fd())? {
                    let from_keyboard = signal == sys::SIGINT || signal == sys::SIGQUIT;
                    if self.forced.is_some() {
                        continue;
                    }
                    if !(self.interactive && from_keyboard) {
                        self.stop(Exit::Interrupted(signal), Instant::now());
                    } else if !self.started {
                        // At a terminal, the keys that send INT and QUIT reach the command
                        // directly, and it decides what they mean. This one came while the
                        // jail was still being built, so there was no command to reach, and
                        // it would be lost. The command ends as that signal ends a command.
                        self.forced = Some(Exit::Signal(signal));
                        self.kill_at = Some(Instant::now());
                    }
                }
            }
            for index in 0..PIDFD {
                if !fds[index].is_ready() {
                    continue;
                }
                let stream = streams[index].as_ref().expect("a polled stream exists");
                loop {
                    match sys::read_some(stream.as_fd(), &mut buffer)? {
                        Some(0) => {
                            fds[index].disable();
                            break;
                        }
                        Some(n) => self.deliver(index, &buffer[..n], sink),
                        None => break,
                    }
                }
            }
            if fds[SINK].is_ready() {
                sink.listen();
            }
            if let Some(signal) = sink
                .called_off()
                .filter(|_| self.forced.is_none() && ended.is_none())
            {
                self.stop(Exit::Interrupted(signal), Instant::now());
            }
            if fds[PIDFD].is_ready() && ended.is_none() {
                ended = sys::wait4_pid(self.pid, false)?;
                fds[PIDFD].disable();
                drain_until = Some(Instant::now() + DRAIN);
            }
        }
        Ok(ended.expect("the loop ends only after init was reaped"))
    }

    fn stop(&mut self, why: Exit, now: Instant) {
        self.forced = Some(why);
        sys::send_signal(self.pid, sys::SIGTERM).ok();
        self.kill_at = Some(now + GRACE);
    }

    fn deliver(&mut self, index: usize, bytes: &[u8], sink: &mut dyn Sink) {
        match index {
            0 => sink.stdout(bytes),
            1 => sink.stderr(bytes),
            2 => {
                let room = SIDE_CHANNEL_LIMIT.saturating_sub(self.side_channel.len());
                self.side_channel
                    .extend_from_slice(&bytes[..bytes.len().min(room)]);
            }
            _ => {
                self.report.extend_from_slice(bytes);
                if !self.started
                    && self
                        .report
                        .split(|byte| *byte == b'\n')
                        .any(|line| line == b"R")
                {
                    self.started = true;
                    self.deadline = self.limit.map(|limit| Instant::now() + limit);
                }
            }
        }
    }
}

/// After `clone3`, the child keeps running this program's code on a copy of its memory. With a
/// second thread, that copy could hold a lock that no thread in the child will ever release.
fn require_single_thread() -> Result<()> {
    let threads = std::fs::read_dir("/proc/self/task")
        .map(|tasks| tasks.count())
        .unwrap_or(1);
    if threads != 1 {
        return Err(Error::new(
            Kind::Jail,
            format!("pirca must have one thread to build a jail, and it has {threads}"),
        ));
    }
    Ok(())
}

/// Explains why a user namespace could not be created, which is the one thing pirca cannot
/// work without. `doing` completes the sentence "cannot ...".
pub fn namespace_failure(doing: &str, error: std::io::Error) -> Error {
    let hint = match error.raw_os_error() {
        Some(sys::EPERM) | Some(sys::EACCES) => {
            "\nThis machine forbids unprivileged user namespaces, or pirca is already inside a jail.\n\
             On Ubuntu 24.04 and later: sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0\n\
             On Debian and others:      sudo sysctl -w kernel.unprivileged_userns_clone=1"
        }
        Some(sys::ENOSYS) => "\nThe kernel is too old or filters the call. pirca needs Linux 5.12 or later.",
        _ => "",
    };
    Error::new(Kind::Unsupported, format!("cannot {doing}: {error}{hint}"))
}

/// Turns init's failure line, `stage<TAB>errno<TAB>detail`, into an error a person can act on.
fn setup_failure(line: &str) -> Error {
    let mut parts = line.splitn(3, '\t');
    let stage = parts.next().unwrap_or("?");
    let errno: i32 = parts
        .next()
        .and_then(|errno| errno.parse().ok())
        .unwrap_or(0);
    let detail = parts.next().unwrap_or("");
    let cause = if errno == 0 {
        String::new()
    } else {
        format!(": {}", std::io::Error::from_raw_os_error(errno))
    };
    if stage == "exec" {
        return if errno == sys::ENOENT {
            Error::new(
                Kind::CommandNotFound,
                format!("command not found: {detail}"),
            )
        } else {
            Error::new(
                Kind::CommandNotRunnable,
                format!("cannot run {detail}{cause}"),
            )
        };
    }
    let hint = if errno == sys::ENOSYS {
        "\nThe kernel lacks a system call pirca needs. It needs Linux 5.12 or later."
    } else if stage == "mountpoint" {
        "\nSomething that is not a directory is in the way. An earlier command may have left it in the jail's home or /tmp."
    } else if errno == sys::EACCES && sys::uid() == 0 && matches!(stage, "bind" | "overlay") {
        // The jail's user namespace maps one uid. Root's capabilities hold there over files
        // whose owner is mapped, so over root's own and no others.
        "\nRoot started pirca. The jail's one user is root, without root's power over what belongs to\n\
         other users, so the jail reaches only what root owns and what everyone may use. Start pirca\n\
         as the user who owns the files it is to work on."
    } else {
        ""
    };
    Error::new(
        Kind::Jail,
        format!(
            "could not build the jail ({stage}): {detail}{cause}{hint}\nThe command did not run."
        ),
    )
}

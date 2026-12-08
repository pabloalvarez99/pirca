//! The process that becomes pid 1 of the jail.
//!
//! It starts as a copy of pirca inside fresh namespaces, with every capability inside them and
//! none outside. It builds the root filesystem, enters it, starts the command without any of
//! those capabilities, and then only waits. It reports to the supervising pirca over a pipe:
//!
//! ```text
//! E<TAB>stage<TAB>errno<TAB>detail    the jail could not be built, or the command could not start
//! R                                    the jail is built and the command's process exists
//! X<TAB>code                           the command exited
//! S<TAB>signal                         the command was killed by a signal
//! ```

use super::fence::{self, Fence};
use super::{seccomp, Exec, Mount, Network, Spec};
use crate::{crash, sys};
use std::fs;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::{Component, Path, PathBuf};

/// Who the caller is on the host. Read before the fork, because inside a new user namespace
/// every id reads as "nobody" until the mapping is written.
pub(super) struct Identity {
    pub uid: u32,
    pub gid: u32,
}

struct Failure {
    stage: &'static str,
    errno: i32,
    detail: String,
}

type Step<T> = Result<T, Failure>;

trait Stage<T> {
    /// Names the part of the setup an operating system error belongs to.
    fn stage(self, stage: &'static str, detail: impl FnOnce() -> String) -> Step<T>;
}

impl<T> Stage<T> for io::Result<T> {
    fn stage(self, stage: &'static str, detail: impl FnOnce() -> String) -> Step<T> {
        self.map_err(|error| Failure {
            stage,
            errno: error.raw_os_error().unwrap_or(0),
            detail: detail(),
        })
    }
}

fn refuse<T>(stage: &'static str, detail: String) -> Step<T> {
    Err(Failure {
        stage,
        errno: 0,
        detail,
    })
}

pub(super) fn main(
    spec: &Spec,
    exec: &Exec,
    identity: Identity,
    command_mask: sys::SigSet,
    stdio: [Option<OwnedFd>; 3],
    side_channel: Option<OwnedFd>,
    report: OwnedFd,
) -> ! {
    let mut extra = Vec::new();
    if let Some(side_channel) = side_channel {
        extra.push((side_channel, true));
    }
    extra.push((report, false));
    // From here on, the only descriptors open are the three standard streams, the side channel
    // on 3 when there is one, and the report pipe.
    let Ok(mut placed) = sys::rebuild_fd_table(stdio, extra) else {
        sys::exit_now(125)
    };
    let mut report = fs::File::from(placed.pop().expect("the report pipe was placed"));

    let code = match enter(spec, exec, identity, command_mask, &mut report) {
        Ok(sys::WaitStatus::Exited(code)) => {
            tell(&mut report, &format!("X\t{code}"));
            code
        }
        Ok(sys::WaitStatus::Signaled(signal)) => {
            tell(&mut report, &format!("S\t{signal}"));
            128 + signal
        }
        Err(failure) => {
            write_failure(&mut report, &failure);
            126
        }
    };
    sys::exit_now(code)
}

/// Writes one line of the report, in one call.
///
/// Init and the command's process both write to this pipe. When the command cannot start,
/// its process reports that at the moment init reports that the process exists. The kernel
/// keeps apart what two processes write only when each writes its part in one call of at
/// most a page. A line written in pieces can arrive with the other line in the middle of it.
fn tell(report: &mut fs::File, line: &str) {
    const PIPE_BUF: usize = 4096;
    let mut line = line.replace('\n', " ");
    let mut end = line.len().min(PIPE_BUF - 1);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    line.truncate(end);
    line.push('\n');
    let _ = report.write_all(line.as_bytes());
}

fn write_failure(report: &mut fs::File, failure: &Failure) {
    tell(
        report,
        &format!(
            "E\t{}\t{}\t{}",
            failure.stage,
            failure.errno,
            failure.detail.replace('\t', " ")
        ),
    );
}

fn enter(
    spec: &Spec,
    exec: &Exec,
    identity: Identity,
    command_mask: sys::SigSet,
    report: &mut fs::File,
) -> Step<sys::WaitStatus> {
    // If pirca dies, the kernel kills init, and with init everything else in the jail.
    sys::set_parent_death_signal(sys::SIGKILL).stage("init", || "parent death signal".into())?;

    // One uid and one gid exist inside: the caller's own. Files keep their owner, and there is
    // no id to switch to.
    fs::write("/proc/self/setgroups", "deny").stage("identity", || "setgroups".into())?;
    fs::write("/proc/self/uid_map", format!("{0} {0} 1", identity.uid))
        .stage("identity", || "uid_map".into())?;
    fs::write("/proc/self/gid_map", format!("{0} {0} 1", identity.gid))
        .stage("identity", || "gid_map".into())?;

    sys::set_hostname(&spec.hostname).stage("hostname", || spec.hostname.clone())?;
    build_root(spec)?;
    // The rules are made here, on the root as the command will see it. They come into force
    // in the command's own process: init is done with the file system.
    let fence = fence::raise(spec).map_err(|refused| Failure {
        stage: "landlock",
        errno: refused.error.raw_os_error().unwrap_or(0),
        detail: refused.place,
    })?;
    std::env::set_current_dir(&exec.cwd).stage("cwd", || exec.cwd.display().to_string())?;
    if spec.network == Network::Isolated {
        sys::loopback_up().stage("loopback", String::new)?;
    }

    sys::set_no_new_privs().stage("limits", || "no_new_privs".into())?;
    sys::lower_resource_limit(sys::Resource::Processes, spec.limits.processes)
        .stage("limits", || "processes".into())?;
    sys::lower_resource_limit(sys::Resource::CoreFileBytes, 0)
        .stage("limits", || "core files".into())?;
    // The command has the same uid as init. This keeps it from attaching to init or reading
    // its memory.
    sys::set_dumpable(false).stage("limits", || "dumpable".into())?;

    // Everything that takes a capability is done. Init gives them all up, and the command
    // starts without any, also when the caller is root and the command's uid is 0.
    sys::drop_capabilities().stage("limits", || "capabilities".into())?;

    // Pid 1 only receives signals it asks for. Blocking them and reading a descriptor needs no
    // handler, so no code here runs in signal context.
    let watched = sys::SigSet::empty().with(sys::SIGTERM).with(sys::SIGCHLD);
    sys::block_signals(&watched).stage("init", || "signal mask".into())?;
    let signals = sys::signal_fd(&watched).stage("init", || "signal descriptor".into())?;

    match sys::clone3(0).stage("init", || "fork".into())? {
        sys::Fork::Child => {
            let failure = start_command(exec, command_mask, fence.as_ref());
            write_failure(report, &failure);
            sys::exit_now(127)
        }
        sys::Fork::Parent { pid, .. } => {
            // The command's process exists from here on. Two things hang on this line. The
            // time limit counts from it, not from the building of the jail. And a signal
            // from the keyboard, which the kernel sends to every process of the terminal,
            // reaches the command itself once it exists. Before that, pirca has to act on it.
            tell(report, "R");
            wait_for(pid, &signals)
        }
    }
}

/// Runs in the command's own process, after the fork and before `execve`. Returns only when the
/// command could not be started.
fn start_command(exec: &Exec, command_mask: sys::SigSet, fence: Option<&Fence>) -> Failure {
    let result = (|| {
        sys::set_signal_mask(&command_mask).stage("exec", || "signal mask".into())?;
        // Rust ignores SIGPIPE at startup. A command that inherits that never notices when the
        // reader of its output goes away.
        sys::reset_signal(sys::SIGPIPE);
        if let Some(fence) = fence {
            fence
                .close()
                .stage("landlock", || "putting the rules in force".into())?;
        }
        if !crash::fault("no-filter") {
            sys::install_seccomp_filter(&seccomp::filter()).stage("seccomp", String::new)?;
        }
        Ok(())
    })();
    if let Err(failure) = result {
        return failure;
    }
    // `execvpe` searches the PATH of the calling process, so the jail's PATH has to be this
    // process's PATH for a moment.
    let path = exec
        .env
        .iter()
        .find(|(name, _)| name == "PATH")
        .map_or("/usr/bin:/bin", |(_, value)| value.as_str());
    std::env::set_var("PATH", path);
    let error = sys::exec_command(&exec.argv[0], &exec.argv, &exec.env);
    Failure {
        stage: "exec",
        errno: error.raw_os_error().unwrap_or(0),
        detail: exec.argv[0].clone(),
    }
}

/// Init's whole life after setup: reap whatever dies, pass a request to stop on to everyone, and
/// return when the command itself has ended.
fn wait_for(command: sys::Pid, signals: &OwnedFd) -> Step<sys::WaitStatus> {
    let mut fds = [sys::PollFd::readable(signals.as_raw_fd())];
    loop {
        sys::poll_fds(&mut fds, -1).stage("init", || "poll".into())?;
        while let Some(signal) =
            sys::read_signal(signals.as_fd()).stage("init", || "signal".into())?
        {
            if signal == sys::SIGTERM {
                sys::send_signal(sys::Pid::EVERYONE, sys::SIGTERM).ok();
            }
        }
        while let Some((pid, status)) = sys::reap_any().stage("init", || "wait".into())? {
            if pid == command {
                return Ok(status);
            }
        }
    }
}

// ───────────────────────────── the root filesystem ─────────────────────────────

/// A directory of the new root that holds what is needed only while the root is assembled:
/// the host's tree and the mount points below. It is a tmpfs of its own, and it is detached
/// and removed before the command starts. No path of a spec may lie inside it.
const WORK: &str = "/.pirca-assembly";
/// Where the host's tree is visible while the new root is being assembled.
const OLD: &str = "/.pirca-assembly/host";
/// Where a new filesystem is mounted before it moves to its place in the new root.
const STAGE: &str = "/.pirca-assembly/stage";
/// Private mount points for the pieces of overlays. They never appear inside the jail.
const PARTS: &str = "/.pirca-assembly/parts";

/// A directory that paths are resolved inside.
///
/// Commands write to parts of the new root, and what one command wrote is there when the jail
/// for the next one is built. A symbolic link left where a mount point is expected must not
/// send the mount, or the directories made for it, anywhere else. Every lookup here is done by
/// the kernel with the scope as its root, and the result is a descriptor, so the place that
/// was checked is the place that is used.
struct Scope(OwnedFd);

impl Scope {
    fn at(path: &str) -> io::Result<Scope> {
        sys::open_location(Path::new(path)).map(Scope)
    }

    fn open(&self, path: &Path) -> io::Result<OwnedFd> {
        sys::open_inside(self.0.as_fd(), path)
    }

    /// Returns the location of `path`, creating it and its missing parents as directories.
    fn make_dir(&self, path: &Path) -> io::Result<OwnedFd> {
        self.make(path, true)
    }

    /// Returns the location of `path`. If nothing is there, creates a directory or an empty
    /// file, which is what a mount of that kind needs to land on.
    fn make(&self, path: &Path, dir: bool) -> io::Result<OwnedFd> {
        match self.open(path) {
            Err(error) if error.raw_os_error() == Some(sys::ENOENT) => {}
            found => return found,
        }
        let mut at = self.open(Path::new("/"))?;
        let mut walked = PathBuf::new();
        let mut parts = path
            .components()
            .filter(|part| matches!(part, Component::Normal(_)))
            .peekable();
        while let Some(part) = parts.next() {
            walked.push(part);
            let next = match self.open(&walked) {
                Err(error) if error.raw_os_error() == Some(sys::ENOENT) => {
                    // A name that exists and still cannot be opened is a link to nowhere. The
                    // creation fails on it, and so does the jail, which is the safe outcome.
                    if dir || parts.peek().is_some() {
                        sys::make_dir_at(at.as_fd(), part.as_os_str(), 0o755)?;
                    } else {
                        sys::make_file_at(at.as_fd(), part.as_os_str())?;
                    }
                    self.open(&walked)?
                }
                other => other?,
            };
            at = next;
        }
        Ok(at)
    }

    /// Creates a symbolic link. A link that is already there is left as it is.
    fn make_symlink(&self, path: &Path, points_to: &Path) -> io::Result<()> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a link needs a name",
            ));
        };
        let parent = self.make_dir(parent)?;
        match sys::make_symlink_at(points_to, parent.as_fd(), name) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            other => other,
        }
    }
}

fn is_dir(location: &OwnedFd) -> io::Result<bool> {
    Ok(fs::File::from(location.try_clone()?).metadata()?.is_dir())
}

/// Attaches a copy of the mount at `source` to `target`, with extra mount attributes.
fn bind(source: &OwnedFd, target: &OwnedFd, recursive: bool, attrs: u64) -> io::Result<()> {
    let copy = sys::clone_mount(source.as_fd(), recursive)?;
    if attrs != 0 {
        sys::add_mount_attrs(copy.as_fd(), attrs, recursive)?;
    }
    sys::attach_mount(copy.as_fd(), target.as_fd())
}

/// Mounts a new filesystem and attaches it to `target`. It is mounted on a private directory
/// first and then moved, because `mount` takes its target as a path and `target` is a place
/// that was already resolved.
fn mount_new(fstype: &str, flags: u64, data: Option<&str>, target: &OwnedFd) -> io::Result<()> {
    let stage = Path::new(STAGE);
    sys::mount_fs(Some(Path::new(fstype)), stage, Some(fstype), flags, data)?;
    sys::attach_mount(sys::open_location(stage)?.as_fd(), target.as_fd())
}

/// Builds the view from `spec` on an empty tmpfs and makes it the root of this mount namespace.
///
/// The tmpfs becomes the root first, with the host's tree hung under one directory of it, so
/// that nothing in the new root can shadow a source path. The view is assembled around that
/// directory. Then the directory goes, and the host's tree with it.
///
/// `pivot_root` is called once. Inside that call the kernel visits every task of the machine,
/// to move the ones whose root is the old one. On a machine with 7,600 tasks one call was
/// measured at 2.7 ms of CPU. The sequence this started as, the one bubblewrap uses, assembles
/// the root in a directory of a scratch tmpfs and pivots a second time to enter it.
fn build_root(spec: &Spec) -> Step<()> {
    // Nothing mounted from here on may propagate back to the host's mount namespace.
    sys::mount_fs(
        None,
        Path::new("/"),
        None,
        sys::MS_REC | sys::MS_PRIVATE,
        None,
    )
    .stage("root", || "make mounts private".into())?;

    let new_root = ["/tmp", "/var/tmp", "/mnt", "/run", "/usr"]
        .iter()
        .map(Path::new)
        .find(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()))
        .ok_or(Failure {
            stage: "root",
            errno: 0,
            detail: "no directory to mount the new root on".into(),
        })?;
    let tmpfs = |at: &Path, options: &str| {
        sys::mount_fs(
            Some(Path::new("tmpfs")),
            at,
            Some("tmpfs"),
            sys::MS_NOSUID | sys::MS_NODEV,
            Some(options),
        )
    };
    // Before the pivot, a place of the new root is named through the directory it is mounted on.
    let before_pivot = |path: &str| new_root.join(path.trim_start_matches('/'));
    tmpfs(new_root, "mode=0755,size=16m").stage("root", || "the new root".into())?;
    fs::create_dir(before_pivot(WORK)).stage("root", || WORK.into())?;
    tmpfs(&before_pivot(WORK), "mode=0700,size=16m").stage("root", || WORK.into())?;
    for dir in [OLD, STAGE, PARTS] {
        fs::create_dir(before_pivot(dir)).stage("root", || dir.into())?;
    }
    sys::pivot_root(new_root, &before_pivot(OLD))
        .stage("root", || "pivot into the new root".into())?;
    std::env::set_current_dir("/").stage("root", || "chdir".into())?;

    {
        let assembly = Assembly {
            host: Scope::at(OLD).stage("root", || OLD.into())?,
            jail: Scope::at("/").stage("root", || "/".into())?,
            network: spec.network,
        };
        for (index, mount) in spec.mounts.iter().enumerate() {
            assembly.apply(mount, index)?;
        }
        // The descriptors that name the host tree close here, before it is detached.
    }

    sys::unmount_detach(Path::new(OLD)).stage("root", || "detach the host tree".into())?;
    // What is mounted under the work directory goes with it: the pieces of the overlays, which
    // the overlays hold on to by themselves.
    sys::unmount_detach(Path::new(WORK)).stage("root", || "detach the work directory".into())?;
    fs::remove_dir(WORK).stage("root", || "remove the work directory".into())?;
    // The skeleton of the root is not a place to write. Only what was mounted writable is.
    let root = sys::open_location(Path::new("/")).stage("root", || "/".into())?;
    sys::add_mount_attrs(root.as_fd(), sys::MOUNT_ATTR_RDONLY, false)
        .stage("root", || "seal the skeleton".into())?;
    Ok(())
}

/// A path from the spec names a place in the host tree or in the new root. It has to be
/// absolute and free of `.` and `..`, so that it means the same place wherever it is read.
fn checked(path: &Path) -> Step<&Path> {
    let normal = path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
    if !normal {
        return refuse(
            "spec",
            format!("{} is not a normalized absolute path", path.display()),
        );
    }
    // A mount placed there would leave with the work directory, and the view would lack it
    // without a word.
    if path.starts_with(WORK) {
        return refuse(
            "spec",
            format!(
                "{WORK} is where pirca assembles the root, so {} cannot be part of a view",
                path.display()
            ),
        );
    }
    Ok(path)
}

/// The parts of `/proc` that speak for the whole machine and can be written: the kernel's
/// settings, the file that reboots it, the routing of interrupts, the buses. File modes are
/// all that guards them, and modes let root in. When root runs pirca its commands are root
/// too, without a capability and still with root's files. So each of these is mounted over
/// itself read-only, as bubblewrap and runc do.
const PROC_READ_ONLY: &[&str] = &["sys", "sysrq-trigger", "irq", "bus", "fs", "acpi", "scsi"];

/// Files of `/proc` that say more than a jail should hear: the caller's keyrings and, to root,
/// the pending timers of the whole machine. Before Linux 4.11 that second file also named the
/// process behind each timer.
const PROC_HIDDEN: &[&str] = &["keys", "timer_list"];

/// The two trees a mount table connects while the root is being built.
struct Assembly {
    /// The host's tree, where sources are.
    host: Scope,
    /// The new root, where targets are.
    jail: Scope,
    network: Network,
}

impl Assembly {
    fn apply(&self, mount: &Mount, index: usize) -> Step<()> {
        let nosuid_nodev = sys::MS_NOSUID | sys::MS_NODEV;
        let shown = |path: &Path| path.display().to_string();
        match mount {
            Mount::Symlink { target, points_to } => self
                .jail
                .make_symlink(checked(target)?, points_to)
                .stage("symlink", || shown(target)),
            Mount::Bind {
                source,
                target,
                writable,
            } => {
                let from = self
                    .host
                    .open(checked(source)?)
                    .stage("bind", || format!("{} does not exist", source.display()))?;
                let dir = is_dir(&from).stage("bind", || shown(source))?;
                let to = self
                    .jail
                    .make(checked(target)?, dir)
                    .stage("mountpoint", || shown(target))?;
                let read_only = !*writable && !crash::fault("binds-lose-read-only");
                let attrs = sys::MOUNT_ATTR_NOSUID
                    | sys::MOUNT_ATTR_NODEV
                    | if read_only { sys::MOUNT_ATTR_RDONLY } else { 0 };
                bind(&from, &to, true, attrs).stage("bind", || shown(source))
            }
            Mount::Tmpfs {
                target,
                size_mb,
                mode,
            } => {
                let to = self
                    .jail
                    .make_dir(checked(target)?)
                    .stage("mountpoint", || shown(target))?;
                mount_new(
                    "tmpfs",
                    nosuid_nodev,
                    Some(&format!("mode={mode:o},size={size_mb}m")),
                    &to,
                )
                .stage("tmpfs", || shown(target))
            }
            Mount::Overlay {
                target,
                base,
                lower_dir,
                lower_names,
                squash,
                scratch,
            } => {
                // The kernel parses the overlay's options as text, where `,` and `:` separate
                // items, and the whole string is limited to one page. So every piece is first
                // bound to a short private path made of safe characters, and the layers are
                // named relative to the directory that holds them.
                let parts = Path::new(PARTS).join(index.to_string());
                let merged = parts.join("merged");
                fs::create_dir_all(&merged).stage("overlay", || shown(&merged))?;
                let pieces = [
                    ("base", Some(base)),
                    ("layers", Some(lower_dir)),
                    ("squash", squash.as_ref()),
                    ("rw", Some(scratch)),
                ];
                for (name, source) in pieces
                    .into_iter()
                    .filter_map(|(name, source)| Some((name, source?)))
                {
                    let part = parts.join(name);
                    fs::create_dir_all(&part).stage("overlay", || shown(&part))?;
                    let from = self
                        .host
                        .open(checked(source)?)
                        .stage("overlay", || format!("{} does not exist", source.display()))?;
                    let to = sys::open_location(&part).stage("overlay", || shown(&part))?;
                    bind(&from, &to, false, 0).stage("overlay", || shown(source))?;
                }
                if let Some(bad) = lower_names.iter().find(|name| {
                    name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_alphanumeric())
                }) {
                    return refuse("overlay", format!("layer name {bad:?} is not alphanumeric"));
                }
                let mut lower = lower_names.join(":");
                if !lower.is_empty() {
                    lower.push(':');
                }
                if squash.is_some() {
                    lower.push_str(&format!("{}/squash:", parts.display()));
                }
                // `volatile` stops the kernel from flushing the whole upper filesystem to disk
                // every time one of these mounts goes away. What a step wrote is not durable
                // until pirca says so, which is the point of a transaction.
                let data = format!("lowerdir={lower}{0}/base,upperdir={0}/rw/upper,workdir={0}/rw/work,userxattr,index=off,volatile", parts.display());
                if data.len() >= 4096 {
                    return refuse(
                        "overlay",
                        format!("{} layers do not fit in one mount", lower_names.len()),
                    );
                }
                let to = self
                    .jail
                    .make_dir(checked(target)?)
                    .stage("mountpoint", || shown(target))?;
                std::env::set_current_dir(parts.join("layers"))
                    .stage("overlay", || "enter the layers".into())?;
                let mounted = sys::mount_fs(
                    Some(Path::new("overlay")),
                    &merged,
                    Some("overlay"),
                    nosuid_nodev,
                    Some(&data),
                )
                .stage("overlay", || shown(target));
                std::env::set_current_dir("/").stage("overlay", || "chdir".into())?;
                mounted?;
                sys::open_location(&merged)
                    .and_then(|merged| sys::attach_mount(merged.as_fd(), to.as_fd()))
                    .stage("overlay", || format!("{} (placing)", target.display()))
            }
            Mount::Mask { target } => {
                let to = match self.jail.open(checked(target)?) {
                    Ok(to) => to,
                    // Nothing to hide.
                    Err(_) => return Ok(()),
                };
                if is_dir(&to).stage("mask", || shown(target))? {
                    mount_new(
                        "tmpfs",
                        nosuid_nodev | sys::MS_RDONLY,
                        Some("mode=0000,size=4k"),
                        &to,
                    )
                    .stage("mask", || shown(target))
                } else {
                    let null = self
                        .host
                        .open(Path::new("/dev/null"))
                        .stage("mask", || "/dev/null".into())?;
                    bind(&null, &to, false, 0).stage("mask", || shown(target))
                }
            }
            Mount::Proc => {
                let proc = Path::new("/proc");
                let to = self
                    .jail
                    .make_dir(proc)
                    .stage("mountpoint", || "/proc".into())?;
                mount_new("proc", nosuid_nodev | sys::MS_NOEXEC, None, &to)
                    .stage("proc", String::new)?;
                for name in PROC_READ_ONLY {
                    let path = proc.join(name);
                    // Not every kernel has every one of them.
                    let Ok(place) = self.jail.open(&path) else {
                        continue;
                    };
                    bind(
                        &place,
                        &place,
                        true,
                        sys::MOUNT_ATTR_RDONLY | sys::MOUNT_ATTR_NOSUID | sys::MOUNT_ATTR_NODEV,
                    )
                    .stage("proc", || shown(&path))?;
                }
                for name in PROC_HIDDEN {
                    self.apply(
                        &Mount::Mask {
                            target: proc.join(name),
                        },
                        index,
                    )?;
                }
                Ok(())
            }
            Mount::Sys => {
                let to = self
                    .jail
                    .make_dir(Path::new("/sys"))
                    .stage("mountpoint", || "/sys".into())?;
                match self.network {
                    // A new sysfs shows the devices of the network namespace of whoever mounts
                    // it, and only the owner of that namespace may mount one.
                    Network::Isolated => mount_new(
                        "sysfs",
                        nosuid_nodev | sys::MS_NOEXEC | sys::MS_RDONLY,
                        None,
                        &to,
                    )
                    .stage("sys", String::new),
                    Network::Host => {
                        let from = self
                            .host
                            .open(Path::new("/sys"))
                            .stage("sys", String::new)?;
                        bind(
                            &from,
                            &to,
                            true,
                            sys::MOUNT_ATTR_RDONLY | sys::MOUNT_ATTR_NOSUID | sys::MOUNT_ATTR_NODEV,
                        )
                        .stage("sys", String::new)
                    }
                }
            }
            Mount::Dev { shm_mb } => self.build_dev(*shm_mb).stage("dev", String::new),
        }
    }

    fn build_dev(&self, shm_mb: u32) -> io::Result<()> {
        let to = self.jail.make_dir(Path::new("/dev"))?;
        mount_new("tmpfs", sys::MS_NOSUID, Some("mode=0755,size=4m"), &to)?;
        let dev = Path::new("/dev");
        // Device nodes cannot be created without privilege, so the host's own are bound in.
        for name in fence::DEVICES {
            let device = dev.join(name);
            bind(
                &self.host.open(&device)?,
                &self.jail.make(&device, false)?,
                false,
                0,
            )?;
        }
        for (name, points_to) in [
            ("fd", "/proc/self/fd"),
            ("stdin", "/proc/self/fd/0"),
            ("stdout", "/proc/self/fd/1"),
            ("stderr", "/proc/self/fd/2"),
            ("ptmx", "pts/ptmx"),
        ] {
            self.jail
                .make_symlink(&dev.join(name), Path::new(points_to))?;
        }
        mount_new(
            "tmpfs",
            sys::MS_NOSUID | sys::MS_NODEV,
            Some(&format!("mode=1777,size={shm_mb}m")),
            &self.jail.make_dir(&dev.join("shm"))?,
        )?;
        mount_new(
            "devpts",
            sys::MS_NOSUID | sys::MS_NOEXEC,
            Some("newinstance,ptmxmode=0666,mode=0620"),
            &self.jail.make_dir(&dev.join("pts"))?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixDatagram;

    /// What each call wrote. A datagram socket hands them to the reader one call at a time.
    fn written(write: impl FnOnce(&mut fs::File)) -> Vec<String> {
        let (reader, writer) = UnixDatagram::pair().unwrap();
        write(&mut fs::File::from(OwnedFd::from(writer)));
        // Such a socket has no end to read up to, so the reader stops when nothing is left.
        reader.set_nonblocking(true).unwrap();
        let mut calls = Vec::new();
        let mut buffer = vec![0u8; 1 << 16];
        while let Ok(length) = reader.recv(&mut buffer) {
            calls.push(String::from_utf8(buffer[..length].to_vec()).unwrap());
        }
        calls
    }

    #[test]
    fn a_line_of_the_report_is_written_in_one_call() {
        assert_eq!(written(|report| tell(report, "R")), ["R\n"]);
        let failure = Failure {
            stage: "exec",
            errno: 2,
            detail: "no-such\tprogram".into(),
        };
        assert_eq!(
            written(|report| write_failure(report, &failure)),
            ["E\texec\t2\tno-such program\n"]
        );
    }

    #[test]
    fn a_line_of_the_report_is_one_line_and_fits_in_what_the_kernel_keeps_whole() {
        assert_eq!(
            written(|report| tell(report, "E\tcwd\t2\ta\nb")),
            ["E\tcwd\t2\ta b\n"]
        );
        let long = written(|report| tell(report, &format!("E\tcwd\t2\t{}", "é".repeat(5000))));
        assert_eq!(long.len(), 1);
        assert!(
            long[0].len() <= 4096 && long[0].ends_with("é\n"),
            "{}",
            long[0].len()
        );
    }
}

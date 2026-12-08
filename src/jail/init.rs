//! The process that becomes pid 1 of the jail.
//!
//! It starts as a copy of pirca inside fresh namespaces, with every capability inside them and
//! none outside. It builds the root filesystem, enters it, starts the command without any of
//! those capabilities, and then only waits. It reports to the supervising pirca over a pipe:
//!
//! ```text
//! E<TAB>stage<TAB>errno<TAB>detail    the jail could not be built, or the command could not start
//! X<TAB>code                           the command exited
//! S<TAB>signal                         the command was killed by a signal
//! ```

use super::{seccomp, Exec, Mount, Network, Spec};
use crate::sys;
use std::fs;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::symlink;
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
        self.map_err(|error| Failure { stage, errno: error.raw_os_error().unwrap_or(0), detail: detail() })
    }
}

fn refuse<T>(stage: &'static str, detail: String) -> Step<T> {
    Err(Failure { stage, errno: 0, detail })
}

pub(super) fn main(spec: &Spec, exec: &Exec, identity: Identity, command_mask: sys::SigSet, stdio: [Option<OwnedFd>; 3], side_channel: Option<OwnedFd>, report: OwnedFd) -> ! {
    let mut extra = Vec::new();
    if let Some(side_channel) = side_channel {
        extra.push((side_channel, true));
    }
    extra.push((report, false));
    // From here on, the only descriptors open are the three standard streams, the side channel
    // on 3 when there is one, and the report pipe.
    let Ok(mut placed) = sys::rebuild_fd_table(stdio, extra) else { sys::exit_now(125) };
    let mut report = fs::File::from(placed.pop().expect("the report pipe was placed"));

    let code = match enter(spec, exec, identity, command_mask, &mut report) {
        Ok(sys::WaitStatus::Exited(code)) => {
            let _ = writeln!(report, "X\t{code}");
            code
        }
        Ok(sys::WaitStatus::Signaled(signal)) => {
            let _ = writeln!(report, "S\t{signal}");
            128 + signal
        }
        Err(failure) => {
            write_failure(&mut report, &failure);
            126
        }
    };
    sys::exit_now(code)
}

fn write_failure(report: &mut fs::File, failure: &Failure) {
    let detail = failure.detail.replace(['\t', '\n'], " ");
    let _ = writeln!(report, "E\t{}\t{}\t{}", failure.stage, failure.errno, detail);
}

fn enter(spec: &Spec, exec: &Exec, identity: Identity, command_mask: sys::SigSet, report: &mut fs::File) -> Step<sys::WaitStatus> {
    // If pirca dies, the kernel kills init, and with init everything else in the jail.
    sys::set_parent_death_signal(sys::SIGKILL).stage("init", || "parent death signal".into())?;

    // One uid and one gid exist inside: the caller's own. Files keep their owner, and there is
    // no id to switch to.
    fs::write("/proc/self/setgroups", "deny").stage("identity", || "setgroups".into())?;
    fs::write("/proc/self/uid_map", format!("{0} {0} 1", identity.uid)).stage("identity", || "uid_map".into())?;
    fs::write("/proc/self/gid_map", format!("{0} {0} 1", identity.gid)).stage("identity", || "gid_map".into())?;

    sys::set_hostname(&spec.hostname).stage("hostname", || spec.hostname.clone())?;
    build_root(spec)?;
    std::env::set_current_dir(&exec.cwd).stage("cwd", || exec.cwd.display().to_string())?;
    if spec.network == Network::Isolated {
        sys::loopback_up().stage("loopback", String::new)?;
    }

    sys::set_no_new_privs().stage("limits", || "no_new_privs".into())?;
    sys::set_resource_limit(sys::Resource::Processes, spec.limits.processes).stage("limits", || "processes".into())?;
    sys::set_resource_limit(sys::Resource::OpenFiles, spec.limits.open_files).stage("limits", || "open files".into())?;
    sys::set_resource_limit(sys::Resource::CoreFileBytes, 0).stage("limits", || "core files".into())?;
    // The command has the same uid as init. This keeps it from attaching to init or reading
    // its memory.
    sys::set_dumpable(false).stage("limits", || "dumpable".into())?;

    // Pid 1 only receives signals it asks for. Blocking them and reading a descriptor needs no
    // handler, so no code here runs in signal context.
    let watched = sys::SigSet::empty().with(sys::SIGTERM).with(sys::SIGCHLD);
    sys::block_signals(&watched).stage("init", || "signal mask".into())?;
    let signals = sys::signal_fd(&watched).stage("init", || "signal descriptor".into())?;

    match sys::clone3(0).stage("init", || "fork".into())? {
        sys::Fork::Child => {
            let failure = start_command(exec, command_mask);
            write_failure(report, &failure);
            sys::exit_now(127)
        }
        sys::Fork::Parent { pid, .. } => wait_for(pid, &signals),
    }
}

/// Runs in the command's own process, after the fork and before `execve`. Returns only when the
/// command could not be started.
fn start_command(exec: &Exec, command_mask: sys::SigSet) -> Failure {
    let result = (|| {
        sys::set_signal_mask(&command_mask).stage("exec", || "signal mask".into())?;
        // Rust ignores SIGPIPE at startup. A command that inherits that never notices when the
        // reader of its output goes away.
        sys::reset_signal(sys::SIGPIPE);
        sys::install_seccomp_filter(&seccomp::filter()).stage("seccomp", String::new)?;
        Ok(())
    })();
    if let Err(failure) = result {
        return failure;
    }
    // `execvpe` searches the PATH of the calling process, so the jail's PATH has to be this
    // process's PATH for a moment.
    let path = exec.env.iter().find(|(name, _)| name == "PATH").map_or("/usr/bin:/bin", |(_, value)| value.as_str());
    std::env::set_var("PATH", path);
    let error = sys::exec_command(&exec.argv[0], &exec.argv, &exec.env);
    Failure { stage: "exec", errno: error.raw_os_error().unwrap_or(0), detail: exec.argv[0].clone() }
}

/// Init's whole life after setup: reap whatever dies, pass a request to stop on to everyone, and
/// return when the command itself has ended.
fn wait_for(command: sys::Pid, signals: &OwnedFd) -> Step<sys::WaitStatus> {
    let mut fds = [sys::PollFd::readable(signals.as_raw_fd())];
    loop {
        sys::poll_fds(&mut fds, -1).stage("init", || "poll".into())?;
        while let Some(signal) = sys::read_signal(signals.as_fd()).stage("init", || "signal".into())? {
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

/// Where the host's tree is visible while the new root is being assembled.
const OLD: &str = "/oldroot";
/// Where the new root is assembled.
const NEW: &str = "/newroot";
/// Private mount points for the pieces of overlays. They never appear inside the jail.
const PARTS: &str = "/parts";

fn on_host(path: &Path) -> PathBuf {
    Path::new(OLD).join(path.strip_prefix("/").unwrap_or(path))
}

fn in_jail(path: &Path) -> PathBuf {
    Path::new(NEW).join(path.strip_prefix("/").unwrap_or(path))
}

/// Builds the view from `spec` on an empty tmpfs and makes it the root of this mount namespace.
///
/// The sequence is the one bubblewrap uses. Pivot into a scratch tmpfs first, so that the whole
/// host tree hangs under one directory and nothing in the new root can shadow a source path.
/// Assemble the new root from it. Then pivot into the new root and detach the host tree.
fn build_root(spec: &Spec) -> Step<()> {
    // Nothing mounted from here on may propagate back to the host's mount namespace.
    sys::mount_fs(None, Path::new("/"), None, sys::MS_REC | sys::MS_PRIVATE, None).stage("root", || "make mounts private".into())?;

    let scratch = ["/tmp", "/var/tmp", "/mnt", "/run", "/usr"]
        .iter()
        .map(Path::new)
        .find(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()))
        .ok_or(Failure { stage: "root", errno: 0, detail: "no directory to assemble the root in".into() })?;
    sys::mount_fs(Some(Path::new("tmpfs")), scratch, Some("tmpfs"), sys::MS_NOSUID | sys::MS_NODEV, Some("mode=0755,size=16m")).stage("root", || "scratch tmpfs".into())?;
    for name in ["newroot", "oldroot", "parts"] {
        fs::create_dir(scratch.join(name)).stage("root", || name.into())?;
    }
    let new_root = scratch.join("newroot");
    sys::mount_fs(Some(&new_root), &new_root, None, sys::MS_BIND | sys::MS_REC, None).stage("root", || "bind the new root".into())?;
    sys::pivot_root(scratch, &scratch.join("oldroot")).stage("root", || "pivot into the scratch tmpfs".into())?;
    std::env::set_current_dir("/").stage("root", || "chdir".into())?;

    for (index, mount) in spec.mounts.iter().enumerate() {
        apply(mount, index, spec.network)?;
    }

    // The skeleton of the root is not a place to write. Only what was mounted writable is.
    sys::add_mount_attrs(Path::new(NEW), sys::MOUNT_ATTR_RDONLY, false).stage("root", || "seal the skeleton".into())?;
    sys::unmount_detach(Path::new(OLD)).stage("root", || "detach the host tree".into())?;
    std::env::set_current_dir(NEW).stage("root", || "enter the new root".into())?;
    // Pivoting a directory onto itself stacks the old root on top of the new one, and detaching
    // "." then removes it. No directory for the old root has to exist inside the jail.
    sys::pivot_root(Path::new("."), Path::new(".")).stage("root", || "pivot into the new root".into())?;
    sys::unmount_detach(Path::new(".")).stage("root", || "detach the scratch tmpfs".into())?;
    std::env::set_current_dir("/").stage("root", || "chdir".into())?;
    Ok(())
}

/// A path from the spec is used to build paths under `/oldroot` and `/newroot`. One `..` would
/// let it point anywhere, so every path is checked before it is used.
fn checked(path: &Path) -> Step<&Path> {
    let normal = path.is_absolute() && path.components().all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
    if normal {
        Ok(path)
    } else {
        refuse("spec", format!("{} is not a normalized absolute path", path.display()))
    }
}

fn make_dirs(path: &Path) -> Step<()> {
    fs::create_dir_all(path).stage("mountpoint", || path.display().to_string())
}

/// Creates what a bind mount needs to land on: a directory for a directory, a file for anything else.
fn make_target_like(source: &Path, target: &Path) -> Step<()> {
    let is_dir = fs::metadata(source).stage("bind", || format!("{} does not exist", source.display()))?.is_dir();
    if is_dir {
        return make_dirs(target);
    }
    if let Some(parent) = target.parent() {
        make_dirs(parent)?;
    }
    if fs::symlink_metadata(target).is_err() {
        fs::File::create(target).stage("mountpoint", || target.display().to_string())?;
    }
    Ok(())
}

fn apply(mount: &Mount, index: usize, network: Network) -> Step<()> {
    let nosuid_nodev = sys::MS_NOSUID | sys::MS_NODEV;
    match mount {
        Mount::Dir { target } => make_dirs(&in_jail(checked(target)?)),
        Mount::Symlink { target, points_to } => {
            let link = in_jail(checked(target)?);
            if let Some(parent) = link.parent() {
                make_dirs(parent)?;
            }
            symlink(points_to, &link).stage("symlink", || target.display().to_string())
        }
        Mount::Bind { source, target, writable } => {
            let from = on_host(checked(source)?);
            let to = in_jail(checked(target)?);
            make_target_like(&from, &to)?;
            sys::mount_fs(Some(&from), &to, None, sys::MS_BIND | sys::MS_REC, None).stage("bind", || source.display().to_string())?;
            let attrs = sys::MOUNT_ATTR_NOSUID | sys::MOUNT_ATTR_NODEV | if *writable { 0 } else { sys::MOUNT_ATTR_RDONLY };
            sys::add_mount_attrs(&to, attrs, true).stage("bind", || format!("{} (attributes)", source.display()))
        }
        Mount::Tmpfs { target, size_mb, mode } => {
            let to = in_jail(checked(target)?);
            make_dirs(&to)?;
            let data = format!("mode={mode:o},size={size_mb}m");
            sys::mount_fs(Some(Path::new("tmpfs")), &to, Some("tmpfs"), nosuid_nodev, Some(&data)).stage("tmpfs", || target.display().to_string())
        }
        Mount::Overlay { target, base, lower_dir, lower_names, scratch } => {
            // The kernel parses the overlay's options as text, where `,` and `:` separate
            // items, and the whole string is limited to one page. So every piece is first bound
            // to a short private path made of safe characters, and the layers are named
            // relative to the directory that holds them.
            let parts = Path::new(PARTS).join(index.to_string());
            for (name, source) in [("base", base), ("layers", lower_dir), ("rw", scratch)] {
                let to = parts.join(name);
                make_dirs(&to)?;
                sys::mount_fs(Some(&on_host(checked(source)?)), &to, None, sys::MS_BIND, None).stage("overlay", || source.display().to_string())?;
            }
            if let Some(bad) = lower_names.iter().find(|name| name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_alphanumeric())) {
                return refuse("overlay", format!("layer name {bad:?} is not alphanumeric"));
            }
            let mut lower = lower_names.join(":");
            if !lower.is_empty() {
                lower.push(':');
            }
            let data = format!("lowerdir={lower}{0}/base,upperdir={0}/rw/upper,workdir={0}/rw/work,userxattr,index=off", parts.display());
            if data.len() >= 4096 {
                return refuse("overlay", format!("{} layers do not fit in one mount", lower_names.len()));
            }
            let to = in_jail(checked(target)?);
            make_dirs(&to)?;
            std::env::set_current_dir(parts.join("layers")).stage("overlay", || "enter the layers".into())?;
            let mounted = sys::mount_fs(Some(Path::new("overlay")), &to, Some("overlay"), nosuid_nodev, Some(&data)).stage("overlay", || target.display().to_string());
            std::env::set_current_dir("/").stage("overlay", || "chdir".into())?;
            mounted
        }
        Mount::Mask { target } => {
            let to = in_jail(checked(target)?);
            match fs::symlink_metadata(&to) {
                Ok(meta) if meta.is_dir() => {
                    sys::mount_fs(Some(Path::new("tmpfs")), &to, Some("tmpfs"), nosuid_nodev | sys::MS_RDONLY, Some("mode=0000,size=4k")).stage("mask", || target.display().to_string())
                }
                Ok(meta) if meta.is_file() => {
                    sys::mount_fs(Some(&on_host(Path::new("/dev/null"))), &to, None, sys::MS_BIND, None).stage("mask", || target.display().to_string())
                }
                _ => Ok(()),
            }
        }
        Mount::Proc => {
            let to = in_jail(Path::new("/proc"));
            make_dirs(&to)?;
            sys::mount_fs(Some(Path::new("proc")), &to, Some("proc"), nosuid_nodev | sys::MS_NOEXEC, None).stage("proc", String::new)
        }
        Mount::Sys => {
            let to = in_jail(Path::new("/sys"));
            make_dirs(&to)?;
            match network {
                // A new sysfs shows the devices of the network namespace of whoever mounts it,
                // and only the owner of that namespace may mount one.
                Network::Isolated => {
                    sys::mount_fs(Some(Path::new("sysfs")), &to, Some("sysfs"), nosuid_nodev | sys::MS_NOEXEC | sys::MS_RDONLY, None).stage("sys", String::new)
                }
                Network::Host => {
                    sys::mount_fs(Some(&on_host(Path::new("/sys"))), &to, None, sys::MS_BIND | sys::MS_REC, None).stage("sys", String::new)?;
                    sys::add_mount_attrs(&to, sys::MOUNT_ATTR_RDONLY | sys::MOUNT_ATTR_NOSUID | sys::MOUNT_ATTR_NODEV, true).stage("sys", || "attributes".into())
                }
            }
        }
        Mount::Dev { shm_mb } => build_dev(*shm_mb),
    }
}

fn build_dev(shm_mb: u32) -> Step<()> {
    let dev = in_jail(Path::new("/dev"));
    make_dirs(&dev)?;
    sys::mount_fs(Some(Path::new("tmpfs")), &dev, Some("tmpfs"), sys::MS_NOSUID, Some("mode=0755,size=4m")).stage("dev", || "tmpfs".into())?;
    // Device nodes cannot be created without privilege, so the host's own are bound in.
    for name in ["null", "zero", "full", "random", "urandom", "tty"] {
        let to = dev.join(name);
        fs::File::create(&to).stage("dev", || name.into())?;
        sys::mount_fs(Some(&on_host(&Path::new("/dev").join(name))), &to, None, sys::MS_BIND, None).stage("dev", || name.into())?;
    }
    for (name, points_to) in [("fd", "/proc/self/fd"), ("stdin", "/proc/self/fd/0"), ("stdout", "/proc/self/fd/1"), ("stderr", "/proc/self/fd/2"), ("ptmx", "pts/ptmx")] {
        symlink(points_to, dev.join(name)).stage("dev", || name.into())?;
    }
    let shm = dev.join("shm");
    make_dirs(&shm)?;
    sys::mount_fs(Some(Path::new("tmpfs")), &shm, Some("tmpfs"), sys::MS_NOSUID | sys::MS_NODEV, Some(&format!("mode=1777,size={shm_mb}m"))).stage("dev", || "shm".into())?;
    let pts = dev.join("pts");
    make_dirs(&pts)?;
    sys::mount_fs(Some(Path::new("devpts")), &pts, Some("devpts"), sys::MS_NOSUID | sys::MS_NOEXEC, Some("newinstance,ptmxmode=0666,mode=0620")).stage("dev", || "pts".into())
}

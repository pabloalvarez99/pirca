//! The only module allowed to use `unsafe`.
//!
//! Each function wraps one Linux system call or libc function and returns `io::Result`. No policy
//! lives here: nothing in this file decides what to mount, block or allow. The last section
//! wraps the CPU's SHA-256 instructions, which are also only reachable through `unsafe`.
//!
//! pirca links no crates, so the foreign declarations are written by hand. They use libc's own
//! wrappers wherever one exists, because those hide the differences between architectures. Raw
//! system call numbers appear only for calls that libc does not wrap, and all but `pivot_root`
//! have the same number on every architecture pirca supports.
#![allow(unsafe_code)]

use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CString, OsStr};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
compile_error!("pirca supports Linux on x86_64 and aarch64 only");

extern "C" {
    fn syscall(num: c_long, ...) -> c_long;
    fn mount(
        src: *const c_char,
        target: *const c_char,
        fstype: *const c_char,
        flags: c_ulong,
        data: *const c_void,
    ) -> c_int;
    fn umount2(target: *const c_char, flags: c_int) -> c_int;
    fn prctl(option: c_int, ...) -> c_int;
    fn execvpe(
        file: *const c_char,
        argv: *const *const c_char,
        envp: *const *const c_char,
    ) -> c_int;
    fn _exit(code: c_int) -> !;
    fn wait4(pid: c_int, status: *mut c_int, options: c_int, rusage: *mut RawRusage) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn getuid() -> c_uint;
    fn getgid() -> c_uint;
    fn unshare(flags: c_int) -> c_int;
    fn setrlimit(resource: c_int, rlim: *const RawRlimit) -> c_int;
    fn getrlimit(resource: c_int, rlim: *mut RawRlimit) -> c_int;
    fn sethostname(name: *const c_char, len: usize) -> c_int;
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
    fn dup3(old: c_int, new: c_int, flags: c_int) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn flock(fd: c_int, op: c_int) -> c_int;
    fn sigprocmask(how: c_int, set: *const SigSet, old: *mut SigSet) -> c_int;
    fn signalfd(fd: c_int, mask: *const SigSet, flags: c_int) -> c_int;
    fn signal(sig: c_int, handler: usize) -> usize;
    fn mknod(path: *const c_char, mode: c_uint, dev: c_ulong) -> c_int;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn openat(dirfd: c_int, path: *const c_char, flags: c_int, ...) -> c_int;
    fn mkdirat(dirfd: c_int, path: *const c_char, mode: c_uint) -> c_int;
    fn symlinkat(points_to: *const c_char, dirfd: c_int, path: *const c_char) -> c_int;
    fn syncfs(fd: c_int) -> c_int;
    fn lgetxattr(
        path: *const c_char,
        name: *const c_char,
        value: *mut c_void,
        size: usize,
    ) -> isize;
    fn lsetxattr(
        path: *const c_char,
        name: *const c_char,
        value: *const c_void,
        size: usize,
        flags: c_int,
    ) -> c_int;
    fn lremovexattr(path: *const c_char, name: *const c_char) -> c_int;
    fn llistxattr(path: *const c_char, list: *mut c_char, size: usize) -> isize;
    fn utimensat(dirfd: c_int, path: *const c_char, times: *const Timespec, flags: c_int) -> c_int;
    fn clock_gettime(clock: c_int, time: *mut Timespec) -> c_int;
    fn tcgetattr(fd: c_int, termios: *mut Termios) -> c_int;
    fn tcsetattr(fd: c_int, actions: c_int, termios: *const Termios) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
}

fn cvt(ret: c_int) -> io::Result<c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

fn cvt_long(ret: c_long) -> io::Result<c_long> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

fn cstr(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}

fn cname(text: &str) -> io::Result<CString> {
    CString::new(text)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "string contains a NUL byte"))
}

// ───────────────────────────── processes ─────────────────────────────

/// A process id as the calling namespace sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pid(pub i32);

impl Pid {
    /// Every process the caller may signal, as `kill(2)` defines `-1`.
    pub const EVERYONE: Pid = Pid(-1);
}

pub const CLONE_NEWNS: u64 = 0x0002_0000;
pub const CLONE_NEWCGROUP: u64 = 0x0200_0000;
pub const CLONE_NEWUTS: u64 = 0x0400_0000;
pub const CLONE_NEWIPC: u64 = 0x0800_0000;
pub const CLONE_NEWUSER: u64 = 0x1000_0000;
pub const CLONE_NEWPID: u64 = 0x2000_0000;
pub const CLONE_NEWNET: u64 = 0x4000_0000;
const CLONE_PIDFD: u64 = 0x0000_1000;

pub const SIGHUP: i32 = 1;
pub const SIGINT: i32 = 2;
pub const SIGQUIT: i32 = 3;
pub const SIGKILL: i32 = 9;
pub const SIGPIPE: i32 = 13;
pub const SIGTERM: i32 = 15;
pub const SIGCHLD: i32 = 17;
/// Sent when the size of the terminal's window changes.
pub const SIGWINCH: i32 = 28;

const SYS_OPEN_TREE: c_long = 428;
const SYS_MOVE_MOUNT: c_long = 429;
const SYS_CLONE3: c_long = 435;
const SYS_CLOSE_RANGE: c_long = 436;
const SYS_OPENAT2: c_long = 437;
const SYS_MOUNT_SETATTR: c_long = 442;
const SYS_LANDLOCK_CREATE_RULESET: c_long = 444;
const SYS_LANDLOCK_ADD_RULE: c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: c_long = 446;
#[cfg(target_arch = "x86_64")]
const SYS_PIVOT_ROOT: c_long = 155;
#[cfg(target_arch = "aarch64")]
const SYS_PIVOT_ROOT: c_long = 41;

#[repr(C)]
#[derive(Default)]
struct CloneArgs {
    flags: u64,
    pidfd: u64,
    child_tid: u64,
    parent_tid: u64,
    exit_signal: u64,
    stack: u64,
    stack_size: u64,
    tls: u64,
}

/// Which side of a fork the caller is on.
pub enum Fork {
    Parent { pid: Pid, pidfd: OwnedFd },
    Child,
}

/// Forks the calling process into the namespaces named by `flags`.
///
/// The child keeps running the caller's code on a copy of its memory, as after `fork(2)`. That
/// is only sound when the caller has a single thread, which `jail` verifies before calling.
pub fn clone3(flags: u64) -> io::Result<Fork> {
    let mut pidfd: c_int = -1;
    let args = CloneArgs {
        flags: flags | CLONE_PIDFD,
        pidfd: &mut pidfd as *mut c_int as u64,
        exit_signal: SIGCHLD as u64,
        ..CloneArgs::default()
    };
    // SAFETY: `args` and `pidfd` outlive the call, and no stack is passed, so the child returns
    // here on a copy of this stack exactly as `fork` would.
    let ret = unsafe {
        syscall(
            SYS_CLONE3,
            &args as *const CloneArgs,
            std::mem::size_of::<CloneArgs>(),
        )
    };
    match cvt_long(ret)? {
        0 => Ok(Fork::Child),
        // SAFETY: the kernel stored a new descriptor that nothing else owns.
        pid => Ok(Fork::Parent {
            pid: Pid(pid as i32),
            pidfd: unsafe { OwnedFd::from_raw_fd(pidfd) },
        }),
    }
}

/// Replaces the process image, searching `PATH` from `env` for `file`. Returns only on failure.
pub fn exec_command(file: &str, argv: &[String], env: &[(String, String)]) -> io::Error {
    let build = || -> io::Result<(CString, Vec<CString>, Vec<CString>)> {
        let args = argv
            .iter()
            .map(|arg| cname(arg))
            .collect::<io::Result<Vec<_>>>()?;
        let vars = env
            .iter()
            .map(|(name, value)| cname(&format!("{name}={value}")))
            .collect::<io::Result<Vec<_>>>()?;
        Ok((cname(file)?, args, vars))
    };
    let (file, args, vars) = match build() {
        Ok(parts) => parts,
        Err(error) => return error,
    };
    let mut arg_ptrs: Vec<*const c_char> = args.iter().map(|arg| arg.as_ptr()).collect();
    arg_ptrs.push(std::ptr::null());
    let mut var_ptrs: Vec<*const c_char> = vars.iter().map(|var| var.as_ptr()).collect();
    var_ptrs.push(std::ptr::null());
    // SAFETY: all three arrays are NUL terminated and outlive the call.
    unsafe { execvpe(file.as_ptr(), arg_ptrs.as_ptr(), var_ptrs.as_ptr()) };
    io::Error::last_os_error()
}

/// Ends the process at once, without running destructors or flushing buffers.
pub fn exit_now(code: i32) -> ! {
    // SAFETY: `_exit` takes no pointers and does not return.
    unsafe { _exit(code) }
}

/// How a waited-for process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitStatus {
    Exited(i32),
    Signaled(i32),
}

impl WaitStatus {
    fn from_raw(status: c_int) -> WaitStatus {
        let signal = status & 0x7f;
        if signal == 0 {
            WaitStatus::Exited((status >> 8) & 0xff)
        } else {
            WaitStatus::Signaled(signal)
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct RawRusage {
    utime_sec: i64,
    utime_usec: i64,
    stime_sec: i64,
    stime_usec: i64,
    maxrss_kb: i64,
    rest: [i64; 13],
}

/// What a process tree cost, as the kernel accounted it to the waiting parent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rusage {
    pub user_ms: u64,
    pub system_ms: u64,
    /// The largest resident set of any single process in the tree.
    pub max_rss_kb: u64,
}

const WNOHANG: c_int = 1;

/// Waits for `pid`. With `nohang`, returns `None` when it has not ended yet.
pub fn wait4_pid(pid: Pid, nohang: bool) -> io::Result<Option<(WaitStatus, Rusage)>> {
    let mut status: c_int = 0;
    let mut raw = RawRusage::default();
    loop {
        // SAFETY: both out pointers refer to live locals.
        let ret = unsafe {
            wait4(
                pid.0,
                &mut status,
                if nohang { WNOHANG } else { 0 },
                &mut raw,
            )
        };
        match cvt(ret) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    let usage = Rusage {
        user_ms: (raw.utime_sec * 1000 + raw.utime_usec / 1000) as u64,
        system_ms: (raw.stime_sec * 1000 + raw.stime_usec / 1000) as u64,
        max_rss_kb: raw.maxrss_kb as u64,
    };
    Ok(Some((WaitStatus::from_raw(status), usage)))
}

/// Reaps one child that has already ended, if there is one.
pub fn reap_any() -> io::Result<Option<(Pid, WaitStatus)>> {
    let mut status: c_int = 0;
    // SAFETY: the status pointer refers to a live local and no rusage is requested.
    let ret = unsafe { wait4(-1, &mut status, WNOHANG, std::ptr::null_mut()) };
    match cvt(ret) {
        Ok(0) => Ok(None),
        Ok(pid) => Ok(Some((Pid(pid), WaitStatus::from_raw(status)))),
        Err(error) if error.raw_os_error() == Some(ECHILD) => Ok(None),
        Err(error) => Err(error),
    }
}

pub const ECHILD: i32 = 10;
pub const EPERM: i32 = 1;
pub const ENOENT: i32 = 2;
pub const EACCES: i32 = 13;
pub const ENOSYS: i32 = 38;
pub const ENODATA: i32 = 61;
pub const EBADFD: i32 = 77;
pub const ENOTSUP: i32 = 95;

pub fn send_signal(pid: Pid, sig: i32) -> io::Result<()> {
    // SAFETY: `kill` takes no pointers.
    cvt(unsafe { kill(pid.0, sig) }).map(drop)
}

/// Asks the kernel whether this process may add and remove names in the directory `path`,
/// with the identity and the capabilities it has now. libc's `access` asks on behalf of the
/// real uid and leaves the capabilities out. That is the wrong question inside pirca's own
/// user namespace, where a capability is what lets pirca into the caller's closed
/// directories.
pub fn can_change_dir(path: &Path) -> io::Result<()> {
    const SYS_FACCESSAT2: c_long = 439;
    const AT_FDCWD: c_int = -100;
    const AT_EACCESS: c_int = 0x200;
    const WRITE_AND_SEARCH: c_int = 2 | 1;
    let path = cstr(path)?;
    // SAFETY: the pointer is a NUL-terminated string that outlives the call.
    cvt_long(unsafe {
        syscall(
            SYS_FACCESSAT2,
            AT_FDCWD,
            path.as_ptr(),
            WRITE_AND_SEARCH,
            AT_EACCESS,
        )
    })
    .map(drop)
}

pub fn uid() -> u32 {
    // SAFETY: `getuid` cannot fail and takes no arguments.
    unsafe { getuid() }
}

pub fn gid() -> u32 {
    // SAFETY: `getgid` cannot fail and takes no arguments.
    unsafe { getgid() }
}

/// Moves this process into a user namespace of its own, in which the caller's uid and gid are
/// the only ones that exist.
///
/// Inside it the process holds every capability, and the kernel honours them for the files
/// whose owner and group both exist there, which are the caller's own. pirca can then read a
/// file of mode 000 and add a name to a read-only directory, as their owner could after a
/// `chmod`, without changing a mode. Files of other users, and files of a group other than the
/// caller's own, are as far out of reach as before.
///
/// The process must have a single thread.
pub fn enter_user_namespace() -> io::Result<()> {
    // Read first. Between `unshare` and the maps, both read as the kernel's overflow id.
    let (uid, gid) = (uid(), gid());
    // SAFETY: `unshare` takes no pointers.
    cvt(unsafe { unshare(CLONE_NEWUSER as c_int) })?;
    std::fs::write("/proc/self/setgroups", "deny")?;
    std::fs::write("/proc/self/uid_map", format!("{uid} {uid} 1"))?;
    std::fs::write("/proc/self/gid_map", format!("{gid} {gid} 1"))
}

const PR_SET_PDEATHSIG: c_int = 1;
const PR_SET_DUMPABLE: c_int = 4;
const PR_SET_SECCOMP: c_int = 22;
const PR_SET_NO_NEW_PRIVS: c_int = 38;

/// Asks the kernel to send `sig` to this process when its parent dies.
pub fn set_parent_death_signal(sig: i32) -> io::Result<()> {
    // SAFETY: the option takes one integer argument.
    cvt(unsafe {
        prctl(
            PR_SET_PDEATHSIG,
            sig as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
        )
    })
    .map(drop)
}

/// Makes privilege gain through `execve` impossible for this process and its descendants.
pub fn set_no_new_privs() -> io::Result<()> {
    // SAFETY: the option takes one integer argument.
    cvt(unsafe {
        prctl(
            PR_SET_NO_NEW_PRIVS,
            1 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
        )
    })
    .map(drop)
}

/// Controls whether other processes of the same user may attach to or inspect this one.
pub fn set_dumpable(dumpable: bool) -> io::Result<()> {
    // SAFETY: the option takes one integer argument.
    cvt(unsafe {
        prctl(
            PR_SET_DUMPABLE,
            dumpable as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
        )
    })
    .map(drop)
}

/// Gives up every capability of the calling process, for good: neither it nor anything it
/// starts can be given one again.
///
/// A process holds every capability of the user namespace it made, and a process whose uid
/// is 0 there gets them all back each time it runs a program. The kernel grants nothing
/// that is not in the bounding set, so the set is emptied first, while the capability to do
/// that is still held.
pub fn drop_capabilities() -> io::Result<()> {
    const PR_CAPBSET_DROP: c_int = 24;
    const PR_CAP_AMBIENT: c_int = 47;
    const PR_CAP_AMBIENT_CLEAR_ALL: c_ulong = 4;
    const EINVAL: i32 = 22;
    #[cfg(target_arch = "x86_64")]
    const SYS_CAPSET: c_long = 126;
    #[cfg(target_arch = "aarch64")]
    const SYS_CAPSET: c_long = 91;
    /// The third version of the call's data has two words per set, for 64 capabilities.
    const VERSION_3: u32 = 0x2008_0522;
    #[repr(C)]
    struct Header {
        version: u32,
        pid: c_int,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Sets {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }

    for capability in 0..64 as c_ulong {
        // SAFETY: the option takes one integer argument.
        if unsafe {
            prctl(
                PR_CAPBSET_DROP,
                capability,
                0 as c_ulong,
                0 as c_ulong,
                0 as c_ulong,
            )
        } != 0
        {
            let error = io::Error::last_os_error();
            // The kernel says this for a number past the last capability it has.
            if error.raw_os_error() == Some(EINVAL) {
                break;
            }
            return Err(error);
        }
    }
    // SAFETY: the option takes integer arguments.
    cvt(unsafe {
        prctl(
            PR_CAP_AMBIENT,
            PR_CAP_AMBIENT_CLEAR_ALL,
            0 as c_ulong,
            0 as c_ulong,
            0 as c_ulong,
        )
    })?;
    let header = Header {
        version: VERSION_3,
        pid: 0,
    };
    let none = [Sets {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    }; 2];
    // SAFETY: both pointers refer to live values of the layout this version of the call reads.
    cvt_long(unsafe { syscall(SYS_CAPSET, &header as *const Header, none.as_ptr()) }).map(drop)
}

#[repr(C)]
struct RawRlimit {
    soft: u64,
    hard: u64,
}

/// A resource limit pirca sets. The numbers are the same on x86_64 and aarch64.
#[derive(Clone, Copy, Debug)]
pub enum Resource {
    CoreFileBytes = 4,
    Processes = 6,
}

/// Lowers a resource limit to `limit`, or leaves it where it is when it is already lower.
/// The limit can never be raised again by this process or its descendants.
pub fn lower_resource_limit(resource: Resource, limit: u64) -> io::Result<()> {
    let mut current = RawRlimit { soft: 0, hard: 0 };
    // SAFETY: the pointer refers to a live local of the layout the kernel expects.
    cvt(unsafe { getrlimit(resource as c_int, &mut current) })?;
    let value = limit.min(current.hard);
    let wanted = RawRlimit {
        soft: value,
        hard: value,
    };
    // SAFETY: as above.
    cvt(unsafe { setrlimit(resource as c_int, &wanted) }).map(drop)
}

pub fn set_hostname(name: &str) -> io::Result<()> {
    // SAFETY: the pointer and length describe a live byte slice.
    cvt(unsafe { sethostname(name.as_ptr() as *const c_char, name.len()) }).map(drop)
}

// ───────────────────────────── descriptors ─────────────────────────────

const F_DUPFD_CLOEXEC: c_int = 1030;
const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
const O_NONBLOCK: c_int = 0o4000;

/// Duplicates `fd` onto the lowest free number that is at least `min`, closed on exec.
pub fn dup_above(fd: BorrowedFd, min: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: the command takes one integer argument and returns a new descriptor we then own.
    let new = cvt(unsafe { fcntl(fd.as_raw_fd(), F_DUPFD_CLOEXEC, min) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(new) })
}

/// Takes standard output away from the rest of the program. Returns a descriptor for where
/// it led, closed on exec, and makes descriptor 1 lead where standard error leads.
///
/// A server that speaks a protocol on standard output calls this first. After it, a stray
/// `println!` anywhere in the program lands in the log, and cannot corrupt the protocol.
pub fn take_stdout() -> io::Result<OwnedFd> {
    let taken = dup_above(io::stdout().as_fd(), 3)?;
    // SAFETY: both descriptors are open, and `dup3` takes no pointers.
    cvt(unsafe { dup3(2, 1, 0) })?;
    Ok(taken)
}

/// Rebuilds the descriptor table of a freshly forked child.
///
/// `stdio[n]`, when given, becomes descriptor `n`. The `extra` descriptors become 3, 4 and so
/// on, in order; the flag says whether a later `execve` keeps them. Every other descriptor is
/// closed, so nothing the parent had open can leak into the command. Returns handles for the
/// extras at their new numbers.
pub fn rebuild_fd_table(
    stdio: [Option<OwnedFd>; 3],
    extra: Vec<(OwnedFd, bool)>,
) -> io::Result<Vec<OwnedFd>> {
    const ABOVE_TARGETS: RawFd = 64;
    const O_CLOEXEC: c_int = 0o2000000;
    use std::os::fd::{AsFd, IntoRawFd};
    let mut parked_stdio = [None, None, None];
    for (slot, fd) in parked_stdio.iter_mut().zip(stdio) {
        if let Some(fd) = fd {
            *slot = Some(dup_above(fd.as_fd(), ABOVE_TARGETS)?);
        }
    }
    let mut parked_extra = Vec::new();
    for (fd, inheritable) in extra {
        parked_extra.push((dup_above(fd.as_fd(), ABOVE_TARGETS)?, inheritable));
    }
    for (target, fd) in parked_stdio.iter().enumerate() {
        if let Some(fd) = fd {
            // SAFETY: `dup3` takes no pointers. Replacing a standard stream is the intent.
            cvt(unsafe { dup3(fd.as_raw_fd(), target as RawFd, 0) })?;
        }
    }
    let mut placed = Vec::new();
    for (index, (fd, inheritable)) in parked_extra.iter().enumerate() {
        let target = 3 + index as RawFd;
        // SAFETY: `dup3` takes no pointers, and the new descriptor is owned by the handle below.
        cvt(unsafe {
            dup3(
                fd.as_raw_fd(),
                target,
                if *inheritable { 0 } else { O_CLOEXEC },
            )
        })?;
        placed.push(unsafe { OwnedFd::from_raw_fd(target) });
    }
    // The parked copies are closed by number below, so their handles must not close them again.
    for fd in parked_stdio.into_iter().flatten() {
        let _ = fd.into_raw_fd();
    }
    let first_free = 3 + parked_extra.len() as RawFd;
    for (fd, _) in parked_extra {
        let _ = fd.into_raw_fd();
    }
    close_from(first_free)?;
    Ok(placed)
}

/// Closes every descriptor numbered `first` or higher.
fn close_from(first: RawFd) -> io::Result<()> {
    // SAFETY: `close_range` takes no pointers. Callers run it in a forked child that owns no
    // Rust handles above `first`.
    cvt_long(unsafe { syscall(SYS_CLOSE_RANGE, first as c_uint, c_uint::MAX, 0 as c_uint) })
        .map(drop)
}

pub fn set_nonblocking(fd: BorrowedFd, nonblocking: bool) -> io::Result<()> {
    // SAFETY: both commands take integer arguments only.
    let flags = cvt(unsafe { fcntl(fd.as_raw_fd(), F_GETFL) })?;
    let wanted = if nonblocking {
        flags | O_NONBLOCK
    } else {
        flags & !O_NONBLOCK
    };
    cvt(unsafe { fcntl(fd.as_raw_fd(), F_SETFL, wanted) }).map(drop)
}

/// Reads from `fd` without taking ownership of it. `Ok(None)` means it would block.
pub fn read_some(fd: BorrowedFd, buf: &mut [u8]) -> io::Result<Option<usize>> {
    loop {
        // SAFETY: the pointer and length describe a live, writable slice.
        let n = unsafe { read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut c_void, buf.len()) };
        if n >= 0 {
            return Ok(Some(n as usize));
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(None),
            _ => return Err(error),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PollFd {
    fd: RawFd,
    events: i16,
    revents: i16,
}

const POLLIN: i16 = 0x1;
const POLLERR: i16 = 0x8;
const POLLHUP: i16 = 0x10;

impl PollFd {
    /// Watches `fd` for input. A negative number is ignored by the kernel, which lets a caller
    /// keep a fixed array and switch entries off.
    pub fn readable(fd: RawFd) -> PollFd {
        PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        }
    }

    pub fn disable(&mut self) {
        self.fd = -1;
    }

    pub fn is_enabled(&self) -> bool {
        self.fd >= 0
    }

    /// True when there is data to read, or the other end closed, or the descriptor failed.
    pub fn is_ready(&self) -> bool {
        self.revents & (POLLIN | POLLHUP | POLLERR) != 0
    }
}

/// Waits until one of `fds` is ready or `timeout_ms` passes. A negative timeout waits forever.
/// An interrupted wait returns `Ok(())` with nothing ready, so callers re-check their deadline.
pub fn poll_fds(fds: &mut [PollFd], timeout_ms: i32) -> io::Result<()> {
    for entry in fds.iter_mut() {
        entry.revents = 0;
    }
    // SAFETY: the pointer and length describe a live, writable slice of the kernel's layout.
    match cvt(unsafe { poll(fds.as_mut_ptr(), fds.len() as c_ulong, timeout_ms) }) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(()),
        Err(error) => Err(error),
    }
}

const LOCK_SH: c_int = 1;
const LOCK_EX: c_int = 2;
const LOCK_NB: c_int = 4;

/// Takes an advisory lock on `file`. Returns false when `wait` is off and someone else holds it.
/// The kernel drops the lock when the file is closed, including when the process dies.
pub fn lock_file(file: &File, exclusive: bool, wait: bool) -> io::Result<bool> {
    let op = if exclusive { LOCK_EX } else { LOCK_SH } | if wait { 0 } else { LOCK_NB };
    loop {
        // SAFETY: `flock` takes no pointers.
        match cvt(unsafe { flock(file.as_raw_fd(), op) }) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) => return Err(error),
        }
    }
}

// ───────────────────────────── signals ─────────────────────────────

/// A set of signals, in the layout glibc and musl share.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SigSet([u64; 16]);

impl SigSet {
    pub fn empty() -> SigSet {
        SigSet([0; 16])
    }

    pub fn with(mut self, sig: i32) -> SigSet {
        let bit = (sig - 1) as usize;
        self.0[bit / 64] |= 1 << (bit % 64);
        self
    }
}

/// The signals that ask a process to stop.
pub fn stop_signals() -> SigSet {
    SigSet::empty()
        .with(SIGINT)
        .with(SIGTERM)
        .with(SIGHUP)
        .with(SIGQUIT)
}

const SIG_BLOCK: c_int = 0;
const SIG_SETMASK: c_int = 2;
const SFD_NONBLOCK: c_int = 0o4000;
const SFD_CLOEXEC: c_int = 0o2000000;

/// The mask this process had before it changed it for the first time.
static STARTING_MASK: std::sync::OnceLock<SigSet> = std::sync::OnceLock::new();

/// The signal mask this process started with. A command gets this one, whatever pirca has
/// blocked for itself since: a shell that blocks SIGINT to read it from a descriptor must not
/// start commands that Ctrl-C cannot stop.
pub fn starting_signal_mask() -> SigSet {
    *STARTING_MASK.get_or_init(|| {
        let mut current = SigSet::empty();
        // SAFETY: a null set asks only for the current mask, which is written to a live value.
        unsafe { sigprocmask(SIG_BLOCK, std::ptr::null(), &mut current) };
        current
    })
}

/// Adds `set` to the blocked signals and returns the mask that was in force before.
pub fn block_signals(set: &SigSet) -> io::Result<SigSet> {
    starting_signal_mask();
    let mut old = SigSet::empty();
    // SAFETY: both pointers refer to live values of the layout libc expects.
    cvt(unsafe { sigprocmask(SIG_BLOCK, set, &mut old) })?;
    Ok(old)
}

pub fn set_signal_mask(set: &SigSet) -> io::Result<()> {
    starting_signal_mask();
    // SAFETY: the pointer refers to a live value of the layout libc expects.
    cvt(unsafe { sigprocmask(SIG_SETMASK, set, std::ptr::null_mut()) }).map(drop)
}

/// A descriptor that becomes readable when one of the blocked signals in `set` is pending.
pub fn signal_fd(set: &SigSet) -> io::Result<OwnedFd> {
    // SAFETY: the pointer refers to a live value, and the call returns a descriptor we then own.
    let fd = cvt(unsafe { signalfd(-1, set, SFD_NONBLOCK | SFD_CLOEXEC) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Takes one pending signal from a signal descriptor, if any.
pub fn read_signal(fd: BorrowedFd) -> io::Result<Option<i32>> {
    let mut info = [0u8; 128];
    match read_some(fd, &mut info)? {
        Some(128) => Ok(Some(i32::from_ne_bytes([
            info[0], info[1], info[2], info[3],
        ]))),
        _ => Ok(None),
    }
}

/// Restores the default action for `sig`. Rust ignores `SIGPIPE` at startup, and a command that
/// inherits that never sees its pipe close.
pub fn reset_signal(sig: i32) {
    // SAFETY: installing the default disposition (0) is always valid.
    unsafe { signal(sig, 0) };
}

// ───────────────────────────── mounts ─────────────────────────────

pub const MS_RDONLY: u64 = 1;
pub const MS_NOSUID: u64 = 2;
pub const MS_NODEV: u64 = 4;
pub const MS_NOEXEC: u64 = 8;
pub const MS_BIND: u64 = 4096;
pub const MS_REC: u64 = 16384;
pub const MS_PRIVATE: u64 = 1 << 18;
const MNT_DETACH: c_int = 2;

pub fn mount_fs(
    source: Option<&Path>,
    target: &Path,
    fstype: Option<&str>,
    flags: u64,
    data: Option<&str>,
) -> io::Result<()> {
    let source = source.map(cstr).transpose()?;
    let target = cstr(target)?;
    let fstype = fstype.map(cname).transpose()?;
    let data = data.map(cname).transpose()?;
    let ptr = |text: &Option<CString>| text.as_ref().map_or(std::ptr::null(), |text| text.as_ptr());
    // SAFETY: every pointer is either null or a NUL-terminated string that outlives the call.
    cvt(unsafe {
        mount(
            ptr(&source),
            target.as_ptr(),
            ptr(&fstype),
            flags as c_ulong,
            ptr(&data) as *const c_void,
        )
    })
    .map(drop)
}

/// Detaches the mount at `target`. It disappears from the tree now and is freed when unused.
pub fn unmount_detach(target: &Path) -> io::Result<()> {
    let target = cstr(target)?;
    // SAFETY: the pointer is a NUL-terminated string that outlives the call.
    cvt(unsafe { umount2(target.as_ptr(), MNT_DETACH) }).map(drop)
}

pub fn pivot_root(new_root: &Path, put_old: &Path) -> io::Result<()> {
    let new_root = cstr(new_root)?;
    let put_old = cstr(put_old)?;
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    cvt_long(unsafe { syscall(SYS_PIVOT_ROOT, new_root.as_ptr(), put_old.as_ptr()) }).map(drop)
}

pub const MOUNT_ATTR_RDONLY: u64 = 0x1;
pub const MOUNT_ATTR_NOSUID: u64 = 0x2;
pub const MOUNT_ATTR_NODEV: u64 = 0x4;

const AT_EMPTY_PATH: c_uint = 0x1000;
const AT_RECURSIVE: c_uint = 0x8000;
const O_CLOEXEC: c_int = 0o2000000;
const O_PATH: c_int = 0o10000000;
/// An empty path, for calls that act on the descriptor itself.
const EMPTY: *const c_char = c"".as_ptr();

#[repr(C)]
#[derive(Default)]
struct MountAttr {
    set: u64,
    clear: u64,
    propagation: u64,
    userns_fd: u64,
}

/// Adds mount attributes to the mount `location` is on, and with `recursive` to every mount
/// below it.
///
/// Unlike a remount, this only adds flags, so it cannot trip over flags that an unprivileged
/// namespace is not allowed to clear.
pub fn add_mount_attrs(location: BorrowedFd, attrs: u64, recursive: bool) -> io::Result<()> {
    let attr = MountAttr {
        set: attrs,
        ..MountAttr::default()
    };
    let flags = AT_EMPTY_PATH | if recursive { AT_RECURSIVE } else { 0 };
    // SAFETY: the path is a NUL-terminated string and the attribute struct has the layout and
    // size passed.
    cvt_long(unsafe {
        syscall(
            SYS_MOUNT_SETATTR,
            location.as_raw_fd(),
            EMPTY,
            flags,
            &attr as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        )
    })
    .map(drop)
}

/// Opens `path` as a location: a descriptor that names a place in the file tree without
/// giving the right to read or write it. A location can be where a mount goes, what a mount
/// is copied from, or the directory another call starts at.
pub fn open_location(path: &Path) -> io::Result<OwnedFd> {
    let path = cstr(path)?;
    // SAFETY: the path is a NUL-terminated string that outlives the call.
    let fd = cvt(unsafe { open(path.as_ptr(), O_PATH | O_CLOEXEC) })?;
    // SAFETY: the kernel just returned this descriptor and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// Opens `path` as a location, resolving it as if `root` were the root directory. A symbolic
/// link on the way, absolute or with `..`, leads to a place inside `root` or fails. It cannot
/// lead out.
pub fn open_inside(root: BorrowedFd, path: &Path) -> io::Result<OwnedFd> {
    const RESOLVE_IN_ROOT: u64 = 0x10;
    const EAGAIN: i32 = 11;
    let relative = path.strip_prefix("/").unwrap_or(path);
    let relative = cstr(if relative.as_os_str().is_empty() {
        Path::new(".")
    } else {
        relative
    })?;
    let how = OpenHow {
        flags: (O_PATH | O_CLOEXEC) as u64,
        mode: 0,
        resolve: RESOLVE_IN_ROOT,
    };
    let mut attempts = 0;
    loop {
        // SAFETY: the path is NUL terminated and `how` has the layout and size passed.
        let fd = unsafe {
            syscall(
                SYS_OPENAT2,
                root.as_raw_fd(),
                relative.as_ptr(),
                &how as *const OpenHow,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if fd >= 0 {
            // SAFETY: the kernel just returned this descriptor and nothing else owns it.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) });
        }
        let error = io::Error::last_os_error();
        // The kernel answers "try again" when something was renamed while it walked the path.
        attempts += 1;
        if error.raw_os_error() != Some(EAGAIN) || attempts == 16 {
            return Err(error);
        }
    }
}

fn cname_of(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name contains a NUL byte"))
}

/// Creates the directory `name` inside the directory `dir`.
pub fn make_dir_at(dir: BorrowedFd, name: &OsStr, mode: u32) -> io::Result<()> {
    let name = cname_of(name)?;
    // SAFETY: the name is a NUL-terminated string that outlives the call.
    cvt(unsafe { mkdirat(dir.as_raw_fd(), name.as_ptr(), mode) }).map(drop)
}

/// Creates the empty file `name` inside the directory `dir`. Fails if the name exists.
pub fn make_file_at(dir: BorrowedFd, name: &OsStr) -> io::Result<()> {
    const O_WRONLY: c_int = 0o1;
    const O_CREAT: c_int = 0o100;
    const O_EXCL: c_int = 0o200;
    let name = cname_of(name)?;
    // SAFETY: the name is a NUL-terminated string that outlives the call.
    let fd = cvt(unsafe {
        openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC,
            0o644 as c_uint,
        )
    })?;
    // SAFETY: the kernel just returned this descriptor and nothing else owns it.
    drop(unsafe { OwnedFd::from_raw_fd(fd) });
    Ok(())
}

/// Creates the symbolic link `name` inside the directory `dir`.
pub fn make_symlink_at(points_to: &Path, dir: BorrowedFd, name: &OsStr) -> io::Result<()> {
    let points_to = cstr(points_to)?;
    let name = cname_of(name)?;
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    cvt(unsafe { symlinkat(points_to.as_ptr(), dir.as_raw_fd(), name.as_ptr()) }).map(drop)
}

/// Makes a copy of the mount at `source` that is not attached anywhere yet. With `recursive`
/// the copy includes every mount below it. This is what a bind mount is made of.
pub fn clone_mount(source: BorrowedFd, recursive: bool) -> io::Result<OwnedFd> {
    const OPEN_TREE_CLONE: c_uint = 1;
    let flags = AT_EMPTY_PATH
        | OPEN_TREE_CLONE
        | O_CLOEXEC as c_uint
        | if recursive { AT_RECURSIVE } else { 0 };
    // SAFETY: the path is a NUL-terminated string.
    let fd = cvt_long(unsafe { syscall(SYS_OPEN_TREE, source.as_raw_fd(), EMPTY, flags) })?;
    // SAFETY: the kernel just returned this descriptor and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// Attaches `mount` at `target`. `mount` is either a copy from [`clone_mount`] or the root of
/// a mount that is attached somewhere else, which moves.
///
/// Both ends are descriptors, so no path is walked and nothing can be swapped under the call.
pub fn attach_mount(mount: BorrowedFd, target: BorrowedFd) -> io::Result<()> {
    const MOVE_MOUNT_F_EMPTY_PATH: c_uint = 0x4;
    const MOVE_MOUNT_T_EMPTY_PATH: c_uint = 0x40;
    // SAFETY: both paths are NUL-terminated strings.
    cvt_long(unsafe {
        syscall(
            SYS_MOVE_MOUNT,
            mount.as_raw_fd(),
            EMPTY,
            target.as_raw_fd(),
            EMPTY,
            MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH,
        )
    })
    .map(drop)
}

// ───────────────────────────── files ─────────────────────────────

/// Creates the character device 0:0 that overlayfs reads as "this name is deleted".
/// The kernel lets unprivileged users create this one device. pirca itself never makes one:
/// the kernel does, in the layer of a step that deletes a file. The tests build layers by hand.
#[cfg(test)]
pub fn make_whiteout(path: &Path) -> io::Result<()> {
    const S_IFCHR: c_uint = 0o020000;
    let path = cstr(path)?;
    // SAFETY: the pointer is a NUL-terminated string that outlives the call.
    cvt(unsafe { mknod(path.as_ptr(), S_IFCHR, 0) }).map(drop)
}

/// Creates a named pipe.
pub fn make_pipe(path: &Path, mode: u32) -> io::Result<()> {
    const S_IFIFO: c_uint = 0o010000;
    let path = cstr(path)?;
    // SAFETY: the pointer is a NUL-terminated string that outlives the call.
    cvt(unsafe { mknod(path.as_ptr(), S_IFIFO | mode, 0) }).map(drop)
}

/// Asks the kernel to write everything it holds for the file system `file` is on to disk, and
/// waits until it has.
pub fn sync_filesystem(file: &File) -> io::Result<()> {
    // SAFETY: the descriptor is open for the duration of the call.
    cvt(unsafe { syncfs(file.as_raw_fd()) }).map(drop)
}

/// Reads an extended attribute without following a final symlink. `None` when it is not set.
pub fn get_xattr(path: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
    let path = cstr(path)?;
    let name = cname(name)?;
    let mut value = vec![0u8; 256];
    // SAFETY: the buffer pointer and length describe a live, writable vector.
    let n = unsafe {
        lgetxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_mut_ptr() as *mut c_void,
            value.len(),
        )
    };
    if n < 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(ENODATA) | Some(ENOTSUP) => Ok(None),
            _ => Err(error),
        };
    }
    value.truncate(n as usize);
    Ok(Some(value))
}

pub fn set_xattr(path: &Path, name: &str, value: &[u8]) -> io::Result<()> {
    let path = cstr(path)?;
    let name = cname(name)?;
    // SAFETY: the value pointer and length describe a live slice.
    cvt(unsafe {
        lsetxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_ptr() as *const c_void,
            value.len(),
            0,
        )
    })
    .map(drop)
}

pub fn remove_xattr(path: &Path, name: &str) -> io::Result<()> {
    let path = cstr(path)?;
    let name = cname(name)?;
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    cvt(unsafe { lremovexattr(path.as_ptr(), name.as_ptr()) }).map(drop)
}

/// Lists the names of the extended attributes on `path`, without following a final symlink.
pub fn list_xattrs(path: &Path) -> io::Result<Vec<String>> {
    let path = cstr(path)?;
    let mut list = vec![0u8; 1024];
    loop {
        // SAFETY: the buffer pointer and length describe a live, writable vector.
        let n = unsafe { llistxattr(path.as_ptr(), list.as_mut_ptr() as *mut c_char, list.len()) };
        if n >= 0 {
            list.truncate(n as usize);
            break;
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(ENOTSUP) => return Ok(Vec::new()),
            Some(34) => list.resize(list.len() * 4, 0), // ERANGE: the list did not fit.
            _ => return Err(error),
        }
    }
    Ok(list
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect())
}

#[repr(C)]
struct Timespec {
    sec: i64,
    nsec: i64,
}

/// Sets the modification time of `path` itself, not of what a symlink points to.
pub fn set_mtime(path: &Path, sec: i64, nsec: i64) -> io::Result<()> {
    const AT_FDCWD: c_int = -100;
    const AT_SYMLINK_NOFOLLOW: c_int = 0x100;
    const UTIME_OMIT: i64 = (1 << 30) - 2;
    let path = cstr(path)?;
    let times = [
        Timespec {
            sec: 0,
            nsec: UTIME_OMIT,
        },
        Timespec { sec, nsec },
    ];
    // SAFETY: the path is NUL terminated and `times` is the two-element array the call expects.
    cvt(unsafe { utimensat(AT_FDCWD, path.as_ptr(), times.as_ptr(), AT_SYMLINK_NOFOLLOW) })
        .map(drop)
}

/// The clock the kernel stamps files with, in microseconds since the epoch.
///
/// It moves once per timer tick, every 1 to 10 milliseconds, and runs up to a tick behind the
/// precise clock. A file changed after a reading is stamped with that reading or a later one.
pub fn file_clock_us() -> u64 {
    const CLOCK_REALTIME_COARSE: c_int = 5;
    let mut time = Timespec { sec: 0, nsec: 0 };
    // SAFETY: `time` is a valid place for the one timespec the call writes.
    let read = unsafe { clock_gettime(CLOCK_REALTIME_COARSE, &mut time) };
    // The call fails only for a clock the kernel does not have, and this one is from Linux 2.6.32.
    assert_eq!(read, 0, "the kernel has no coarse clock");
    time.sec.max(0) as u64 * 1_000_000 + time.nsec.max(0) as u64 / 1000
}

// ───────────────────────────── terminal and network ─────────────────────────────

/// Terminal settings, in the layout glibc and musl share.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Termios {
    iflag: u32,
    oflag: u32,
    cflag: u32,
    lflag: u32,
    line: u8,
    cc: [u8; 32],
    ispeed: u32,
    ospeed: u32,
}

impl Termios {
    pub fn read(fd: BorrowedFd) -> io::Result<Termios> {
        let mut termios = Termios {
            iflag: 0,
            oflag: 0,
            cflag: 0,
            lflag: 0,
            line: 0,
            cc: [0; 32],
            ispeed: 0,
            ospeed: 0,
        };
        // SAFETY: the pointer refers to a live value of the layout libc expects.
        cvt(unsafe { tcgetattr(fd.as_raw_fd(), &mut termios) })?;
        Ok(termios)
    }

    /// Applies these settings once pending output has been written.
    pub fn apply(&self, fd: BorrowedFd) -> io::Result<()> {
        const TCSADRAIN: c_int = 1;
        // SAFETY: the pointer refers to a live value of the layout libc expects.
        cvt(unsafe { tcsetattr(fd.as_raw_fd(), TCSADRAIN, self) }).map(drop)
    }

    /// The settings a line editor needs: no echo, no line buffering, no signal keys, and bytes
    /// delivered one at a time. Output processing stays on so `\n` still returns the carriage.
    pub fn raw(mut self) -> Termios {
        const BRKINT: u32 = 0o2;
        const ICRNL: u32 = 0o400;
        const INPCK: u32 = 0o20;
        const ISTRIP: u32 = 0o40;
        const IXON: u32 = 0o2000;
        const ECHO: u32 = 0o10;
        const ICANON: u32 = 0o2;
        const IEXTEN: u32 = 0o100000;
        const ISIG: u32 = 0o1;
        const VMIN: usize = 6;
        const VTIME: usize = 5;
        self.iflag &= !(BRKINT | ICRNL | INPCK | ISTRIP | IXON);
        self.lflag &= !(ECHO | ICANON | IEXTEN | ISIG);
        self.cc[VMIN] = 1;
        self.cc[VTIME] = 0;
        self
    }
}

/// The width of the terminal on `fd` in columns, when it is a terminal.
pub fn terminal_width(fd: BorrowedFd) -> Option<usize> {
    const TIOCGWINSZ: c_ulong = 0x5413;
    let mut size = [0u16; 4];
    // SAFETY: the request writes four u16 values into the buffer passed.
    let ret = unsafe { ioctl(fd.as_raw_fd(), TIOCGWINSZ, size.as_mut_ptr()) };
    (ret == 0 && size[1] > 0).then_some(size[1] as usize)
}

/// Brings the loopback interface up. A new network namespace starts with it down.
pub fn loopback_up() -> io::Result<()> {
    const AF_INET: c_int = 2;
    const SOCK_DGRAM: c_int = 2;
    const SOCK_CLOEXEC: c_int = 0o2000000;
    const SIOCGIFFLAGS: c_ulong = 0x8913;
    const SIOCSIFFLAGS: c_ulong = 0x8914;
    const IFF_UP: u16 = 0x1;
    // `struct ifreq`: a 16-byte interface name followed by a 24-byte union. The flags are the
    // first two bytes of the union.
    #[repr(C)]
    struct IfReq {
        name: [u8; 16],
        flags: u16,
        pad: [u8; 22],
    }
    let mut request = IfReq {
        name: [0; 16],
        flags: 0,
        pad: [0; 22],
    };
    request.name[..2].copy_from_slice(b"lo");
    // SAFETY: `socket` returns a new descriptor we then own.
    let sock = unsafe { OwnedFd::from_raw_fd(cvt(socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0))?) };
    // SAFETY: both requests read and write an `ifreq` of the size passed.
    cvt(unsafe { ioctl(sock.as_raw_fd(), SIOCGIFFLAGS, &mut request as *mut IfReq) })?;
    request.flags |= IFF_UP;
    cvt(unsafe { ioctl(sock.as_raw_fd(), SIOCSIFFLAGS, &mut request as *mut IfReq) }).map(drop)
}

// ───────────────────────────── seccomp ─────────────────────────────

/// One instruction of a classic BPF program, in the kernel's layout.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SockFilter {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

/// Installs `program` as this process's system call filter. It applies to every descendant and
/// can never be removed. `set_no_new_privs` must have been called first.
pub fn install_seccomp_filter(program: &[SockFilter]) -> io::Result<()> {
    const SECCOMP_MODE_FILTER: c_ulong = 2;
    let prog = SockFprog {
        len: program.len() as u16,
        filter: program.as_ptr(),
    };
    // SAFETY: `prog` points at a live slice of the kernel's layout, which the kernel copies.
    cvt(unsafe {
        prctl(
            PR_SET_SECCOMP,
            SECCOMP_MODE_FILTER,
            &prog as *const SockFprog,
        )
    })
    .map(drop)
}

// ───────────────────────────── landlock ─────────────────────────────

#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct LandlockPathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// The Landlock version this kernel implements, or `None` when Landlock is off.
pub fn landlock_abi() -> Option<u32> {
    const LANDLOCK_CREATE_RULESET_VERSION: c_uint = 1;
    // SAFETY: with the version flag the call takes a null attribute pointer and a zero size.
    let ret = unsafe {
        syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    (ret > 0).then_some(ret as u32)
}

/// Creates a ruleset that will deny every access named in the three masks unless a rule allows it.
/// The masks must only contain bits that the running kernel knows, see `landlock_abi`.
pub fn landlock_create(handled_fs: u64, handled_net: u64, scoped: u64) -> io::Result<OwnedFd> {
    let attr = LandlockRulesetAttr {
        handled_access_fs: handled_fs,
        handled_access_net: handled_net,
        scoped,
    };
    // Kernels before the network and scope fields existed reject a size they do not know, so
    // pass only as much of the struct as carries information.
    let size = if scoped != 0 {
        24
    } else if handled_net != 0 {
        16
    } else {
        8
    };
    // SAFETY: the pointer refers to a live struct at least `size` bytes long.
    let fd = cvt_long(unsafe {
        syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            &attr as *const LandlockRulesetAttr,
            size as usize,
            0 as c_uint,
        )
    })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// Allows `access` on the directory tree (or file) that `parent` refers to.
pub fn landlock_allow_path(ruleset: BorrowedFd, parent: BorrowedFd, access: u64) -> io::Result<()> {
    const LANDLOCK_RULE_PATH_BENEATH: c_int = 1;
    let attr = LandlockPathBeneathAttr {
        allowed_access: access,
        parent_fd: parent.as_raw_fd(),
    };
    // SAFETY: the pointer refers to a live struct of the kernel's packed layout.
    cvt_long(unsafe {
        syscall(
            SYS_LANDLOCK_ADD_RULE,
            ruleset.as_raw_fd(),
            LANDLOCK_RULE_PATH_BENEATH,
            &attr as *const LandlockPathBeneathAttr,
            0 as c_uint,
        )
    })
    .map(drop)
}

/// Applies the ruleset to this process and every descendant, permanently.
pub fn landlock_restrict(ruleset: BorrowedFd) -> io::Result<()> {
    // SAFETY: the call takes a descriptor and a flags word.
    cvt_long(unsafe { syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset.as_raw_fd(), 0 as c_uint) })
        .map(drop)
}

// ───────────────────────────── what `pirca selftest` tries ─────────────────────────────

/// Makes the system call with this number and every argument zero, and returns what the
/// kernel answered.
///
/// This is for `pirca selftest`, which makes the calls a jail refuses from inside one. Where
/// a call is not refused, zeros make it fail on its arguments or do nothing outside the
/// calling process: each call the jail refuses needs a pointer, a path or a descriptor to
/// act on.
pub fn call_with_zeros(number: u32) -> io::Result<i64> {
    // SAFETY: the arguments are integers. The kernel reads no memory through a null pointer.
    cvt_long(unsafe {
        syscall(
            number as c_long,
            0usize,
            0usize,
            0usize,
            0usize,
            0usize,
            0usize,
        )
    })
}

/// Tries to start a process in a new user namespace with `clone`, the call libc falls back
/// to where `clone3` does not exist. `Ok` means the kernel allowed it.
pub fn clone_into_user_namespace() -> io::Result<()> {
    #[cfg(target_arch = "x86_64")]
    const SYS_CLONE: c_long = 56;
    #[cfg(target_arch = "aarch64")]
    const SYS_CLONE: c_long = 220;
    const SIGCHLD: u64 = 17;
    // SAFETY: with no stack given, the child runs on a copy of this one, as after `fork`.
    // It makes one call that does not return.
    let pid = unsafe {
        syscall(
            SYS_CLONE,
            (CLONE_NEWUSER | SIGCHLD) as usize,
            0usize,
            0usize,
            0usize,
            0usize,
        )
    };
    match pid {
        0 => exit_now(0),
        pid if pid > 0 => {
            // SAFETY: null pointers ask for neither the status nor the resources used.
            unsafe { wait4(pid as c_int, std::ptr::null_mut(), 0, std::ptr::null_mut()) };
            Ok(())
        }
        _ => Err(io::Error::last_os_error()),
    }
}

/// Makes a request of the terminal driver on standard input, with one zero byte as its data.
pub fn terminal_request(request: u32) -> io::Result<()> {
    let byte: c_char = 0;
    // SAFETY: the pointer refers to a live byte. The two requests this is used for read one.
    cvt(unsafe { ioctl(0, request as c_ulong, &byte as *const c_char) }).map(drop)
}

/// Creates a character device node.
pub fn make_char_device(path: &Path, major: u32, minor: u32) -> io::Result<()> {
    const S_IFCHR: c_uint = 0o020000;
    let device = ((major as c_ulong & 0xfff) << 8) | (minor as c_ulong & 0xff);
    let path = cstr(path)?;
    // SAFETY: the pointer is a NUL-terminated string that outlives the call.
    cvt(unsafe { mknod(path.as_ptr(), S_IFCHR | 0o600, device) }).map(drop)
}

/// Asks for the process id through `int 0x80`, the door the kernel keeps for 32-bit
/// programs. A filter that judges calls by their 64-bit numbers has to shut that door,
/// because behind it the same numbers mean other calls. pirca's filter kills the process.
/// This returns what the kernel answered, to a process that is still there.
#[cfg(target_arch = "x86_64")]
pub fn call_through_the_32_bit_door() -> i64 {
    let answer: i64;
    // SAFETY: the instruction enters the kernel with a call number in rax and comes back with
    // the answer there. Number 20 behind this door is getpid, which takes nothing and changes
    // nothing. The registers the kernel may leave changed are named.
    unsafe {
        core::arch::asm!("int 0x80", inlateout("rax") 20i64 => answer, lateout("rcx") _, lateout("r8") _, lateout("r9") _, lateout("r10") _, lateout("r11") _, options(nostack));
    }
    answer
}

// ───────────────────────────── CPU instructions ─────────────────────────────

/// Folds whole 64-byte blocks into a SHA-256 state with the CPU's own SHA instructions.
/// `round_constants` is the table the standard calls K.
///
/// Returns false, having done nothing, when the CPU has no such instructions. The caller then
/// uses portable code, and both must give the same state.
pub fn sha256_blocks(state: &mut [u32; 8], blocks: &[u8], round_constants: &[u32; 64]) -> bool {
    debug_assert!(blocks.len().is_multiple_of(64));
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sha")
        && std::arch::is_x86_feature_detected!("sse4.1")
        && std::arch::is_x86_feature_detected!("ssse3")
    {
        // SAFETY: the CPU features the function is compiled for were just detected.
        unsafe { sha256_blocks_x86(state, blocks, round_constants) };
        return true;
    }
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("sha2") {
        // SAFETY: the CPU feature the function is compiled for was just detected.
        unsafe { sha256_blocks_arm(state, blocks, round_constants) };
        return true;
    }
    false
}

/// Both versions below work on four message words at a time. `w` holds the last sixteen words
/// as four groups, and group `g` replaces the group sixteen words before it, which lives in
/// the same slot.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse2,ssse3,sse4.1")]
unsafe fn sha256_blocks_x86(state: &mut [u32; 8], blocks: &[u8], k: &[u32; 64]) {
    use std::arch::x86_64::*;
    // SAFETY (for the whole body): every load and store goes through a pointer into `state`,
    // `k` or one 64-byte chunk of `blocks`, at an offset that leaves 16 bytes in bounds, and the
    // unaligned variants are used throughout.
    unsafe {
        // The instructions want the state as two registers, (A B E F) and (C D G H).
        let abcd = _mm_shuffle_epi32(_mm_loadu_si128(state.as_ptr() as *const __m128i), 0xB1);
        let efgh = _mm_shuffle_epi32(
            _mm_loadu_si128(state.as_ptr().add(4) as *const __m128i),
            0x1B,
        );
        let mut abef = _mm_alignr_epi8(abcd, efgh, 8);
        let mut cdgh = _mm_blend_epi16(efgh, abcd, 0xF0);
        // Message words are big-endian in the input.
        let swap = _mm_set_epi64x(0x0c0d0e0f08090a0b, 0x0405060700010203);

        for block in blocks.chunks_exact(64) {
            let (abef_before, cdgh_before) = (abef, cdgh);
            let mut w = [_mm_setzero_si128(); 4];
            for (group, slot) in w.iter_mut().enumerate() {
                *slot = _mm_shuffle_epi8(
                    _mm_loadu_si128(block.as_ptr().add(16 * group) as *const __m128i),
                    swap,
                );
            }
            for group in 0..16 {
                let slot = group % 4;
                if group >= 4 {
                    let partial = _mm_sha256msg1_epu32(w[slot], w[(slot + 1) % 4]);
                    let partial = _mm_add_epi32(
                        partial,
                        _mm_alignr_epi8(w[(slot + 3) % 4], w[(slot + 2) % 4], 4),
                    );
                    w[slot] = _mm_sha256msg2_epu32(partial, w[(slot + 3) % 4]);
                }
                let input = _mm_add_epi32(
                    w[slot],
                    _mm_loadu_si128(k.as_ptr().add(4 * group) as *const __m128i),
                );
                // Each call does two rounds and returns the new (A B E F). The old one becomes
                // the new (C D G H), which is why the registers swap roles.
                cdgh = _mm_sha256rnds2_epu32(cdgh, abef, input);
                abef = _mm_sha256rnds2_epu32(abef, cdgh, _mm_shuffle_epi32(input, 0x0E));
            }
            abef = _mm_add_epi32(abef, abef_before);
            cdgh = _mm_add_epi32(cdgh, cdgh_before);
        }

        let feba = _mm_shuffle_epi32(abef, 0x1B);
        let dchg = _mm_shuffle_epi32(cdgh, 0xB1);
        _mm_storeu_si128(
            state.as_mut_ptr() as *mut __m128i,
            _mm_blend_epi16(feba, dchg, 0xF0),
        );
        _mm_storeu_si128(
            state.as_mut_ptr().add(4) as *mut __m128i,
            _mm_alignr_epi8(dchg, feba, 8),
        );
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "sha2")]
unsafe fn sha256_blocks_arm(state: &mut [u32; 8], blocks: &[u8], k: &[u32; 64]) {
    use std::arch::aarch64::*;
    // SAFETY (for the whole body): every load and store goes through a pointer into `state`,
    // `k` or one 64-byte chunk of `blocks`, at an offset that leaves 16 bytes in bounds.
    unsafe {
        let mut abcd = vld1q_u32(state.as_ptr());
        let mut efgh = vld1q_u32(state.as_ptr().add(4));
        for block in blocks.chunks_exact(64) {
            let (abcd_before, efgh_before) = (abcd, efgh);
            let mut w = [vdupq_n_u32(0); 4];
            for (group, slot) in w.iter_mut().enumerate() {
                // Message words are big-endian in the input.
                *slot = vreinterpretq_u32_u8(vrev32q_u8(vld1q_u8(block.as_ptr().add(16 * group))));
            }
            for group in 0..16 {
                let slot = group % 4;
                if group >= 4 {
                    w[slot] = vsha256su1q_u32(
                        vsha256su0q_u32(w[slot], w[(slot + 1) % 4]),
                        w[(slot + 2) % 4],
                        w[(slot + 3) % 4],
                    );
                }
                let input = vaddq_u32(w[slot], vld1q_u32(k.as_ptr().add(4 * group)));
                let abcd_old = abcd;
                abcd = vsha256hq_u32(abcd, efgh, input);
                efgh = vsha256h2q_u32(efgh, abcd_old, input);
            }
            abcd = vaddq_u32(abcd, abcd_before);
            efgh = vaddq_u32(efgh, efgh_before);
        }
        vst1q_u32(state.as_mut_ptr(), abcd);
        vst1q_u32(state.as_mut_ptr().add(4), efgh);
    }
}

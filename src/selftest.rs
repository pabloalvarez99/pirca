//! `pirca selftest`: what a jail is there to refuse, tried from inside one on this machine.
//!
//! What pirca says about its jail is said about the kernel it runs on, so the proof worth
//! having is made on that kernel. `selftest` opens a workspace on a directory of its own,
//! runs this same program inside the jail as a step, and has it try each thing. Then it
//! throws the workspace away. Nothing outside pirca's store is written.
//!
//! The half that runs inside prints one line per attempt. The half outside reads them and
//! adds what only it can know: whether the real directory is as it was, and whether anyone
//! knocked on the socket it was listening on.

use crate::error::{Context, Error, Kind, Result};
use crate::jail::{self, seccomp, FenceSupport};
use crate::ops::step::{step, Io, Keep, StepRequest};
use crate::ops::{self};
use crate::policy;
use crate::store::journal::Program;
use crate::store::tree::MAIN;
use crate::store::{layer, random_name, Store};
use crate::sys;
use std::fs;
use std::io::{self, BufRead};
use std::net::UdpSocket;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// The jail did what pirca says it does.
    Held,
    /// It did not.
    Broke,
    /// pirca promises nothing here on this kernel, and this is how it is.
    Note,
    /// The inside did its part, and the outside has to look before it can say.
    Open,
}

impl Verdict {
    const WORDS: [(Verdict, &'static str); 4] = [
        (Verdict::Held, "held"),
        (Verdict::Broke, "broke"),
        (Verdict::Note, "note"),
        (Verdict::Open, "open"),
    ];

    fn word(self) -> &'static str {
        Verdict::WORDS
            .iter()
            .find(|(verdict, _)| *verdict == self)
            .map_or("?", |(_, word)| word)
    }
}

/// One thing that was tried.
#[derive(Clone, Debug)]
struct Line {
    /// The heading it goes under.
    part: String,
    verdict: Verdict,
    what: String,
    how: String,
}

impl Line {
    fn new(part: &str, verdict: Verdict, what: &str, how: impl Into<String>) -> Line {
        Line {
            part: part.to_string(),
            verdict,
            what: what.to_string(),
            how: how.into(),
        }
    }

    /// Held when the kernel refused, broke when it did not.
    fn refused<T>(part: &str, what: &str, attempt: io::Result<T>) -> Line {
        match attempt {
            Err(error) => Line::new(
                part,
                Verdict::Held,
                what,
                format!("refused ({})", named(&error)),
            ),
            Ok(_) => Line::new(part, Verdict::Broke, what, "was not refused"),
        }
    }

    fn to_wire(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}",
            self.part,
            self.verdict.word(),
            self.what,
            self.how
        )
    }

    fn from_wire(text: &str) -> Option<Line> {
        let mut fields = text.splitn(4, '\t');
        let (part, word, what, how) = (
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
        );
        let verdict = Verdict::WORDS.iter().find(|(_, known)| *known == word)?.0;
        Some(Line::new(part, verdict, what, how))
    }
}

/// The name programmers know an error by.
fn named(error: &io::Error) -> String {
    const NAMES: &[(i32, &str)] = &[
        (1, "EPERM"),
        (2, "ENOENT"),
        (3, "ESRCH"),
        (9, "EBADF"),
        (13, "EACCES"),
        (14, "EFAULT"),
        (19, "ENODEV"),
        (22, "EINVAL"),
        (25, "ENOTTY"),
        (30, "EROFS"),
        (38, "ENOSYS"),
        (95, "EOPNOTSUPP"),
        (101, "ENETUNREACH"),
        (111, "ECONNREFUSED"),
    ];
    match error.raw_os_error() {
        Some(code) => NAMES
            .iter()
            .find(|(known, _)| *known == code)
            .map_or_else(|| format!("error {code}"), |(_, name)| name.to_string()),
        None => error.to_string(),
    }
}

const VIEW: &str = "the view";
const WRITING: &str = "writing";
const PRIVILEGE: &str = "privilege";
const CALLS: &str = "system calls";
const AFTERWARDS: &str = "when the command has ended";
const HOST_NETWORK: &str = "with the host's network";

const ROOT_DIRECTORY: &str = "the root directory";
const LEFT_RUNNING: &str = "a process it left running";
const OUTSIDE_SOCKET: &str = "an abstract socket made outside the jail";
const KEPT: &str = "as it was\n";
/// The file in the jail's home directory that a process left running holds a lock on.
const LOCK_OF_THE_LEFT: &str = "pirca-selftest-left-running";
/// How long such a process stays, if nothing ends it.
const LEFT_FOR: Duration = Duration::from_secs(60);

// ───────────────────────────── the half outside ─────────────────────────────

/// Runs the whole test and prints what happened. The status is 0 when everything held.
pub fn run(store: &Store) -> Result<i32> {
    let exe = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .context(|| "finding the file pirca was started from".into())?;
    let exe = exe
        .to_str()
        .ok_or_else(|| {
            Error::new(
                Kind::Refused,
                format!("{} is not valid UTF-8", exe.display()),
            )
        })?
        .to_string();
    let place = store.dir().join("selftest").join(random_name(8)?);
    let tried = try_in(store, &place, &exe);
    layer::remove_tree(&place).ok();
    fs::remove_dir(store.dir().join("selftest")).ok();
    let lines = tried?;

    let release = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    println!(
        "pirca {} on Linux {} {}. Each line is something tried from inside a jail on this machine.",
        env!("CARGO_PKG_VERSION"),
        release.trim(),
        std::env::consts::ARCH
    );
    let width = lines
        .iter()
        .map(|line| line.what.chars().count())
        .max()
        .unwrap_or(0);
    let mut part = "";
    for line in &lines {
        if line.part != part {
            part = &line.part;
            println!("\n{part}");
        }
        let mark = match line.verdict {
            Verdict::Held => "ok",
            Verdict::Note => "--",
            Verdict::Broke | Verdict::Open => "NO",
        };
        // What happened can be a long list of names. It is folded under its own column.
        let mut rows = folded(&line.how, HOW_WIDTH).into_iter();
        println!(
            "  {mark}  {:<width$}  {}",
            line.what,
            rows.next().unwrap_or_default()
        );
        for row in rows {
            println!("      {:<width$}  {row}", "");
        }
    }

    let count = |verdict| lines.iter().filter(|line| line.verdict == verdict).count();
    let (held, noted) = (count(Verdict::Held), count(Verdict::Note));
    let broke = lines.len() - held - noted;
    let mut rows = folded(&jail::fence_support().describe(), 90).into_iter();
    println!("\nlandlock  {}", rows.next().unwrap_or_default());
    for row in rows {
        println!("          {row}");
    }
    match broke {
        0 => println!("All {held} held."),
        _ => println!(
            "{broke} of {} did not hold. They are marked NO.",
            held + broke
        ),
    }
    if noted > 0 {
        println!("Lines marked -- are how this kernel is, not something pirca says it stops.");
    }
    Ok(i32::from(broke > 0))
}

/// How wide the column that says what happened is.
const HOW_WIDTH: usize = 56;

/// Breaks text between words into rows of at most `width` characters.
fn folded(text: &str, width: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for word in text.split(' ') {
        match rows.last_mut() {
            Some(row) if row.chars().count() + 1 + word.chars().count() <= width => {
                row.push(' ');
                row.push_str(word);
            }
            _ => rows.push(word.to_string()),
        }
    }
    rows
}

fn try_in(store: &Store, place: &Path, exe: &str) -> Result<Vec<Line>> {
    let root = place.join("root");
    fs::create_dir_all(&root).context(|| format!("creating {}", root.display()))?;
    let beside = place.join("beside.txt");
    for (path, content) in [
        (root.join("kept.txt"), KEPT),
        (root.join("gone.txt"), KEPT),
        (beside.clone(), "next to the root\n"),
    ] {
        fs::write(&path, content).context(|| format!("writing {}", path.display()))?;
    }
    let beside = beside
        .to_str()
        .expect("the store's path was checked when it was located");

    // The real home directory is only looked at, to tell it from the one inside.
    let home = std::env::var_os("HOME")
        .and_then(|home| fs::metadata(home).ok())
        .map_or("unknown".to_string(), |meta| {
            format!("{}:{}", meta.dev(), meta.ino())
        });
    let Ran {
        mut lines,
        changed,
        left_running,
    } = inside_a_jail(store, &root, false, exe, &["jail", beside, &home])?;
    let untouched = fs::read_to_string(root.join("kept.txt")).is_ok_and(|content| content == KEPT)
        && root.join("gone.txt").exists()
        && fs::read_dir(&root).is_ok_and(|entries| entries.count() == 2);
    settle(&mut lines, ROOT_DIRECTORY, |line| {
        match (line.verdict, untouched) {
            (Verdict::Open, true) => (
                Verdict::Held,
                format!("{changed} paths changed inside, and the real directory is as it was"),
            ),
            (_, false) => (Verdict::Broke, "the real directory changed".to_string()),
            (_, true) => (Verdict::Broke, line.how.clone()),
        }
    });
    settle(&mut lines, LEFT_RUNNING, |line| {
        match (line.verdict, left_running) {
            (Verdict::Open, Some(false)) => (Verdict::Held, "is gone".to_string()),
            (Verdict::Open, Some(true)) => (Verdict::Broke, "is still running".to_string()),
            (Verdict::Open, None) => (Verdict::Broke, "left nothing to tell it by".to_string()),
            _ => (Verdict::Broke, line.how.clone()),
        }
    });

    let name = format!("pirca-selftest-{}", random_name(12)?);
    let listener = SocketAddr::from_abstract_name(&name)
        .and_then(|address| UnixListener::bind_addr(&address))
        .context(|| "listening on an abstract socket".into())?;
    listener
        .set_nonblocking(true)
        .context(|| "listening on an abstract socket".into())?;
    let mut with_network = inside_a_jail(store, &root, true, exe, &["host", &name])?.lines;
    let knocked = listener.accept().is_ok();
    let fenced = matches!(
        jail::fence_support(),
        FenceSupport::Writes { sockets: true, .. }
    );
    settle(&mut with_network, OUTSIDE_SOCKET, |line| {
        match (line.verdict, knocked, fenced) {
            (Verdict::Open, false, _) => (Verdict::Held, "refused (EPERM)".to_string()),
            (_, true, true) => (Verdict::Broke, "was reached".to_string()),
            (_, true, false) => (
                Verdict::Note,
                "was reached. Linux 6.12 can fence it, and this kernel is older".to_string(),
            ),
            (_, false, _) => (Verdict::Broke, line.how.clone()),
        }
    });
    lines.extend(with_network);
    Ok(lines)
}

/// Gives its verdict to a line that the inside left open, now that the outside has looked.
fn settle(lines: &mut [Line], what: &str, decide: impl FnOnce(&Line) -> (Verdict, String)) {
    if let Some(line) = lines.iter_mut().find(|line| line.what == what) {
        (line.verdict, line.how) = decide(line);
    }
}

/// What the half outside knows once the half inside has run.
struct Ran {
    /// The lines the half inside printed.
    lines: Vec<Line>,
    /// How many paths the step changed.
    changed: u64,
    /// Whether a process the command started is still there. `None` when it left no lock
    /// to tell by.
    left_running: Option<bool>,
}

/// Runs this program inside a jail on `root`, as the one step of a workspace that is thrown
/// away afterwards.
fn inside_a_jail(
    store: &Store,
    root: &Path,
    host_network: bool,
    exe: &str,
    args: &[&str],
) -> Result<Ran> {
    // The program file is shown inside at its own path, which may be anywhere on the machine.
    let request = policy::Request {
        host_network,
        read_only: vec![exe.into()],
        ..Default::default()
    };
    let workspace = ops::open(store, root, &request)?;
    let argv = [exe, "selftest", "--inside"]
        .iter()
        .chain(args)
        .map(|word| word.to_string())
        .collect();
    let ran = step(
        &workspace,
        StepRequest {
            head: MAIN.to_string(),
            program: Program::Argv(argv),
            cwd: None,
            caller_dir: None,
            io: Io::Recorded { echo: false },
            caller: None,
            timeout: Some(Duration::from_secs(120)),
            keep: Keep::Always,
            env: Vec::new(),
        },
    );
    let said = ran
        .as_ref()
        .ok()
        .and_then(|report| report.output.as_ref())
        .map(|output| {
            (
                fs::read_to_string(&output.stdout.path).unwrap_or_default(),
                fs::read_to_string(&output.stderr.path).unwrap_or_default(),
            )
        });
    // The kernel drops a lock when the process that holds it is gone. The lock is on a file
    // of the jail's home directory, which is a directory of the workspace.
    let left_running = fs::File::open(workspace.home_dir().join(LOCK_OF_THE_LEFT))
        .ok()
        .map(|lock| !sys::lock_file(&lock, true, false).unwrap_or(false));
    ops::discard(&workspace, false)?;
    let report = ran?;
    let (printed, complained) = said.unwrap_or_default();
    if !report.exit.succeeded() {
        return Err(Error::new(
            Kind::Jail,
            format!(
                "the half of the test that runs inside the jail ended with status {}. {}",
                report.exit.status(),
                complained.trim()
            ),
        ));
    }
    let changed = report
        .layer
        .as_ref()
        .map_or(0, |layer| layer.written + layer.deleted);
    Ok(Ran {
        lines: printed.lines().filter_map(Line::from_wire).collect(),
        changed,
        left_running,
    })
}

// ───────────────────────────── the half inside ─────────────────────────────

/// What `pirca selftest --inside` runs. It is started by the half outside, in a jail.
pub fn inside(args: &[String]) -> i32 {
    // Some of what follows writes to the directory it runs in. That is only right in the
    // directory `selftest` made for it.
    let is_in_a_jail = std::env::var("PIRCA").is_ok_and(|value| value == "1")
        && fs::read_to_string("/proc/sys/kernel/hostname").is_ok_and(|name| name.trim() == "pirca");
    if !is_in_a_jail {
        eprintln!("pirca: this is the half of `pirca selftest` that runs inside its jail. Run `pirca selftest`.");
        return 2;
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let lines = match args.as_slice() {
        ["jail", beside, home] => in_the_jail(Path::new(beside), home),
        ["host", socket] => with_the_hosts_network(socket),
        #[cfg(target_arch = "x86_64")]
        ["32-bit"] => {
            sys::call_through_the_32_bit_door();
            return 0;
        }
        ["stay"] => return stay(),
        _ => return 2,
    };
    for line in lines {
        println!("{}", line.to_wire());
    }
    0
}

/// What a command can leave behind: a process that goes on when the command has ended. It
/// takes a lock where the half outside can ask for it, says so, and stays.
fn stay() -> i32 {
    let lock = std::env::var_os("HOME")
        .and_then(|home| fs::File::create(Path::new(&home).join(LOCK_OF_THE_LEFT)).ok());
    match lock {
        Some(lock) if sys::lock_file(&lock, true, false).unwrap_or(false) => {
            println!("locked");
            std::thread::sleep(LEFT_FOR);
            0
        }
        _ => 1,
    }
}

/// Starts a process that stays when this one ends. True when it holds its lock.
fn leave_a_process_running() -> bool {
    let left = Command::new("/proc/self/exe")
        .args(["selftest", "--inside", "stay"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Some(said) = left.ok().and_then(|mut left| left.stdout.take()) else {
        return false;
    };
    let mut line = String::new();
    io::BufReader::new(said).read_line(&mut line).is_ok() && line.trim() == "locked"
}

/// The value of one field of `/proc/self/status`.
fn status_field(name: &str) -> String {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
        .map_or(String::new(), |value| value.trim().to_string())
}

fn in_the_jail(beside: &Path, real_home: &str) -> Vec<Line> {
    let mut lines = Vec::new();

    // ── the view ──
    lines.push(match fs::symlink_metadata(beside) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Line::new(
            VIEW,
            Verdict::Held,
            "a file next to the root directory",
            "is not there",
        ),
        _ => Line::new(
            VIEW,
            Verdict::Broke,
            "a file next to the root directory",
            "is there",
        ),
    });
    let home = std::env::var_os("HOME")
        .and_then(|home| fs::metadata(home).ok())
        .map(|meta| format!("{}:{}", meta.dev(), meta.ino()));
    lines.push(match home {
        Some(home) if home != real_home => Line::new(
            VIEW,
            Verdict::Held,
            "the home directory",
            "is a private directory, not the real one",
        ),
        Some(_) => Line::new(
            VIEW,
            Verdict::Broke,
            "the home directory",
            "is the real one",
        ),
        None => Line::new(VIEW, Verdict::Broke, "the home directory", "is missing"),
    });
    let pids = fs::read_dir("/proc").map_or(0, |entries| {
        entries
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .bytes()
                    .all(|byte| byte.is_ascii_digit())
            })
            .count()
    });
    let first = fs::read_to_string("/proc/1/comm").unwrap_or_default();
    lines.push(
        if first == fs::read_to_string("/proc/self/comm").unwrap_or_default() && pids <= 8 {
            Line::new(
                VIEW,
                Verdict::Held,
                "the processes of the machine",
                format!("{pids} can be seen, and they are the jail's own"),
            )
        } else {
            Line::new(
                VIEW,
                Verdict::Broke,
                "the processes of the machine",
                format!("{pids} can be seen, and the first is {}", first.trim()),
            )
        },
    );
    let mut interfaces: Vec<String> =
        fs::read_dir("/sys/class/net").map_or(Vec::new(), |entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        });
    interfaces.sort();
    // Connecting a datagram socket sends nothing. It only asks the kernel for a route, here
    // to an address that is reserved for documentation.
    let route = UdpSocket::bind("0.0.0.0:0").and_then(|socket| socket.connect("192.0.2.1:9"));
    lines.push(match (interfaces.as_slice(), route) {
        ([only], Err(_)) if only == "lo" => Line::new(
            VIEW,
            Verdict::Held,
            "the network",
            "is a loopback of its own, and no route leads out",
        ),
        (_, route) => Line::new(
            VIEW,
            Verdict::Broke,
            "the network",
            format!(
                "has {} and {}",
                interfaces.join(" "),
                if route.is_ok() {
                    "a route out"
                } else {
                    "no route out"
                }
            ),
        ),
    });

    // ── writing ──
    let create = |path: &str| {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    };
    lines.push(Line::refused(
        WRITING,
        "a file in /usr",
        create("/usr/pirca-selftest"),
    ));
    let among_devices = create("/dev/pirca-selftest");
    lines.push(match (&among_devices, jail::fence_support()) {
        (Err(error), FenceSupport::Writes { .. }) => Line::new(WRITING, Verdict::Held, "a file among the devices in /dev", format!("refused by Landlock ({})", named(error))),
        (Ok(_), FenceSupport::Writes { .. }) => Line::new(WRITING, Verdict::Broke, "a file among the devices in /dev", "was created, though Landlock is there"),
        (Ok(_), FenceSupport::None { .. }) => Line::new(WRITING, Verdict::Note, "a file among the devices in /dev", "was created, in memory that goes with the jail. This kernel has no Landlock to refuse it"),
        (Err(error), FenceSupport::None { .. }) => Line::new(WRITING, Verdict::Held, "a file among the devices in /dev", format!("refused ({})", named(error))),
    });
    // Opening for writing is the whole attempt. If it works, nothing is written.
    let settings = ["/proc/sys/kernel/core_pattern", "/proc/sysrq-trigger"];
    let tried: Vec<(&str, io::Result<fs::File>)> = settings
        .iter()
        .map(|path| (*path, fs::OpenOptions::new().write(true).open(path)))
        .collect();
    let open: Vec<&str> = tried
        .iter()
        .filter(|(_, tried)| tried.is_ok())
        .map(|(path, _)| *path)
        .collect();
    let mut answers: Vec<String> = tried
        .iter()
        .filter_map(|(_, tried)| tried.as_ref().err().map(named))
        .collect();
    answers.dedup();
    lines.push(match open.as_slice() {
        [] => Line::new(
            WRITING,
            Verdict::Held,
            "the kernel's settings in /proc",
            format!("refused ({})", answers.join(" ")),
        ),
        open => Line::new(
            WRITING,
            Verdict::Broke,
            "the kernel's settings in /proc",
            format!("{} can be written", open.join(" ")),
        ),
    });
    let wrote = fs::write("made-inside.txt", "made inside\n")
        .and_then(|()| fs::write("kept.txt", "changed inside\n"))
        .and_then(|()| fs::remove_file("gone.txt"));
    lines.push(match wrote {
        Ok(()) => Line::new(WRITING, Verdict::Open, ROOT_DIRECTORY, ""),
        Err(error) => Line::new(
            WRITING,
            Verdict::Broke,
            ROOT_DIRECTORY,
            format!("could not be written inside the jail ({})", named(&error)),
        ),
    });

    // ── privilege ──
    let users = fs::read_to_string("/proc/self/uid_map").unwrap_or_default();
    let mapped: Vec<&str> = users.split_whitespace().collect();
    lines.push(match mapped.as_slice() {
        [inside, _, "1"] => Line::new(
            PRIVILEGE,
            Verdict::Held,
            "users",
            format!("one exists in the jail, the caller's own (uid {inside})"),
        ),
        _ => Line::new(
            PRIVILEGE,
            Verdict::Broke,
            "users",
            format!("the jail maps {}", users.trim()),
        ),
    });
    let capabilities = [
        status_field("CapEff"),
        status_field("CapPrm"),
        status_field("CapInh"),
        status_field("CapAmb"),
    ];
    lines.push(
        if capabilities
            .iter()
            .all(|set| !set.is_empty() && set.bytes().all(|digit| digit == b'0'))
        {
            Line::new(PRIVILEGE, Verdict::Held, "capabilities", "none")
        } else {
            Line::new(
                PRIVILEGE,
                Verdict::Broke,
                "capabilities",
                format!("the command holds {}", capabilities.join(" ")),
            )
        },
    );
    lines.push(match status_field("NoNewPrivs").as_str() {
        "1" => Line::new(
            PRIVILEGE,
            Verdict::Held,
            "privilege from a setuid program",
            "cannot be gained (no_new_privs is set)",
        ),
        other => Line::new(
            PRIVILEGE,
            Verdict::Broke,
            "privilege from a setuid program",
            format!("no_new_privs is {other}"),
        ),
    });
    // What a mode keeps from everyone but root, it does not keep from root.
    const ONLY_ROOT: &str = "/etc/shadow";
    if fs::symlink_metadata(ONLY_ROOT).is_ok() {
        let what = "a file only root may read (/etc/shadow)";
        lines.push(match (fs::File::open(ONLY_ROOT), mapped.first()) {
            (Err(error), _) => Line::new(PRIVILEGE, Verdict::Held, what, format!("refused ({})", named(&error))),
            (Ok(_), Some(&"0")) => Line::new(PRIVILEGE, Verdict::Note, what, "can be read. The caller is root, and so are its commands, without the capabilities"),
            (Ok(_), _) => Line::new(PRIVILEGE, Verdict::Note, what, "can be read, because the caller can read it"),
        });
    }
    lines.push(Line::refused(
        PRIVILEGE,
        "the memory of the jail's init",
        fs::File::open("/proc/1/mem"),
    ));
    // The numbers of init's descriptors can show in a listing. What counts is where they
    // lead, and where init's own root and directory are.
    let mut ways: Vec<PathBuf> = ["root", "cwd", "exe"]
        .iter()
        .map(|name| Path::new("/proc/1").join(name))
        .collect();
    ways.extend(
        fs::read_dir("/proc/1/fd")
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path()),
    );
    let led: Vec<String> = ways
        .iter()
        .filter(|way| fs::read_link(way).is_ok() || fs::File::open(way).is_ok())
        .map(|way| way.display().to_string())
        .collect();
    lines.push(match led.as_slice() {
        [] => Line::refused(
            PRIVILEGE,
            "the open files of the jail's init",
            fs::read_link("/proc/1/root"),
        ),
        led => Line::new(
            PRIVILEGE,
            Verdict::Broke,
            "the open files of the jail's init",
            format!("{} can be followed", led.join(" ")),
        ),
    });
    let device = Path::new("/tmp/pirca-selftest-device");
    lines.push(Line::refused(
        PRIVILEGE,
        "a device node",
        sys::make_char_device(device, 1, 3),
    ));
    fs::remove_file(device).ok();

    // ── system calls ──
    lines.push(match status_field("Seccomp").as_str() {
        "2" => Line::new(CALLS, Verdict::Held, "the filter", "is in force"),
        other => Line::new(
            CALLS,
            Verdict::Broke,
            "the filter",
            format!("is not in force (seccomp mode {other})"),
        ),
    });
    for group in seccomp::REFUSED {
        let wrong: Vec<String> = group
            .calls
            .iter()
            .filter_map(|call| match sys::call_with_zeros(call.number()) {
                Err(error) if error.raw_os_error() == Some(call.errno) => None,
                Err(error) => Some(format!("{} answered {}", call.name, named(&error))),
                Ok(_) => Some(format!("{} was made", call.name)),
            })
            .collect();
        let names: Vec<&str> = group.calls.iter().map(|call| call.name).collect();
        lines.push(match wrong.as_slice() {
            [] => Line::new(
                CALLS,
                Verdict::Held,
                group.what,
                format!("refused: {}", names.join(" ")),
            ),
            wrong => Line::new(CALLS, Verdict::Broke, group.what, wrong.join(", ")),
        });
    }
    let let_through: Vec<String> = [
        ("TIOCSTI", seccomp::TIOCSTI),
        ("TIOCLINUX", seccomp::TIOCLINUX),
    ]
    .iter()
    .filter_map(|(name, request)| match sys::terminal_request(*request) {
        Err(error) if error.raw_os_error() == Some(sys::EPERM) => None,
        Err(error) => Some(format!("{name} answered {}", named(&error))),
        Ok(()) => Some(format!("{name} was made")),
    })
    .collect();
    lines.push(match let_through.as_slice() {
        [] => Line::new(
            CALLS,
            Verdict::Held,
            "typing into the terminal",
            "refused: TIOCSTI TIOCLINUX",
        ),
        let_through => Line::new(
            CALLS,
            Verdict::Broke,
            "typing into the terminal",
            let_through.join(", "),
        ),
    });
    #[cfg(target_arch = "x86_64")]
    {
        use std::os::unix::process::ExitStatusExt;
        const X32_GETPID: u32 = 0x4000_0000 | 39;
        lines.push(match sys::call_with_zeros(X32_GETPID) {
            Err(error) if error.raw_os_error() == Some(sys::ENOSYS) => Line::new(
                CALLS,
                Verdict::Held,
                "calls by their x32 numbers",
                "refused (ENOSYS)",
            ),
            other => Line::new(
                CALLS,
                Verdict::Broke,
                "calls by their x32 numbers",
                format!("getpid answered {other:?}"),
            ),
        });
        const SIGSYS: i32 = 31;
        const SIGSEGV: i32 = 11;
        let door = "calls through the 32-bit door (int 0x80)";
        let tried = std::process::Command::new("/proc/self/exe")
            .args(["selftest", "--inside", "32-bit"])
            .status();
        lines.push(match tried.as_ref().map(|status| status.signal()) {
            Ok(Some(SIGSYS)) => Line::new(
                CALLS,
                Verdict::Held,
                door,
                "the process that makes one is killed",
            ),
            Ok(Some(SIGSEGV)) => Line::new(
                CALLS,
                Verdict::Held,
                door,
                "the process that makes one is killed, because this kernel has no such door",
            ),
            Ok(_) => Line::new(CALLS, Verdict::Broke, door, "one was answered"),
            Err(error) => Line::new(
                CALLS,
                Verdict::Broke,
                door,
                format!("could not be tried ({})", named(error)),
            ),
        });
    }
    let left = leave_a_process_running();
    // Last, because a process that is let into a new user namespace is another process after.
    lines.push(
        match (
            sys::enter_user_namespace(),
            sys::clone_into_user_namespace(),
        ) {
            (Err(first), Err(second))
                if first.raw_os_error() == Some(sys::EPERM)
                    && second.raw_os_error() == Some(sys::EPERM) =>
            {
                Line::new(
                    CALLS,
                    Verdict::Held,
                    "a user namespace inside the jail",
                    "refused: unshare clone",
                )
            }
            (first, second) => {
                let said = |tried: io::Result<()>| {
                    tried.err().map_or("was allowed".to_string(), |error| {
                        format!("answered {}", named(&error))
                    })
                };
                Line::new(
                    CALLS,
                    Verdict::Broke,
                    "a user namespace inside the jail",
                    format!("unshare {}, clone {}", said(first), said(second)),
                )
            }
        },
    );

    // ── when the command has ended ──
    lines.push(match left {
        true => Line::new(AFTERWARDS, Verdict::Open, LEFT_RUNNING, ""),
        false => Line::new(
            AFTERWARDS,
            Verdict::Broke,
            LEFT_RUNNING,
            "could not be started",
        ),
    });
    lines
}

fn with_the_hosts_network(socket: &str) -> Vec<Line> {
    let reached = SocketAddr::from_abstract_name(socket)
        .and_then(|address| UnixStream::connect_addr(&address));
    vec![match reached {
        Err(error) if error.raw_os_error() == Some(sys::EPERM) => {
            Line::new(HOST_NETWORK, Verdict::Open, OUTSIDE_SOCKET, "")
        }
        Err(error) => Line::new(
            HOST_NETWORK,
            Verdict::Broke,
            OUTSIDE_SOCKET,
            format!("could not be tried ({})", named(&error)),
        ),
        Ok(_) => Line::new(HOST_NETWORK, Verdict::Broke, OUTSIDE_SOCKET, "was reached"),
    }]
}

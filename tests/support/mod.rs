//! What every integration test needs: a real directory, a private store, and the built binary.

#![allow(dead_code)]

pub mod pty;
pub mod vt;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

/// The signals the tests send. Linux gives them these numbers on every architecture.
#[derive(Clone, Copy, Debug)]
pub enum Signal {
    Int = 2,
    Kill = 9,
    Term = 15,
}

extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
}

/// Sends a signal to one process.
pub fn signal(pid: u32, signal: Signal) {
    send(pid as i32, signal);
}

/// Sends a signal to every process of a group at once, as a terminal does on Ctrl-C.
pub fn signal_group(group: u32, signal: Signal) {
    send(-(group as i32), signal);
}

// The tests ask the kernel and not the `kill` program. The one in procps-ng 4.0.4, which
// Ubuntu 24.04 has, takes only the first digit of a negative pid, so a signal meant for a
// process group never reached it.
fn send(target: i32, signal: Signal) {
    // SAFETY: `kill` takes two integers and reads no memory of this process.
    let sent = unsafe { kill(target, signal as i32) };
    assert_eq!(
        sent,
        0,
        "sending {signal:?} to {target}: {}",
        std::io::Error::last_os_error()
    );
}

/// A directory to run pirca on, with its own store and its own home directory, removed when
/// the test ends. Nothing a test does can reach the developer's real home or real store.
pub struct Sandbox {
    dir: PathBuf,
    /// The directory the workspace covers.
    pub root: PathBuf,
    pub store: PathBuf,
    /// What pirca is told the home directory is. It holds one file, `secret.txt`.
    pub home: PathBuf,
    /// Variables that every `pirca` of this sandbox runs with.
    pub env: Vec<(&'static str, String)>,
}

impl Sandbox {
    pub fn new(label: &str) -> Sandbox {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        for part in ["root", "store", "home"] {
            fs::create_dir_all(dir.join(part)).unwrap();
        }
        let dir = dir.canonicalize().unwrap();
        fs::write(dir.join("home/secret.txt"), "a secret of the host\n").unwrap();
        Sandbox {
            root: dir.join("root"),
            store: dir.join("store"),
            home: dir.join("home"),
            dir,
            env: Vec::new(),
        }
    }

    /// A path next to the root, for copies and patches.
    pub fn beside(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub fn write(&self, path: &str, content: &str) {
        let full = self.root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }

    pub fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root.join(path)).unwrap()
    }

    /// `pirca` with these arguments, set to run in the root with this sandbox's store and home.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_pirca"));
        command
            .args(args)
            .current_dir(&self.root)
            .env("PIRCA_STORE", &self.store)
            .env("HOME", &self.home);
        for unset in [
            "PIRCA_CRASH_AT",
            "PIRCA_TERM_AT",
            "PIRCA_SQUASH",
            "PIRCA_FAULT",
        ] {
            command.env_remove(unset);
        }
        command.envs(self.env.iter().map(|(name, value)| (name, value)));
        command
    }

    /// Runs `pirca` and makes it die at a crash point. See `src/crash.rs`.
    pub fn crash(&self, args: &[&str], point: &str) -> Output {
        let output = self
            .command(args)
            .env("PIRCA_CRASH_AT", point)
            .output()
            .unwrap();
        assert!(
            text(&output.stderr).contains("stopping at crash point"),
            "pirca {args:?} never reached {point}\n{}{}",
            text(&output.stdout),
            text(&output.stderr)
        );
        output
    }

    /// Runs `pirca` with these arguments in the root.
    pub fn pirca(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Runs `pirca`, requires it to succeed, and returns what it printed.
    pub fn ok(&self, args: &[&str]) -> String {
        let output = self.pirca(args);
        assert!(
            output.status.success(),
            "pirca {args:?} failed with {}\n{}{}",
            output.status,
            text(&output.stdout),
            text(&output.stderr)
        );
        text(&output.stdout)
    }

    /// Runs `pirca`, requires it to fail with this status, and returns what it said.
    pub fn fails(&self, args: &[&str], status: i32) -> String {
        let output = self.pirca(args);
        assert_eq!(
            output.status.code(),
            Some(status),
            "pirca {args:?}\n{}{}",
            text(&output.stdout),
            text(&output.stderr)
        );
        text(&output.stderr)
    }

    /// Runs a shell script in the jail as one step. The workspace always covers the root:
    /// without `--root`, pirca would pick the git repository these tests are built in.
    /// The time limit is far above what any test needs. It is there so that a script which
    /// waits for something that never comes fails its test instead of stopping the suite.
    pub fn step(&self, script: &str) -> Output {
        self.pirca(&[
            "run",
            "--root",
            ".",
            "--timeout",
            "300",
            "--",
            "sh",
            "-c",
            script,
        ])
    }

    /// Runs a shell script in the jail, requires status 0, and returns its output.
    pub fn step_ok(&self, script: &str) -> String {
        let output = self.step(script);
        assert!(
            output.status.success(),
            "the step failed with {}: {script}\n{}{}",
            output.status,
            text(&output.stdout),
            text(&output.stderr)
        );
        text(&output.stdout)
    }

    /// Runs a shell script in a directory outside any jail and returns its output.
    pub fn outside(&self, dir: &Path, script: &str) -> String {
        let output = Command::new("sh")
            .arg("-c")
            .arg(script)
            .current_dir(dir)
            .output()
            .unwrap();
        text(&output.stdout)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // To look at what a failing test left behind, with its workspace still open.
        if std::env::var_os("PIRCA_TEST_KEEP").is_some() {
            eprintln!(
                "kept: cd {} && PIRCA_STORE={} HOME={} pirca status",
                self.root.display(),
                self.store.display(),
                self.home.display()
            );
            return;
        }
        // A test can leave directories nobody may enter.
        let _ = Command::new("chmod")
            .arg("-R")
            .arg("u+rwx")
            .arg(&self.dir)
            .output();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A small deterministic generator, so that a failing seed fails again.
pub struct Random(u64);

impl Random {
    pub fn new(seed: u64) -> Random {
        Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % bound
    }

    pub fn pick<'a, T: ?Sized>(&mut self, items: &[&'a T]) -> &'a T {
        items[self.below(items.len() as u64) as usize]
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

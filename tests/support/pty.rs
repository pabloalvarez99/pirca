//! Runs a program on a pseudo terminal and shows what its screen holds.
//!
//! This is how the tests sit at `pirca shell` the way a person does: they send the bytes that
//! keys send, and they look at the screen, kept by the small terminal in `vt.rs`. Nothing is
//! timed. A test waits until the screen shows what it expects, and fails with a picture of
//! the screen if that takes far longer than it ever should.

use super::vt::Vt;
use std::ffi::{c_char, c_int, c_ulong, CStr};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

extern "C" {
    fn posix_openpt(flags: c_int) -> c_int;
    fn grantpt(fd: c_int) -> c_int;
    fn unlockpt(fd: c_int) -> c_int;
    fn ptsname_r(fd: c_int, buffer: *mut c_char, length: usize) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn setsid() -> c_int;
    fn poll(fds: *mut PollFd, count: c_ulong, timeout: c_int) -> c_int;
}

const O_RDWR: c_int = 0o2;
const O_NOCTTY: c_int = 0o400;
const TIOCSCTTY: c_ulong = 0x540E;
const TIOCSWINSZ: c_ulong = 0x5414;
const POLLIN: i16 = 0x1;

/// The machine these tests run on can be very busy. Nothing waits this long unless it is broken.
const PATIENCE: Duration = Duration::from_secs(180);

pub struct Terminal {
    master: File,
    child: Child,
    pub vt: Vt,
    /// Everything the program wrote, for the picture a failing test prints.
    received: Vec<u8>,
}

impl Terminal {
    /// Starts `command` with a terminal of this size as its input, its output and the
    /// terminal that controls it.
    pub fn spawn(mut command: Command, cols: u16, rows: u16) -> Terminal {
        // SAFETY: each call takes plain integers or a pointer to a live buffer of the stated size.
        let (master, slave_path) = unsafe {
            let fd = posix_openpt(O_RDWR | O_NOCTTY);
            assert!(
                fd >= 0,
                "posix_openpt failed: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(grantpt(fd), 0, "grantpt");
            assert_eq!(unlockpt(fd), 0, "unlockpt");
            let mut name = [0 as c_char; 128];
            assert_eq!(ptsname_r(fd, name.as_mut_ptr(), name.len()), 0, "ptsname_r");
            let size = [rows, cols, 0, 0];
            assert_eq!(ioctl(fd, TIOCSWINSZ, size.as_ptr()), 0, "TIOCSWINSZ");
            (
                File::from_raw_fd(fd),
                CStr::from_ptr(name.as_ptr()).to_string_lossy().into_owned(),
            )
        };
        let slave = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_NOCTTY)
            .open(&slave_path)
            .unwrap();
        command
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        // SAFETY: the closure runs in the child between fork and exec, and makes two system
        // calls and nothing else: a new session, and standard input as its terminal.
        unsafe {
            command.pre_exec(|| {
                if setsid() < 0 || ioctl(0, TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        // The command holds the only copies of the other end now. When it is gone, reads here end.
        drop(command);
        Terminal {
            master,
            child,
            vt: Vt::new(cols as usize, rows as usize),
            received: Vec::new(),
        }
    }

    /// The process id of the program.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Sends bytes as if they were typed.
    pub fn send(&mut self, keys: &str) {
        self.master.write_all(keys.as_bytes()).unwrap();
    }

    /// Takes in what the program has written, waiting up to `wait` for more. False when the
    /// program has closed the terminal.
    fn pump(&mut self, wait: Duration) -> bool {
        let mut fds = [PollFd {
            fd: self.master.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        }];
        // SAFETY: the pointer and count describe the one live entry above.
        if unsafe { poll(fds.as_mut_ptr(), 1, wait.as_millis() as c_int) } <= 0 {
            return true;
        }
        let mut buffer = [0u8; 4096];
        match self.master.read(&mut buffer) {
            // Linux reports the other end closing as an error, not as an empty read.
            Ok(0) | Err(_) => false,
            Ok(count) => {
                self.vt.feed(&buffer[..count]);
                self.received.extend_from_slice(&buffer[..count]);
                true
            }
        }
    }

    pub fn picture(&self) -> String {
        let (row, col) = self.vt.cursor();
        let tail = &self.received[self.received.len().saturating_sub(400)..];
        format!("--- screen, cursor at row {row} column {col} ---\n{}\n--- the last bytes received ---\n{}\n", self.vt.screen(), tail.escape_ascii())
    }

    /// Waits until the screen satisfies `test`. `what` names the wait in the failure.
    pub fn wait(&mut self, what: &str, test: impl Fn(&Vt) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if test(&self.vt) {
                return;
            }
            let open = self.pump(Duration::from_millis(50));
            if !open && !test(&self.vt) {
                panic!(
                    "the program left while the test waited for: {what}\n{}",
                    self.picture()
                );
            }
            if Instant::now() > deadline {
                panic!("the screen never showed: {what}\n{}", self.picture());
            }
        }
    }

    /// Waits until the screen holds `text` somewhere.
    pub fn wait_for(&mut self, text: &str) {
        self.wait(&format!("{text:?}"), |vt| vt.screen().contains(text));
    }

    /// Waits until the row the cursor is on reads `line` and the cursor is at its end, which
    /// is how a prompt that waits for input looks.
    pub fn wait_for_line(&mut self, line: &str) {
        self.wait(&format!("the cursor at the end of {line:?}"), |vt| {
            let (row, col) = vt.cursor();
            vt.lines()[row] == line.trim_end() && col == line.chars().count()
        });
    }

    /// Takes in whatever arrives for a short while. For checking that something did not happen.
    pub fn settle(&mut self, time: Duration) {
        let until = Instant::now() + time;
        while Instant::now() < until && self.pump(Duration::from_millis(20)) {}
    }

    /// Waits for the program to end and returns its status and the final screen.
    pub fn finish(mut self) -> (ExitStatus, String) {
        let deadline = Instant::now() + PATIENCE;
        while self.pump(Duration::from_millis(50)) {
            assert!(
                Instant::now() < deadline,
                "the program never ended\n{}",
                self.picture()
            );
        }
        (self.child.wait().unwrap(), self.vt.screen())
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // A test that failed leaves the program running. Nothing should outlive the test.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

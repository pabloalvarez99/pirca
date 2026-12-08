//! The second fence: where a command may write, as a Landlock rule set.
//!
//! The mount table is the first fence, and it is enough when it is right. This one is for the
//! day it is not: a bind that lost its read-only flag, a mount that landed one directory off.
//! Landlock is another part of the kernel, and it does not look at mounts. It looks at the
//! places its rules name, and it refuses to create, change or remove anything that is not
//! under one of them.
//!
//! The rules come from the same spec the mounts came from:
//!
//! ```text
//! a writable bind, a tmpfs, an overlay         everything under it
//! /dev/shm                                     everything under it
//! the devices in /dev, /dev/pts, /proc         writing to the files that are there
//! what the command has as input and output     writing to it under its other names,
//!                                              /dev/stderr for one
//! anything else                                nothing
//! ```
//!
//! Reading is not fenced here. Whatever is in the view was put there to be read.
//!
//! Two limits. Rules only add up, so a read-only path inside a writable one, a `--ro`
//! directory inside the home for example, has its mount and nothing more. And before Linux
//! 5.19 Landlock could not allow a file to move from one directory to another, which every
//! build does. On such a kernel the fence is not raised and the mount table stands alone.
//!
//! From Linux 6.12 the same rule set keeps the command from connecting to an abstract Unix
//! socket that a process outside the jail made. With the host's network such sockets are in
//! reach, and the display server listens on one.

use super::{Mount, Spec};
use crate::sys;
use std::fs;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;

// Landlock's names for what can be done to a tree of files. Reading and running are bits 0,
// 2 and 3, which this fence leaves alone.
const WRITE_FILE: u64 = 1 << 1;
const REMOVE_DIR: u64 = 1 << 4;
const REMOVE_FILE: u64 = 1 << 5;
const MAKE_CHAR: u64 = 1 << 6;
const MAKE_DIR: u64 = 1 << 7;
const MAKE_REG: u64 = 1 << 8;
const MAKE_SOCK: u64 = 1 << 9;
const MAKE_FIFO: u64 = 1 << 10;
const MAKE_BLOCK: u64 = 1 << 11;
const MAKE_SYM: u64 = 1 << 12;
/// Moving or linking a file into another directory. Since version 2.
const REFER: u64 = 1 << 13;
/// Since version 3. Before it, cutting a file short is not fenced.
const TRUNCATE: u64 = 1 << 14;

/// Connecting to an abstract Unix socket made outside the rule set. Since version 6.
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;

/// Everything that changes a tree: what its files hold, and which names are in it.
const CHANGE_TREE: u64 = WRITE_FILE
    | REMOVE_DIR
    | REMOVE_FILE
    | MAKE_CHAR
    | MAKE_DIR
    | MAKE_REG
    | MAKE_SOCK
    | MAKE_FIFO
    | MAKE_BLOCK
    | MAKE_SYM
    | REFER
    | TRUNCATE;
/// Changing what the files that are there hold.
const WRITE_FILES: u64 = WRITE_FILE | TRUNCATE;

/// The device files of the jail's `/dev`.
pub(super) const DEVICES: &[&str] = &["null", "zero", "full", "random", "urandom", "tty"];

/// What the kernel of this machine lets pirca fence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    /// No Landlock, or one from before version 2. `version` is what the kernel answered.
    None { version: Option<u32> },
    Writes {
        version: u32,
        /// Abstract Unix sockets made outside the jail are out of reach too.
        sockets: bool,
    },
}

impl Support {
    /// One line for a person, to go after the word "landlock".
    pub fn describe(self) -> String {
        match self {
            Support::Writes { version, sockets } => {
                let sockets = if sockets { ", and no abstract socket made outside the jail is reached" } else { "" };
                format!("version {version}: nothing is created, changed or removed outside the writable paths{sockets}")
            }
            Support::None { version: Some(_) } => "too old on this kernel (Linux 5.19 has what it takes): the mounts are the only fence".to_string(),
            Support::None { version: None } => "not on this kernel: the mounts are the only fence".to_string(),
        }
    }
}

pub fn support() -> Support {
    match sys::landlock_abi() {
        Some(version) if version >= 2 => Support::Writes {
            version,
            sockets: version >= 6,
        },
        version => Support::None { version },
    }
}

/// A rule set that is complete and not yet in force.
pub(super) struct Fence(OwnedFd);

/// The place a rule could not be made for, and why.
pub(super) struct Refused {
    pub place: String,
    pub error: io::Error,
}

/// Builds the rules for the root that `spec` was just made into. The calling process must
/// have that root as its own, because the rules are made on the places the paths lead to.
///
/// `None` when the kernel cannot do it. Any other failure is an error, and the command must
/// not run: a fence that is thought to be there and is not is worse than none.
pub(super) fn raise(spec: &Spec) -> Result<Option<Fence>, Refused> {
    let Support::Writes { version, sockets } = support() else {
        return Ok(None);
    };
    let handled = if version >= 3 {
        CHANGE_TREE
    } else {
        CHANGE_TREE & !TRUNCATE
    };
    let scoped = if sockets {
        SCOPE_ABSTRACT_UNIX_SOCKET
    } else {
        0
    };
    let rules = sys::landlock_create(handled, 0, scoped).map_err(|error| Refused {
        place: "the rule set".into(),
        error,
    })?;

    let at = |path: &Path, may: u64| {
        let refused = |error| Refused {
            place: path.display().to_string(),
            error,
        };
        let place = sys::open_location(path).map_err(refused)?;
        allow(&rules, handled, place.as_fd(), may).map_err(refused)
    };
    for mount in &spec.mounts {
        match mount {
            Mount::Bind {
                target,
                writable: true,
                ..
            }
            | Mount::Tmpfs { target, .. }
            | Mount::Overlay { target, .. } => at(target, CHANGE_TREE)?,
            Mount::Dev { .. } => {
                for name in DEVICES {
                    at(&Path::new("/dev").join(name), WRITE_FILES)?;
                }
                at(Path::new("/dev/pts"), WRITE_FILES)?;
                at(Path::new("/dev/shm"), CHANGE_TREE)?;
            }
            Mount::Proc => at(Path::new("/proc"), WRITE_FILES)?,
            Mount::Bind {
                writable: false, ..
            }
            | Mount::Symlink { .. }
            | Mount::Mask { .. }
            | Mount::Sys => {}
        }
    }

    // A terminal or a file that the command was given as its input or output is not in the
    // view, and the command can still name it: /dev/stderr leads to it. Scripts write their
    // errors that way. A pipe needs no rule, and the kernel says so by refusing to make one.
    for (name, stream) in [
        ("standard input", io::stdin().as_fd()),
        ("standard output", io::stdout().as_fd()),
        ("standard error", io::stderr().as_fd()),
    ] {
        let given = (|| {
            // A directory that came in as input is not a tree the command was given to change.
            if is_dir(stream)? {
                return Ok(());
            }
            allow(&rules, handled, stream, WRITE_FILES)
        })();
        match given {
            Err(error) if error.raw_os_error() != Some(sys::EBADFD) => {
                return Err(Refused {
                    place: name.into(),
                    error,
                })
            }
            _ => {}
        }
    }
    Ok(Some(Fence(rules)))
}

fn is_dir(place: BorrowedFd) -> io::Result<bool> {
    Ok(fs::File::from(place.try_clone_to_owned()?)
        .metadata()?
        .is_dir())
}

/// Adds the rule that `may` can be done at `place` and, when it is a directory, under it.
fn allow(rules: &OwnedFd, handled: u64, place: BorrowedFd, may: u64) -> io::Result<()> {
    // A rule on one file can only be about what that file holds.
    let may = if is_dir(place)? {
        may
    } else {
        may & WRITE_FILES
    };
    match may & handled {
        0 => Ok(()),
        may => sys::landlock_allow_path(rules.as_fd(), place, may),
    }
}

impl Fence {
    /// Puts the rules in force for the calling process and whatever it starts, for good.
    pub(super) fn close(&self) -> io::Result<()> {
        sys::landlock_restrict(self.0.as_fd())
    }
}

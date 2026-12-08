//! One error type for the whole program.
//!
//! The kind says what the caller can do about it. The message says what happened, in words a
//! person or an agent can act on.

use std::fmt;
use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The command line was wrong.
    Usage,
    /// There is no open workspace where one was needed.
    NoWorkspace,
    /// Another pirca process holds the head.
    Busy,
    /// The real directory changed under a path that `commit` would write.
    Conflict,
    /// The request was understood and declined, for example a path that would expose secrets.
    Refused,
    /// The kernel lacks a feature, or a security policy on this machine forbids it.
    Unsupported,
    /// The jail could not be built, so the command never ran.
    Jail,
    /// The jail was built and the program to run does not exist in it.
    CommandNotFound,
    /// The jail was built and the program exists but cannot be executed.
    CommandNotRunnable,
    /// The journal or a layer is not what pirca wrote.
    Corrupt,
    /// The operating system refused a file operation.
    Io,
}

impl Kind {
    /// The name of the kind in machine-readable output.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Usage => "usage",
            Kind::NoWorkspace => "no_workspace",
            Kind::Busy => "busy",
            Kind::Conflict => "conflict",
            Kind::Refused => "refused",
            Kind::Unsupported => "unsupported",
            Kind::Jail => "jail",
            Kind::CommandNotFound => "command_not_found",
            Kind::CommandNotRunnable => "command_not_runnable",
            Kind::Corrupt => "corrupt",
            Kind::Io => "io",
        }
    }
}

#[derive(Debug)]
pub struct Error {
    pub kind: Kind,
    pub message: String,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(kind: Kind, message: impl Into<String>) -> Error {
        Error {
            kind,
            message: message.into(),
        }
    }

    /// The exit status pirca itself uses for this error. Usage errors use 2, as most tools do.
    /// A command that could not be started uses 127 or 126, as shells do. Everything else uses
    /// 125, the status `env` and `timeout` reserve for their own failures, so it cannot be
    /// mistaken for the status of the command that pirca ran.
    pub fn exit_code(&self) -> i32 {
        match self.kind {
            Kind::Usage => 2,
            Kind::CommandNotFound => 127,
            Kind::CommandNotRunnable => 126,
            _ => 125,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Error {
        Error::new(Kind::Io, error.to_string())
    }
}

/// Adds what was being attempted to an operating system error.
pub trait Context<T> {
    fn context(self, what: impl FnOnce() -> String) -> Result<T>;
}

impl<T> Context<T> for io::Result<T> {
    fn context(self, what: impl FnOnce() -> String) -> Result<T> {
        self.map_err(|error| Error::new(Kind::Io, format!("{}: {error}", what())))
    }
}

/// Returns early with an error of the given kind.
#[macro_export]
macro_rules! bail {
    ($kind:ident, $($arg:tt)*) => {
        return Err($crate::error::Error::new($crate::error::Kind::$kind, format!($($arg)*)))
    };
}

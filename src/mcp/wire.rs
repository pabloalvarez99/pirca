//! The line to the agent's client: JSON-RPC 2.0, one message per line of standard input,
//! one answer per line of what was standard output.
//!
//! Reading is done by hand, on the descriptor, because the same descriptor is watched while
//! a command runs. A client that wants a running command stopped says so on this line, and
//! it must be heard then, not after the command has ended.

use crate::json::Json;
use crate::ops::step::Caller;
use crate::sys;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, RawFd};

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;

/// The longest line taken from the client. The rest of a longer one is skipped.
const LONGEST_LINE: usize = 16 << 20;

/// What the client sent on one line.
#[derive(Debug, PartialEq)]
pub enum Incoming {
    Message(Json),
    /// A line that is not a JSON value, and why not.
    Malformed(String),
}

pub struct Wire {
    to_client: File,
    buffer: Vec<u8>,
    /// The start of a line whose end has not arrived.
    partial: Vec<u8>,
    /// True while the rest of a line that was too long goes by.
    skipping: bool,
    /// What arrived and waits for its turn.
    waiting: VecDeque<Incoming>,
    /// True once the client has closed its end: nothing more will arrive.
    ended: bool,
    /// True once an answer could not be written: nobody reads them any more.
    deaf: bool,
    /// The id of the call a command is running for.
    running: Option<Json>,
    /// True when the client took that call back.
    taken_back: bool,
}

impl Wire {
    /// Takes standard output for the protocol. Whatever else the program prints from here
    /// on goes where standard error goes.
    pub fn open() -> io::Result<Wire> {
        Ok(Wire::to(File::from(sys::take_stdout()?)))
    }

    fn to(to_client: File) -> Wire {
        Wire {
            to_client,
            buffer: vec![0; 64 * 1024],
            partial: Vec::new(),
            skipping: false,
            waiting: VecDeque::new(),
            ended: false,
            deaf: false,
            running: None,
            taken_back: false,
        }
    }

    /// The next line that the server has to answer or act on. Waits for one. `None` means
    /// the client is done: it closed its end and everything it sent has had its turn.
    pub fn next(&mut self) -> Option<Incoming> {
        loop {
            if self.deaf {
                return None;
            }
            if let Some(incoming) = self.waiting.pop_front() {
                return Some(incoming);
            }
            if self.ended {
                return None;
            }
            // Standard input may have been handed over in non-blocking mode, so the wait
            // is explicit.
            let mut fds = [sys::PollFd::readable(io::stdin().as_raw_fd())];
            if sys::poll_fds(&mut fds, -1).is_err() {
                self.ended = true;
            }
            self.read();
        }
    }

    pub fn send(&mut self, message: &Json) {
        let mut line = message.to_string();
        line.push('\n');
        if self.to_client.write_all(line.as_bytes()).is_err() {
            self.deaf = true;
        }
    }

    /// Notes the call that a command is about to run for, so that the client can take it
    /// back while the command runs.
    pub fn begin(&mut self, id: &Json) {
        self.running = Some(id.clone());
        self.taken_back = false;
    }

    /// Forgets the call. Returns true when the client took it back while it ran.
    pub fn end(&mut self) -> bool {
        self.running = None;
        std::mem::take(&mut self.taken_back)
    }

    /// Reads what is there to read, once.
    fn read(&mut self) {
        let mut buffer = std::mem::take(&mut self.buffer);
        match sys::read_some(io::stdin().as_fd(), &mut buffer) {
            Ok(Some(0)) | Err(_) => {
                self.ended = true;
                // A last line may come without its line break.
                self.take(b"\n");
            }
            Ok(Some(count)) => self.take(&buffer[..count]),
            Ok(None) => {}
        }
        self.buffer = buffer;
    }

    fn take(&mut self, mut bytes: &[u8]) {
        while let Some(end) = bytes.iter().position(|byte| *byte == b'\n') {
            self.partial.extend_from_slice(&bytes[..end]);
            bytes = &bytes[end + 1..];
            let line = std::mem::take(&mut self.partial);
            if std::mem::take(&mut self.skipping) {
                self.waiting.push_back(Incoming::Malformed(format!(
                    "a message can be {} MiB long at most",
                    LONGEST_LINE >> 20
                )));
            } else {
                self.arrived(&line);
            }
        }
        self.partial.extend_from_slice(bytes);
        if self.partial.len() > LONGEST_LINE {
            self.partial.clear();
            self.skipping = true;
        }
    }

    /// Takes one line in. A ping is answered at once and a cancellation acts at once,
    /// whatever else is going on. Everything else waits for its turn.
    fn arrived(&mut self, line: &[u8]) {
        let Ok(text) = std::str::from_utf8(line) else {
            self.waiting
                .push_back(Incoming::Malformed("the line is not valid UTF-8".into()));
            return;
        };
        if text.trim().is_empty() {
            return;
        }
        let message = match Json::parse(text.trim()) {
            Ok(message) => message,
            Err(why) => {
                self.waiting.push_back(Incoming::Malformed(why));
                return;
            }
        };
        match (
            message.get("method").and_then(Json::as_str),
            id_of(&message),
        ) {
            (Some("ping"), Some(id)) => self.send(&result(id, Json::Object(Vec::new()))),
            (Some("notifications/cancelled"), _) => {
                if let Some(id) = message
                    .get("params")
                    .and_then(|params| params.get("requestId"))
                {
                    self.take_back(id);
                }
            }
            _ => self.waiting.push_back(Incoming::Message(message)),
        }
    }

    /// The client no longer wants the answer to this request.
    fn take_back(&mut self, id: &Json) {
        if self.running.as_ref() == Some(id) {
            self.taken_back = true;
        } else {
            self.waiting.retain(|incoming| !matches!(incoming, Incoming::Message(message) if message.get("method").is_some() && message.get("id") == Some(id)));
        }
    }
}

impl Caller for Wire {
    fn speaks_on(&self) -> Option<RawFd> {
        (!self.ended).then(|| io::stdin().as_raw_fd())
    }

    fn hear(&mut self) {
        self.read();
    }

    /// A call that the client took back stops as a Ctrl-C stops a command. A client that
    /// cannot be answered any more is one that left, and its command stops as the left side
    /// of a pipeline stops. A client that only closed its end is done asking, and may well
    /// be waiting for the answer.
    fn called_off(&self) -> Option<i32> {
        if self.taken_back {
            Some(sys::SIGINT)
        } else {
            self.deaf.then_some(sys::SIGPIPE)
        }
    }
}

/// The id of a request. A notification has none, and nothing else is a valid one.
pub fn id_of(message: &Json) -> Option<&Json> {
    message
        .get("id")
        .filter(|id| id.as_str().is_some() || id.as_i64().is_some())
}

pub fn result(id: &Json, result: Json) -> Json {
    Json::object([
        ("jsonrpc", "2.0".into()),
        ("id", id.clone()),
        ("result", result),
    ])
}

/// An error answer. Without an id when the request's own could not be read.
pub fn failure(id: Option<&Json>, code: i64, message: &str) -> Json {
    let mut fields = vec![("jsonrpc", Json::from("2.0"))];
    fields.extend(id.map(|id| ("id", id.clone())));
    fields.push((
        "error",
        Json::object([("code", code.into()), ("message", message.into())]),
    ));
    Json::object(fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use std::fs;

    /// A wire whose answers go to a file, and that file's path.
    fn wire(dir: &TempDir) -> (Wire, std::path::PathBuf) {
        let path = dir.path().join("answers");
        (Wire::to(File::create(&path).unwrap()), path)
    }

    fn message(text: &str) -> Incoming {
        Incoming::Message(Json::parse(text).unwrap())
    }

    #[test]
    fn lines_arrive_whole_however_the_bytes_are_cut() {
        let dir = TempDir::new("wire");
        let (mut wire, _) = wire(&dir);
        let text = "{\"id\":1,\"method\":\"a\"}\n\n{\"id\":2,\"method\":\"b\"}\r\n{\"id\":3,";
        for chunk in text.as_bytes().chunks(5) {
            wire.take(chunk);
        }
        assert_eq!(
            wire.waiting.drain(..).collect::<Vec<_>>(),
            [
                message(r#"{"id":1,"method":"a"}"#),
                message(r#"{"id":2,"method":"b"}"#)
            ]
        );
        // The rest of the third line arrives later.
        wire.take(b"\"method\":\"c\"}\n");
        assert_eq!(
            wire.waiting.pop_front(),
            Some(message(r#"{"id":3,"method":"c"}"#))
        );
    }

    #[test]
    fn a_line_that_is_not_json_is_kept_as_such_and_the_next_one_is_read() {
        let dir = TempDir::new("wire");
        let (mut wire, _) = wire(&dir);
        wire.take(b"{oops\n\xff\xfe\n{\"id\":1,\"method\":\"a\"}\n");
        assert!(matches!(
            wire.waiting.pop_front(),
            Some(Incoming::Malformed(_))
        ));
        assert_eq!(
            wire.waiting.pop_front(),
            Some(Incoming::Malformed("the line is not valid UTF-8".into()))
        );
        assert_eq!(
            wire.waiting.pop_front(),
            Some(message(r#"{"id":1,"method":"a"}"#))
        );
    }

    #[test]
    fn a_line_that_is_too_long_is_skipped_to_its_end() {
        let dir = TempDir::new("wire");
        let (mut wire, _) = wire(&dir);
        let chunk = vec![b'x'; 1 << 20];
        for _ in 0..(LONGEST_LINE >> 20) + 2 {
            wire.take(&chunk);
        }
        assert!(
            wire.partial.len() <= 2 << 20,
            "the long line is not kept: {}",
            wire.partial.len()
        );
        wire.take(b"\n{\"id\":1,\"method\":\"a\"}\n");
        assert_eq!(
            wire.waiting.pop_front(),
            Some(Incoming::Malformed(
                "a message can be 16 MiB long at most".into()
            ))
        );
        assert_eq!(
            wire.waiting.pop_front(),
            Some(message(r#"{"id":1,"method":"a"}"#))
        );
    }

    #[test]
    fn a_ping_is_answered_when_it_arrives_and_does_not_wait() {
        let dir = TempDir::new("wire");
        let (mut wire, answers) = wire(&dir);
        wire.take(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n{\"jsonrpc\":\"2.0\",\"id\":\"p\",\"method\":\"ping\"}\n");
        assert_eq!(
            fs::read_to_string(&answers).unwrap(),
            "{\"jsonrpc\":\"2.0\",\"id\":\"p\",\"result\":{}}\n"
        );
        assert_eq!(wire.waiting.len(), 1);
    }

    #[test]
    fn a_cancellation_takes_back_the_running_call_or_one_that_waits() {
        let dir = TempDir::new("wire");
        let (mut wire, _) = wire(&dir);
        wire.begin(&Json::from(7u64));
        wire.take(b"{\"id\":8,\"method\":\"tools/call\"}\n{\"id\":9,\"method\":\"tools/call\"}\n");
        assert_eq!(wire.called_off(), None);

        wire.take(b"{\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":8}}\n");
        assert_eq!(
            wire.called_off(),
            None,
            "the call that waits was taken back, not the one that runs"
        );
        assert_eq!(
            wire.waiting.iter().collect::<Vec<_>>(),
            [&message(r#"{"id":9,"method":"tools/call"}"#)]
        );

        wire.take(b"{\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":7,\"reason\":\"the user pressed stop\"}}\n");
        assert_eq!(wire.called_off(), Some(sys::SIGINT));
        assert!(wire.end());
        assert_eq!(wire.called_off(), None);
        assert!(!wire.end(), "the next call starts clean");
    }

    #[test]
    fn an_error_answer_has_no_id_when_the_request_had_none_to_read() {
        assert_eq!(
            failure(None, PARSE_ERROR, "no").to_string(),
            r#"{"jsonrpc":"2.0","error":{"code":-32700,"message":"no"}}"#
        );
        assert_eq!(
            failure(Some(&Json::from("a")), METHOD_NOT_FOUND, "no").to_string(),
            r#"{"jsonrpc":"2.0","id":"a","error":{"code":-32601,"message":"no"}}"#
        );
        assert_eq!(id_of(&Json::parse(r#"{"id":null}"#).unwrap()), None);
        assert_eq!(id_of(&Json::parse(r#"{"id":1.5}"#).unwrap()), None);
    }
}

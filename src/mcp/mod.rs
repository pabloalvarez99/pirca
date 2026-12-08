//! The MCP server: pirca for an agent that calls tools.
//!
//! `pirca mcp` reads requests on standard input and answers them on standard output, in the
//! Model Context Protocol. The server keeps nothing of its own between two calls. Which
//! workspace is open and which step it is at are read from the journal for every call, as
//! the shell reads them before every prompt. A person can therefore look at the same
//! workspace from a terminal while the agent works, take a step back there, or commit, and
//! the agent's next call sees it.

mod tools;
mod wire;

use crate::error::{Context, Result};
use crate::jail::Network;
use crate::json::Json;
use crate::ops;
use crate::ops::admit::Limits;
use crate::policy;
use crate::store::{Store, Workspace};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::Duration;
use wire::{Incoming, Wire};

/// The revisions of the protocol this server speaks, the newest first. For a server that
/// only offers tools they differ in what a tool's description may hold, and a client reads
/// past the fields it does not know.
const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// How long a command may run when neither the operator nor the call names a limit. A
/// command that waits for something that never comes would otherwise hold the agent forever.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// How much of each output stream one answer holds, in bytes. About four thousand tokens.
const MAX_OUTPUT: usize = 16 * 1024;

pub struct Options {
    pub head: String,
    /// The time limit of a command whose call names none.
    pub timeout: Duration,
    /// Whether the agent may end the workspace itself, with `commit` and `discard`.
    pub may_end: bool,
    /// What the lanes of a race may use on this machine.
    pub limits: Limits,
    /// The directory a new workspace covers, when the operator named one.
    pub root: Option<PathBuf>,
    /// What a new workspace lets commands reach.
    pub policy: policy::Request,
    /// Where the server was started.
    pub dir: PathBuf,
}

pub struct Server {
    options: Options,
    store: Store,
    wire: Wire,
    /// The signal that told pirca to stop while a command ran, once one has.
    stopped_by: Option<i32>,
}

/// What commands run on and what they reach outside of it.
struct Outlook {
    root: PathBuf,
    host_network: bool,
    shares: bool,
}

/// Serves one client until it closes its end. Returns pirca's exit status.
pub fn serve(options: Options) -> Result<i32> {
    if std::io::stdin().is_terminal() {
        eprintln!("pirca: this is a server for an agent's client. It reads JSON-RPC messages, one per line. Ctrl-D ends it.");
    }
    let store = Store::locate()?;
    let wire = Wire::open().context(|| "taking standard output for the protocol".into())?;
    let mut server = Server {
        options,
        store,
        wire,
        stopped_by: None,
    };
    while let Some(incoming) = server.wire.next() {
        let answer = match incoming {
            Incoming::Message(message) => server.answer(&message),
            Incoming::Malformed(why) => Some(wire::failure(
                None,
                wire::PARSE_ERROR,
                &format!("this line is not a JSON-RPC message: {why}"),
            )),
        };
        if let Some(answer) = answer {
            server.wire.send(&answer);
        }
        if server.stopped_by.is_some() {
            break;
        }
    }
    Ok(server.stopped_by.map_or(0, |signal| 128 + signal))
}

impl Server {
    /// Answers one message. `None` when it needs no answer.
    fn answer(&mut self, message: &Json) -> Option<Json> {
        let Some(method) = message.get("method").and_then(Json::as_str) else {
            return match message {
                // An answer to a request. This server sends none, so there is nothing to do.
                Json::Object(_)
                    if message.get("result").is_some() || message.get("error").is_some() =>
                {
                    None
                }
                Json::Array(_) => Some(wire::failure(
                    None,
                    wire::INVALID_REQUEST,
                    "pirca takes one message per line, and this line is a batch of them",
                )),
                _ => Some(wire::failure(
                    wire::id_of(message),
                    wire::INVALID_REQUEST,
                    "a message needs a method",
                )),
            };
        };
        let Some(id) = wire::id_of(message) else {
            // A notification. None of them changes what this server does.
            return message.get("id").map(|_| {
                wire::failure(
                    None,
                    wire::INVALID_REQUEST,
                    "the id of a request must be a string or a whole number",
                )
            });
        };
        let params = message.get("params").unwrap_or(&Json::Null);
        match method {
            "initialize" => Some(wire::result(id, self.initialize(params))),
            "tools/list" => Some(wire::result(id, self.list())),
            "tools/call" => match self.call(id, params) {
                Ok(answer) => answer.map(|answer| wire::result(id, answer)),
                Err(wrong) => Some(wire::failure(Some(id), wire::INVALID_PARAMS, &wrong)),
            },
            _ => Some(wire::failure(
                Some(id),
                wire::METHOD_NOT_FOUND,
                &format!("pirca has no method {method}"),
            )),
        }
    }

    fn initialize(&self, params: &Json) -> Json {
        // The client's revision when this server speaks it, and otherwise the newest one it
        // does speak. The client then decides whether it can go on.
        let asked = params.get("protocolVersion").and_then(Json::as_str);
        let version = VERSIONS
            .iter()
            .find(|version| Some(**version) == asked)
            .unwrap_or(&VERSIONS[0]);
        Json::object([
            ("protocolVersion", Json::from(*version)),
            (
                "capabilities",
                Json::object([("tools", Json::Object(Vec::new()))]),
            ),
            (
                "serverInfo",
                Json::object([
                    ("name", Json::from("pirca")),
                    ("title", "pirca, a transactional shell".into()),
                    ("version", env!("CARGO_PKG_VERSION").into()),
                ]),
            ),
            ("instructions", self.instructions().into()),
        ])
    }

    /// What the agent is told once, before it sees the tools.
    fn instructions(&self) -> String {
        let outlook = self.outlook();
        let committed = if self.options.may_end {
            "the workspace is committed, which `commit` does"
        } else {
            "a person commits the workspace from a terminal"
        };
        let network = if outlook.host_network {
            "They use the network of the machine."
        } else {
            "They have no network."
        };
        let shared = if outlook.shares {
            " The operator shared some directories outside of the workspace with them, and those are written for real."
        } else {
            ""
        };
        format!(
            "Commands that `exec` runs work on a copy-on-write view of {}. They can read and change every file there, and no change reaches the real directory until {committed}. \
             Outside of it they see the operating system, read-only, and a home directory with the toolchains in it and none of the user's other files. {network}{shared} \
             Every `exec` is one step. `undo` takes steps back together with every file they changed, and `goto` moves to any step. `status` and `diff` show what a commit would write. \
             `race` tries several lines at once, each on a copy of the current state, and keeps the first that passes a check. \
             The tools are named after the verbs of the `pirca` command line, and their answers can mention those verbs.",
            outlook.root.display()
        )
    }

    fn list(&self) -> Json {
        let outlook = self.outlook();
        let described: Vec<Json> = tools::offered(self.options.may_end)
            .map(|tool| tool.describe(outlook.host_network, outlook.shares))
            .collect();
        Json::object([("tools", Json::from(described))])
    }

    /// Runs a tool. `Ok(None)` when the client took the call back while it ran, and so
    /// wants no answer. `Err` when the call names no tool this server offers.
    fn call(&mut self, id: &Json, params: &Json) -> std::result::Result<Option<Json>, String> {
        let name = params
            .get("name")
            .and_then(Json::as_str)
            .ok_or("a call needs the name of a tool")?;
        let tool = tools::offered(self.options.may_end).find(|tool| tool.name == name).ok_or_else(|| match tools::offered(true).any(|tool| tool.name == name) {
            true => format!("this server does not offer `{name}`. It was started without --allow-commit, so only a person ends the workspace, from a terminal."),
            false => format!("there is no tool `{name}`"),
        })?;
        self.wire.begin(id);
        let reply = tool.call(self, params.get("arguments").unwrap_or(&Json::Null));
        if self.wire.end() {
            return Ok(None);
        }
        let (text, failed) = match reply {
            Ok(reply) => (reply.text, reply.failed),
            Err(wrong) => (format!("{wrong}\n"), true),
        };
        let content = Json::object([("type", Json::from("text")), ("text", text.into())]);
        Ok(Some(Json::object([
            ("content", Json::from(vec![content])),
            ("isError", failed.into()),
        ])))
    }

    /// The directory that names the workspace: the root the operator gave, or where the
    /// server was started.
    fn start(&self) -> &std::path::Path {
        self.options.root.as_deref().unwrap_or(&self.options.dir)
    }

    /// The workspace a command runs in, opened if none is open, and whether this call
    /// opened it. A workspace that a person committed or discarded is followed by a new
    /// one, so the agent's work goes on.
    fn workspace_to_run_in(&self) -> Result<(Workspace, bool)> {
        let (workspace, opened) = ops::find_or_open(
            &self.store,
            &self.options.dir,
            self.options.root.as_deref(),
            &self.options.policy,
        )?;
        if opened {
            ops::announce(&workspace);
        }
        Ok((workspace, opened))
    }

    /// The open workspace, for a tool that has nothing to do without one.
    fn open_workspace(&self) -> Result<Workspace> {
        ops::require(&self.store, self.start())
    }

    /// What commands will run on and reach, as far as that is known before one runs: the
    /// open workspace when there is one, and otherwise what the server was started with.
    fn outlook(&self) -> Outlook {
        let open = self.open_workspace().ok().and_then(|workspace| {
            workspace
                .load()
                .ok()
                .map(|tree| (workspace.root.clone(), tree.opened.policy))
        });
        match open {
            Some((root, policy)) => Outlook {
                root,
                host_network: policy.network == Network::Host,
                shares: !policy.shared.is_empty(),
            },
            None => Outlook {
                root: self.options.root.as_ref().map_or_else(
                    || ops::default_root(&self.options.dir),
                    |root| root.canonicalize().unwrap_or_else(|_| root.clone()),
                ),
                host_network: self.options.policy.host_network,
                shares: !self.options.policy.shared.is_empty(),
            },
        }
    }
}

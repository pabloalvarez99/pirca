//! `pirca mcp`: the server an agent's client talks to. Every test here speaks the protocol
//! to the real binary through its standard input and output.

mod support;

/// pirca's own JSON reader. The server's answers are also checked as exact text in places,
/// and against the reference client by `probes/mcp_client.py`.
#[path = "../src/json.rs"]
#[allow(dead_code)]
mod json;

use json::Json;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use support::Sandbox;

/// How long a test waits for the server before it gives up. Far more than any step here
/// takes on a busy machine, and far less than a hang.
const PATIENCE: Duration = Duration::from_secs(120);

/// A client of `pirca mcp`, with the server it started.
struct Client {
    server: Child,
    to_server: Option<ChildStdin>,
    lines: Receiver<String>,
    log: PathBuf,
    last_id: u64,
}

/// What a tool answered.
#[derive(Debug, PartialEq)]
struct Reply {
    text: String,
    failed: bool,
}

impl Client {
    /// Starts `pirca mcp` on the sandbox's root, with these extra arguments.
    fn start(sandbox: &Sandbox, args: &[&str]) -> Client {
        static STARTED: AtomicU32 = AtomicU32::new(0);
        let log = sandbox.beside(&format!(
            "server-{}.log",
            STARTED.fetch_add(1, Ordering::Relaxed)
        ));
        let mut command = sandbox.command(&["mcp", "--root", "."]);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(fs::File::create(&log).unwrap());
        let mut server = command.spawn().unwrap();
        let from_server = BufReader::new(server.stdout.take().unwrap());
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in from_server.lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Client {
            to_server: server.stdin.take(),
            server,
            lines,
            log,
            last_id: 0,
        }
    }

    /// Sends one line as it is.
    fn send(&mut self, line: &str) {
        let to_server = self
            .to_server
            .as_mut()
            .expect("the client has not closed its end");
        to_server.write_all(format!("{line}\n").as_bytes()).unwrap();
        to_server.flush().unwrap();
    }

    /// Sends a request and returns its id.
    fn ask(&mut self, method: &str, params: &str) -> u64 {
        self.last_id += 1;
        self.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{},"method":"{method}","params":{params}}}"#,
            self.last_id
        ));
        self.last_id
    }

    /// Sends a call of a tool and returns its id.
    fn ask_tool(&mut self, tool: &str, arguments: &str) -> u64 {
        self.ask(
            "tools/call",
            &format!(r#"{{"name":"{tool}","arguments":{arguments}}}"#),
        )
    }

    /// The next line from the server, which must be one JSON-RPC message. `None` once the
    /// server has closed its end.
    fn next(&mut self) -> Option<Json> {
        let line = match self.lines.recv_timeout(PATIENCE) {
            Ok(line) => line,
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("the server said nothing for {PATIENCE:?}\n{}", self.said())
            }
        };
        let message = Json::parse(&line).unwrap_or_else(|why| {
            panic!("the server wrote a line that is not JSON ({why}): {line}")
        });
        assert_eq!(
            message.get("jsonrpc").and_then(Json::as_str),
            Some("2.0"),
            "{line}"
        );
        Some(message)
    }

    /// The answer to the request with this id, which must be the next thing the server says.
    fn answer(&mut self, id: u64) -> Json {
        let message = self.next().unwrap_or_else(|| {
            panic!(
                "the server left before it answered request {id}\n{}",
                self.said()
            )
        });
        assert_eq!(
            message.get("id").and_then(Json::as_u64),
            Some(id),
            "{message}"
        );
        message
    }

    /// Sends a request, waits for the answer and returns its result.
    fn request(&mut self, method: &str, params: &str) -> Json {
        let id = self.ask(method, params);
        let answer = self.answer(id);
        answer
            .get("result")
            .unwrap_or_else(|| panic!("{method} failed: {answer}"))
            .clone()
    }

    /// Sends a request that must be refused, and returns the code and the message.
    fn refused(&mut self, method: &str, params: &str) -> (i64, String) {
        let id = self.ask(method, params);
        error_of(&self.answer(id))
    }

    /// Calls a tool and waits for what it answers.
    fn call(&mut self, tool: &str, arguments: &str) -> Reply {
        let id = self.ask_tool(tool, arguments);
        reply_of(&self.answer(id))
    }

    /// Calls a tool that must succeed, and returns its text.
    fn ok(&mut self, tool: &str, arguments: &str) -> String {
        let reply = self.call(tool, arguments);
        assert!(!reply.failed, "{tool} {arguments} failed: {}", reply.text);
        reply.text
    }

    /// Runs a line with `exec`, which must exit with status 0.
    fn run(&mut self, line: &str) -> String {
        self.ok("exec", &format!(r#"{{"command":{}}}"#, Json::from(line)))
    }

    /// What the server wrote to standard error so far.
    fn said(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Closes the client's end, as a client does when it is done, and waits for the server
    /// to leave. Returns its exit status and what it wrote to standard error.
    fn close(mut self) -> (Option<i32>, String) {
        drop(self.to_server.take());
        let status = self.wait();
        (status, self.said())
    }

    fn wait(&mut self) -> Option<i32> {
        let started = Instant::now();
        loop {
            if let Some(status) = self.server.try_wait().unwrap() {
                return status.code();
            }
            assert!(
                started.elapsed() < PATIENCE,
                "the server did not leave\n{}",
                self.said()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

fn reply_of(answer: &Json) -> Reply {
    let result = answer
        .get("result")
        .unwrap_or_else(|| panic!("the call was refused: {answer}"));
    let content = result
        .get("content")
        .and_then(Json::as_array)
        .unwrap_or_else(|| panic!("{answer}"));
    assert_eq!(content.len(), 1, "one piece of text: {answer}");
    assert_eq!(
        content[0].get("type").and_then(Json::as_str),
        Some("text"),
        "{answer}"
    );
    Reply {
        text: content[0]
            .get("text")
            .and_then(Json::as_str)
            .unwrap()
            .to_string(),
        failed: result.get("isError").and_then(Json::as_bool).unwrap(),
    }
}

fn error_of(answer: &Json) -> (i64, String) {
    let error = answer
        .get("error")
        .unwrap_or_else(|| panic!("the request was not refused: {answer}"));
    (
        error.get("code").and_then(Json::as_i64).unwrap(),
        error
            .get("message")
            .and_then(Json::as_str)
            .unwrap()
            .to_string(),
    )
}

const HELLO: &str = r#"{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}"#;

fn names(tools: &Json) -> Vec<String> {
    tools
        .get("tools")
        .and_then(Json::as_array)
        .unwrap()
        .iter()
        .map(|tool| tool.get("name").and_then(Json::as_str).unwrap().to_string())
        .collect()
}

#[test]
fn the_handshake_agrees_on_a_revision_and_the_tools_describe_themselves() {
    let sandbox = Sandbox::new("mcp-hello");
    let mut client = Client::start(&sandbox, &[]);

    let hello = client.request("initialize", HELLO);
    assert_eq!(
        hello.get("protocolVersion").and_then(Json::as_str),
        Some("2025-06-18"),
        "the client's revision, which the server speaks"
    );
    assert_eq!(
        hello.get("capabilities").map(Json::to_string).as_deref(),
        Some(r#"{"tools":{}}"#)
    );
    assert_eq!(
        hello
            .get("serverInfo")
            .and_then(|info| info.get("name"))
            .and_then(Json::as_str),
        Some("pirca")
    );
    let instructions = hello.get("instructions").and_then(Json::as_str).unwrap();
    assert!(
        instructions.contains(&format!(
            "a copy-on-write view of {}.",
            sandbox.root.display()
        )),
        "{instructions}"
    );
    assert!(
        instructions.contains("until a person commits the workspace from a terminal")
            && instructions.contains("They have no network."),
        "{instructions}"
    );
    client.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);

    let tools = client.request("tools/list", "{}");
    assert_eq!(
        names(&tools),
        ["exec", "race", "undo", "redo", "goto", "status", "diff", "log", "output"]
    );
    for tool in tools.get("tools").and_then(Json::as_array).unwrap() {
        let schema = tool.get("inputSchema").unwrap();
        assert_eq!(
            schema.get("type").and_then(Json::as_str),
            Some("object"),
            "{tool}"
        );
        assert!(
            tool.get("description")
                .and_then(Json::as_str)
                .is_some_and(|about| about.len() > 20),
            "{tool}"
        );
    }
    let exec = &tools.get("tools").and_then(Json::as_array).unwrap()[0];
    assert_eq!(
        exec.get("inputSchema")
            .and_then(|schema| schema.get("required"))
            .map(Json::to_string)
            .as_deref(),
        Some(r#"["command"]"#)
    );
    assert_eq!(
        exec.get("annotations").map(Json::to_string).as_deref(),
        Some(
            r#"{"title":"Run a command","readOnlyHint":false,"destructiveHint":false,"idempotentHint":false,"openWorldHint":false}"#
        ),
        "a command changes the workspace only, and every change there can be taken back"
    );

    // A revision the server does not speak gets the newest one it does speak.
    let other = client.request("initialize", r#"{"protocolVersion":"1999-01-01","capabilities":{},"clientInfo":{"name":"test","version":"0"}}"#);
    assert_eq!(
        other.get("protocolVersion").and_then(Json::as_str),
        Some("2025-11-25")
    );

    let (status, said) = client.close();
    assert_eq!(
        (status, said.as_str()),
        (Some(0), ""),
        "nothing ran, so nothing was opened and nothing is said"
    );
    assert!(sandbox.ok(&["ls"]).starts_with("no open workspaces"));
}

#[test]
fn a_command_is_a_step_that_the_agent_can_look_at_and_take_back() {
    let sandbox = Sandbox::new("mcp-steps");
    sandbox.write("notes.txt", "first\n");
    let mut client = Client::start(&sandbox, &[]);

    let ran = client.run("echo second >> notes.txt; echo made > new.txt; cat notes.txt");
    assert_eq!(ran.lines().collect::<Vec<_>>()[..2], ["first", "second"]);
    assert!(
        ran.lines()
            .last()
            .unwrap()
            .starts_with("[pirca: step 1 exited 0 after ")
            && ran.ends_with(", wrote 2 files: A new.txt, M notes.txt.]\n"),
        "{ran}"
    );
    assert_eq!(
        sandbox.read("notes.txt"),
        "first\n",
        "the real file is as it was"
    );
    assert!(!sandbox.root.join("new.txt").exists());

    let status = client.ok("status", "{}");
    assert!(
        status.contains("head       main at step 1")
            && status.contains("A commit would write 2 paths (1 added, 1 modified):"),
        "{status}"
    );
    assert_eq!(
        client.ok("diff", r#"{"summary":true}"#),
        "A new.txt  5 B\nM notes.txt  13 B\n"
    );
    let patch = client.ok("diff", r#"{"paths":["notes.txt"]}"#);
    assert!(
        patch.contains("+second") && !patch.contains("new.txt"),
        "{patch}"
    );

    assert!(client
        .run("rm notes.txt")
        .ends_with(", deleted 1 path: D notes.txt.]\n"));
    assert!(client
        .ok("diff", r#"{"step":2,"summary":true}"#)
        .starts_with("D notes.txt"));
    assert_eq!(
        client.ok("undo", "{}"),
        "main moved from step 2 to step 1. A commit would write 2 paths (1 added, 1 modified).\n"
    );
    assert!(client
        .run("head -n 2 notes.txt")
        .starts_with("first\nsecond\n"));
    assert_eq!(
        client.ok("undo", r#"{"steps":2}"#),
        "main moved from step 3 to step 0. A commit would write nothing.\n"
    );
    assert!(client
        .ok("redo", "{}")
        .starts_with("main moved from step 0 to step 1."));
    assert!(client
        .ok("goto", r#"{"step":2}"#)
        .starts_with("main moved from step 1 to step 2."));
    let log = client.ok("log", "{}");
    assert!(
        log.contains("rm notes.txt") && !log.contains("head -n 2"),
        "the step that is not behind the current one is left out: {log}"
    );
    assert!(client
        .ok("log", r#"{"all":true}"#)
        .contains("head -n 2 notes.txt"));

    // A person at a terminal sees the same workspace, and what they do there is what the
    // agent finds next.
    assert!(sandbox
        .ok(&["status"])
        .contains("head       main at step 2"));
    sandbox.ok(&["undo"]);
    assert!(client
        .ok("status", "{}")
        .contains("head       main at step 1"));

    let (status, said) = client.close();
    assert_eq!(status, Some(0));
    assert_eq!(
        said,
        format!("pirca: opened a workspace on {}\n", sandbox.root.display())
    );
    assert!(
        sandbox.ok(&["status"]).contains("3 steps since"),
        "the workspace stays open for the person to commit"
    );
}

#[test]
fn a_command_that_fails_is_an_error_and_still_a_step() {
    let sandbox = Sandbox::new("mcp-fail");
    let mut client = Client::start(&sandbox, &[]);

    let failed = client.call(
        "exec",
        r#"{"command":"echo partial > half.txt; echo to out; echo to err >&2; exit 3"}"#,
    );
    assert!(failed.failed);
    let lines: Vec<&str> = failed.text.lines().collect();
    assert_eq!(lines[..3], ["to out", "[pirca: standard error]", "to err"]);
    assert!(
        lines[3].starts_with("[pirca: step 1 exited 3 after ")
            && lines[3].ends_with(", wrote 1 file: A half.txt.]"),
        "{}",
        failed.text
    );

    // With `atomic`, a command that fails leaves nothing behind.
    let dropped = client.call(
        "exec",
        r#"{"command":"echo more > other.txt; false","atomic":true}"#,
    );
    assert!(
        dropped.failed && dropped.text.contains("its changes were dropped"),
        "{}",
        dropped.text
    );
    assert_eq!(
        client.ok("diff", r#"{"summary":true}"#),
        "A half.txt  8 B\n"
    );

    // A command that does not exist is a step that failed, as it is in any shell.
    let missing = client.call("exec", r#"{"command":"no-such-program --at-all"}"#);
    assert!(
        missing.failed && missing.text.contains("exited 127"),
        "{}",
        missing.text
    );

    // A command with nothing to say still says how it ended.
    let quiet = client.run("true");
    assert!(
        quiet.starts_with("[pirca: step 4 exited 0 after ")
            && quiet.ends_with(", changed nothing.]\n"),
        "{quiet}"
    );

    // A command is told which paths it touched, the first few by name. One of these names
    // would break the line it is said on, and is quoted as `git` quotes it.
    let many = client
        .run("mkdir out && touch out/a 'out/b\nc' out/d out/e out/f out/g out/h && rm half.txt");
    assert!(many.ends_with(", wrote 7 files, deleted 1 path: D half.txt, A out, A out/a, A \"out/b\\nc\", A out/d, A out/e and 3 more.]\n"), "{many}");
}

#[test]
fn the_shell_is_where_the_last_line_left_it() {
    let sandbox = Sandbox::new("mcp-shell");
    sandbox.write("src/lib.rs", "pub fn f() {}\n");
    let root = sandbox.root.display().to_string();
    let mut client = Client::start(&sandbox, &[]);

    let moved = client.run("cd src && export GREETING='hello there'");
    assert!(
        moved.ends_with(&format!(" The shell is now in {root}/src.]\n")),
        "{moved}"
    );
    let stayed = client.run("echo \"$GREETING from $(pwd)\"");
    assert!(
        stayed.starts_with(&format!("hello there from {root}/src\n"))
            && !stayed.contains("The shell is now"),
        "{stayed}"
    );
    // A path that is not absolute starts where the shell is.
    client.run("echo more >> lib.rs");
    assert_eq!(
        client.ok("diff", r#"{"paths":["lib.rs"],"summary":true}"#),
        "M src/lib.rs  19 B\n"
    );
    // Taking the steps back takes the shell back too.
    client.ok("undo", r#"{"steps":3}"#);
    assert!(client
        .run("echo \"[$GREETING]\"; pwd")
        .starts_with(&format!("[]\n{root}\n")));
}

#[test]
fn long_output_comes_back_cut_and_the_output_tool_reads_the_rest() {
    let sandbox = Sandbox::new("mcp-output");
    let mut client = Client::start(&sandbox, &[]);

    let cut = client.run("seq 1 20000; echo problem here >&2");
    assert!(
        cut.starts_with("1\n2\n3\n")
            && cut.contains("\n19999\n20000\n[pirca: standard error]\nproblem here\n"),
        "{}",
        &cut[cut.len() - 200..]
    );
    let note = cut.lines().find(|line| line.contains("not shown")).unwrap();
    assert!(note.starts_with("[pirca: ") && note.ends_with(" of 109 kB not shown. The `output` tool reads all of it, by lines: step 1, stream stdout.]"), "{note}");
    assert!(
        cut.len() < 2 * 16 * 1024 + 1024,
        "about one budget for each stream: {}",
        cut.len()
    );

    assert_eq!(
        client.ok("output", r#"{"step":1,"start_line":9999,"line_count":3}"#),
        "9999\n10000\n10001\n[pirca: lines 9999 to 10001 of the stdout of step 1, which has 20000 lines. `start_line` 10002 goes on from here.]\n"
    );
    let rest = client.ok("output", r#"{"step":1,"start_line":19998}"#);
    assert_eq!(rest, "19998\n19999\n20000\n[pirca: lines 19998 to 20000 of the stdout of step 1, which has 20000 lines.]\n");
    let found = client.ok("output", r#"{"step":1,"contains":"1999","line_count":2}"#);
    assert_eq!(found, "1999: 1999\n11999: 11999\n[pirca: 2 of the 12 lines of the stdout of step 1 that contain \"1999\", from line 1 on. It has 20000 lines. `start_line` 12000 goes on from here.]\n");
    assert_eq!(
        client.ok("output", r#"{"step":1,"stream":"stderr"}"#),
        "problem here\n[pirca: lines 1 to 1 of the stderr of step 1, which has 1 line.]\n"
    );
    assert_eq!(
        client.ok("output", r#"{"step":1,"start_line":30000}"#),
        "[pirca: the stdout of step 1 has 20000 lines, and line 30000 is past the last.]\n"
    );
    assert_eq!(client.ok("output", r#"{"step":1,"contains":"no such text"}"#), "[pirca: none of the lines of the stdout of step 1 from line 1 on contains \"no such text\". It has 20000 lines.]\n");

    client.run("true");
    assert_eq!(
        client.ok("output", r#"{"step":2}"#),
        "[pirca: step 2 wrote nothing to stdout.]\n"
    );
    let none = client.call("output", r#"{"step":7}"#);
    assert_eq!(
        none,
        Reply {
            text: "there is no step 7. Steps go from 1 to 2.\n".into(),
            failed: true
        }
    );
}

#[test]
fn a_command_that_takes_too_long_is_stopped_at_the_limit() {
    let sandbox = Sandbox::new("mcp-timeout");
    let mut client = Client::start(&sandbox, &[]);
    let started = Instant::now();
    let stopped = client.call("exec", r#"{"command":"echo before; echo half > half.txt; sleep 300; echo after","timeout_seconds":0.5}"#);
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
    assert!(stopped.failed);
    assert!(
        stopped
            .text
            .starts_with("before\n[pirca: step 1 timed out after "),
        "{}",
        stopped.text
    );
    assert!(stopped.text.ends_with(", wrote 1 file: A half.txt. The limit was 500ms, and `timeout_seconds` sets another.]\n"), "{}", stopped.text);
    drop(client);

    // Without a limit in the call, the one the operator gave applies.
    let mut client = Client::start(&sandbox, &["--timeout", "0.5"]);
    let stopped = client.call("exec", r#"{"command":"sleep 300"}"#);
    assert!(
        stopped.failed && stopped.text.contains("step 2 timed out"),
        "{}",
        stopped.text
    );
}

/// Waits until a file that a command makes for real exists. The server shares one directory
/// with its commands for this, so a test can tell that a command is running.
fn wait_for(path: &std::path::Path, client: &Client) {
    let started = Instant::now();
    while !path.exists() {
        assert!(
            started.elapsed() < PATIENCE,
            "the command never made {}\n{}",
            path.display(),
            client.said()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The step that a lane's line made, as the answer to `race` names it.
fn step_of(raced: &str, lane: usize) -> u64 {
    let line = raced
        .lines()
        .find(|line| line.starts_with(&format!("lane {lane} ")) && line.contains("Its line"))
        .unwrap_or_else(|| panic!("nothing about the line of lane {lane}: {raced}"));
    let (_, after) = line.split_once("(step ").unwrap();
    after.split(')').next().unwrap().parse().unwrap()
}

#[test]
fn an_agent_tries_several_lines_at_once_and_keeps_the_first_that_passes() {
    let sandbox = Sandbox::new("mcp-race");
    sandbox.write("notes.txt", "first\n");
    // The test machine can be busy, and a busy machine runs one lane at a time.
    let mut client = Client::start(&sandbox, &["--max-load", "none"]);
    client.run("echo base > base.txt");

    let raced = client.call("race", r#"{"commands":["echo wrong > answer.txt","echo right > answer.txt; echo more >> notes.txt"],"judge":"touch judged; grep -q right answer.txt"}"#);
    assert!(!raced.failed, "{}", raced.text);
    assert!(
        raced
            .text
            .contains("lane 2 passed. Its line exited 0 after ")
            && raced.text.contains("The judge exited 0 after "),
        "{}",
        raced.text
    );
    let won = step_of(&raced.text, 2);
    let last = raced.text.lines().last().unwrap();
    assert!(last.starts_with("[pirca: lane 2 won after ") && last.ends_with(&format!(". Its line is step {won}, and the workspace is there now. It changed A answer.txt, M notes.txt.]")), "{last}");
    // The workspace holds the winner's line on top of what was there, and nothing of the
    // judge's or of the other lane's.
    assert_eq!(
        client.ok("diff", r#"{"summary":true}"#),
        "A answer.txt  6 B\nA base.txt  5 B\nM notes.txt  11 B\n"
    );
    assert!(client.run("cat answer.txt").starts_with("right\n"));

    // When no lane passes, nothing changes, and every lane is still there to look at.
    let at = |status: String| {
        status
            .split_once("head ")
            .map(|(_, rest)| rest.to_string())
            .unwrap()
    };
    let before = at(client.ok("status", "{}"));
    let none = client.call("race", r#"{"commands":["echo a > a.txt; echo from lane one","echo b > b.txt"],"judge":"echo the judge says no; false"}"#);
    assert!(none.failed, "{}", none.text);
    assert!(
        none.text
            .lines()
            .last()
            .unwrap()
            .starts_with("[pirca: no lane passed, so the workspace stays at step "),
        "{}",
        none.text
    );
    assert_eq!(
        at(client.ok("status", "{}")),
        before,
        "the head is where it was, and a commit would write what it would have"
    );
    let first = step_of(&none.text, 1);
    assert!(client
        .ok("output", &format!(r#"{{"step":{first}}}"#))
        .starts_with("from lane one\n"));
    assert!(client
        .ok("diff", &format!(r#"{{"step":{first},"summary":true}}"#))
        .starts_with("A a.txt"));
    assert!(client
        .ok("goto", &format!(r#"{{"step":{first}}}"#))
        .contains(&format!("to step {first}.")));
    let listed = client.run("LC_ALL=C ls");
    assert!(
        listed.starts_with("a.txt\nanswer.txt\nbase.txt\nnotes.txt\n"),
        "{listed}"
    );

    // A race needs lines to run.
    assert_eq!(
        client.call("race", r#"{"commands":[]}"#),
        Reply {
            text: "a race has from 1 to 256 lanes, and this one asks for 0\n".into(),
            failed: true
        }
    );
    assert_eq!(
        client.call("race", r#"{"commands":["true",""]}"#).text,
        "the line of lane 2 is empty\n"
    );
    assert_eq!(client.call("race", r#"{"commands":["true"],"judge":" "}"#).text, "the judge is an empty line, which would pass every lane. Leave the judge out to let each lane's own exit status say.\n");
    assert_eq!(
        sandbox.ok(&["heads"]).lines().count(),
        1,
        "the lanes' heads are gone"
    );
}

#[test]
fn a_race_that_the_client_takes_back_stops_every_lane() {
    let sandbox = Sandbox::new("mcp-race-cancel");
    let shared = sandbox.beside("shared");
    fs::create_dir_all(&shared).unwrap();
    let mut client = Client::start(
        &sandbox,
        &["--share", shared.to_str().unwrap(), "--max-load", "none"],
    );
    let started = Instant::now();
    let slow = client.ask_tool(
        "race",
        &format!(
            r#"{{"commands":["touch {0}/running.1; sleep 300","touch {0}/running.2; sleep 300"]}}"#,
            shared.display()
        ),
    );
    wait_for(&shared.join("running.1"), &client);
    wait_for(&shared.join("running.2"), &client);

    // The server still hears the client while the lanes run.
    let ping = client.ask("ping", "{}");
    assert_eq!(
        client.answer(ping).to_string(),
        format!(r#"{{"jsonrpc":"2.0","id":{ping},"result":{{}}}}"#)
    );
    client.send(&format!(
        r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{"requestId":{slow}}}}}"#
    ));

    // The race gets no answer. Each lane recorded how far it got, and its head is gone.
    let log = client.ok("log", r#"{"all":true}"#);
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(log.matches("interrupted by signal 15").count(), 2, "{log}");
    assert_eq!(sandbox.ok(&["heads"]).lines().count(), 1);
    assert!(client.run("echo on").starts_with("on\n"));
}

/// A server whose commands can write for real into one directory beside the root.
fn with_a_shared_directory(sandbox: &Sandbox) -> (Client, PathBuf) {
    let shared = sandbox.beside("shared");
    fs::create_dir_all(&shared).unwrap();
    (
        Client::start(sandbox, &["--share", shared.to_str().unwrap()]),
        shared,
    )
}

#[test]
fn a_call_that_the_client_takes_back_stops_the_command_and_gets_no_answer() {
    let sandbox = Sandbox::new("mcp-cancel");
    let (mut client, shared) = with_a_shared_directory(&sandbox);

    let started = Instant::now();
    let slow = client.ask_tool(
        "exec",
        &format!(
            r#"{{"command":"echo kept > kept.txt; touch {}/running; sleep 300"}}"#,
            shared.display()
        ),
    );
    wait_for(&shared.join("running"), &client);
    client.send(&format!(r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{"requestId":{slow},"reason":"the user pressed stop"}}}}"#));

    // The next thing the server says is the answer to the next request.
    let log = client.ok("log", "{}");
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
    assert!(
        log.contains("interrupted by signal 2"),
        "the command is a step, ended as Ctrl-C ends one: {log}"
    );
    assert_eq!(
        client.ok("diff", r#"{"summary":true}"#),
        "A kept.txt  5 B\n",
        "what it had done is there to keep or to take back"
    );
    assert!(client.run("echo on").starts_with("on\n"));

    // A call can also be taken back at once, when its command does not exist yet or has
    // not even had its turn. Either way it gets no answer, and a call that never had its
    // turn never runs.
    let early = client.ask_tool("exec", r#"{"command":"sleep 300"}"#);
    let waiting = client.ask_tool("exec", r#"{"command":"echo never > never.txt"}"#);
    client.send(&format!(r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{"requestId":{waiting}}}}}"#));
    client.send(&format!(
        r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{"requestId":{early}}}}}"#
    ));
    let log = client.ok("log", "{}");
    assert!(
        started.elapsed() < Duration::from_secs(120),
        "{:?}",
        started.elapsed()
    );
    assert!(!log.contains("never.txt"), "{log}");
    assert!(!sandbox.ok(&["diff", "--summary"]).contains("never.txt"));
}

#[test]
fn a_ping_is_answered_while_a_command_runs_and_other_calls_wait_their_turn() {
    let sandbox = Sandbox::new("mcp-ping");
    let (mut client, shared) = with_a_shared_directory(&sandbox);

    let first = client.ask_tool("exec", &format!(r#"{{"command":"touch {0}/running; until test -e {0}/go; do sleep 0.05; done; echo one >> list.txt"}}"#, shared.display()));
    wait_for(&shared.join("running"), &client);
    let second = client.ask_tool("exec", r#"{"command":"echo two >> list.txt"}"#);
    let third = client.ask_tool("exec", r#"{"command":"cat list.txt"}"#);
    let ping = client.ask("ping", "{}");

    // The command is still waiting, and the ping has its answer.
    assert_eq!(
        client.answer(ping).to_string(),
        format!(r#"{{"jsonrpc":"2.0","id":{ping},"result":{{}}}}"#)
    );
    fs::write(shared.join("go"), "").unwrap();
    assert!(reply_of(&client.answer(first))
        .text
        .contains("step 1 exited 0"));
    assert!(reply_of(&client.answer(second))
        .text
        .contains("step 2 exited 0"));
    assert!(reply_of(&client.answer(third))
        .text
        .starts_with("one\ntwo\n"));
}

#[test]
fn what_the_server_cannot_do_is_said_in_the_way_the_protocol_has_for_it() {
    let sandbox = Sandbox::new("mcp-wrong");
    let mut client = Client::start(&sandbox, &[]);

    // A tool that is not there and a method that is not there are errors of the protocol.
    assert_eq!(
        client.refused("tools/call", r#"{"name":"rm","arguments":{}}"#),
        (-32602, "there is no tool `rm`".into())
    );
    assert_eq!(
        client.refused("tools/call", "{}"),
        (-32602, "a call needs the name of a tool".into())
    );
    assert_eq!(
        client.refused("resources/list", "{}"),
        (-32601, "pirca has no method resources/list".into())
    );

    // Arguments that are wrong are an answer of the tool, which the agent reads and corrects.
    assert_eq!(
        client.call("goto", "{}"),
        Reply {
            text: "`goto` needs the argument `step`: The number of the step.\n".into(),
            failed: true
        }
    );
    assert_eq!(
        client.call("exec", r#"{"command":"true","cwd":"/"}"#),
        Reply {
            text: "`exec` has no argument `cwd`. It takes command, timeout_seconds, atomic.\n"
                .into(),
            failed: true
        }
    );
    // So is a command that cannot be one. No workspace stays open for it.
    assert_eq!(
        client.call("exec", r#"{"command":"  "}"#),
        Reply {
            text: "`command` is empty, so there is nothing to run\n".into(),
            failed: true
        }
    );
    assert_eq!(client.call("exec", r#"{"command":"echo a\u0000b"}"#), Reply { text: "the command holds a NUL character, and no program can be given one in its arguments\n".into(), failed: true });
    // So is a tool that has nothing to work on.
    let nothing = client.call("status", "{}");
    assert_eq!(nothing, Reply { text: "No workspace is open. Nothing has run yet, or the last workspace was committed or discarded. `exec` opens one.\n".into(), failed: true });
    assert_eq!(client.call("undo", "{}"), nothing);

    // A line that is not a message is answered without an id, and the server reads on.
    client.send("{not json");
    let answer = client.next().unwrap();
    assert_eq!(answer.get("id"), None, "{answer}");
    assert_eq!(error_of(&answer).0, -32700);
    client.send(r#"[{"jsonrpc":"2.0","id":90,"method":"ping"}]"#);
    assert_eq!(
        error_of(&client.next().unwrap()),
        (
            -32600,
            "pirca takes one message per line, and this line is a batch of them".into()
        )
    );
    client.send(r#"{"jsonrpc":"2.0","id":null,"method":"tools/list"}"#);
    assert_eq!(
        error_of(&client.next().unwrap()),
        (
            -32600,
            "the id of a request must be a string or a whole number".into()
        )
    );

    // Notifications and answers get no answer, whatever they are. An id can be a string.
    client.send(r#"{"jsonrpc":"2.0","method":"notifications/something/new","params":{}}"#);
    client.send(r#"{"jsonrpc":"2.0","id":5,"result":{}}"#);
    client.send(r#"{"jsonrpc":"2.0","id":"abc","method":"tools/list"}"#);
    let listed = client.next().unwrap();
    assert_eq!(
        listed.get("id").and_then(Json::as_str),
        Some("abc"),
        "{listed}"
    );
    assert_eq!(client.close().0, Some(0));
}

#[test]
fn the_agent_ends_the_workspace_only_when_the_operator_allowed_it() {
    let sandbox = Sandbox::new("mcp-commit");
    sandbox.write("notes.txt", "first\n");
    let mut client = Client::start(&sandbox, &[]);
    client.run("echo second >> notes.txt");
    let (code, message) = client.refused("tools/call", r#"{"name":"commit","arguments":{}}"#);
    assert_eq!(code, -32602);
    assert_eq!(message, "this server does not offer `commit`. It was started without --allow-commit, so only a person ends the workspace, from a terminal.");
    assert_eq!(sandbox.read("notes.txt"), "first\n");

    // The person commits, from a terminal. The agent's next command opens a new workspace
    // on what is now there, and its work goes on.
    assert!(sandbox.ok(&["commit"]).starts_with("committed step 1"));
    assert_eq!(sandbox.read("notes.txt"), "first\nsecond\n");
    assert!(
        client.call("status", "{}").failed,
        "between the two there is no workspace"
    );
    assert!(client
        .run("echo third >> notes.txt; cat notes.txt")
        .starts_with("first\nsecond\nthird\n[pirca: step 1 exited 0"));
    let (_, said) = client.close();
    assert_eq!(said.matches("opened a workspace on").count(), 2, "{said}");
    sandbox.ok(&["discard"]);

    let mut client = Client::start(&sandbox, &["--allow-commit"]);
    let hello = client.request("initialize", HELLO);
    assert!(hello
        .get("instructions")
        .and_then(Json::as_str)
        .unwrap()
        .contains("until the workspace is committed, which `commit` does"));
    let tools = client.request("tools/list", "{}");
    let offered = names(&tools);
    assert_eq!(offered[offered.len() - 2..], ["commit", "discard"]);
    let commit = tools.get("tools").and_then(Json::as_array).unwrap()[offered.len() - 2]
        .get("annotations")
        .unwrap()
        .to_string();
    assert!(commit.contains(r#""destructiveHint":true"#), "{commit}");

    client.run("echo fourth >> notes.txt");
    let committed = client.ok("commit", "{}");
    assert!(
        committed.starts_with("committed step 1: wrote 1 path (1 modified) to "),
        "{committed}"
    );
    assert_eq!(sandbox.read("notes.txt"), "first\nsecond\nfourth\n");
    client.run("echo fifth >> notes.txt");
    assert!(client
        .ok("discard", "{}")
        .starts_with("discarded 1 step on "));
    assert_eq!(sandbox.read("notes.txt"), "first\nsecond\nfourth\n");
}

#[test]
fn what_the_operator_let_commands_reach_holds_for_every_call() {
    let sandbox = Sandbox::new("mcp-policy");
    let (mut client, shared) = with_a_shared_directory(&sandbox);

    // The second call finds the workspace that the first one opened. It asks for the same
    // shared directory again, and that is no reason to refuse it.
    client.run(&format!("echo one > {}/one", shared.display()));
    client.run(&format!("echo two > {}/two", shared.display()));
    assert_eq!(
        fs::read_to_string(shared.join("two")).unwrap(),
        "two\n",
        "a shared directory is written for real"
    );

    let hello = client.request("initialize", HELLO);
    assert!(hello.get("instructions").and_then(Json::as_str).unwrap().contains("The operator shared some directories outside of the workspace with them, and those are written for real."));
    let tools = client.request("tools/list", "{}");
    let exec = tools.get("tools").and_then(Json::as_array).unwrap()[0]
        .get("annotations")
        .unwrap()
        .to_string();
    assert!(
        exec.contains(r#""destructiveHint":true"#) && exec.contains(r#""openWorldHint":false"#),
        "a command can now change what cannot be taken back: {exec}"
    );
    drop(client);

    // A server that asks for more than the open workspace gives is refused, call by call.
    let other = sandbox.beside("other");
    fs::create_dir_all(&other).unwrap();
    let mut client = Client::start(&sandbox, &["--share", other.to_str().unwrap()]);
    let refused = client.call("exec", r#"{"command":"true"}"#);
    assert!(
        refused.failed && refused.text.contains("its policy was fixed when it opened"),
        "{}",
        refused.text
    );
}

#[test]
fn a_workspace_opened_for_a_command_that_could_not_run_is_closed_again() {
    let sandbox = Sandbox::new("mcp-empty");
    let mut client = Client::start(&sandbox, &["--head", "nowhere"]);
    let refused = client.call("exec", r#"{"command":"true"}"#);
    assert!(
        refused.failed && refused.text.contains("nowhere"),
        "{}",
        refused.text
    );
    assert!(
        sandbox.ok(&["ls"]).starts_with("no open workspaces"),
        "an empty workspace that nobody asked for is not left behind"
    );
    assert_eq!(client.said(), format!("pirca: opened a workspace on {0}\npirca: nothing ran, so the workspace on {0} was closed again.\n", sandbox.root.display()));
    assert_eq!(client.close().0, Some(0));
}

#[test]
fn a_client_that_closes_its_end_still_gets_every_answer() {
    let sandbox = Sandbox::new("mcp-eof");
    let mut client = Client::start(&sandbox, &[]);
    // Everything is sent at once and the client's end is closed, as `printf ... | pirca mcp`
    // does. The end of the input arrives while the first command is still being set up.
    let first = client.ask_tool(
        "exec",
        r#"{"command":"sleep 1; echo slow > slow.txt; echo done"}"#,
    );
    let second = client.ask_tool("status", "{}");
    drop(client.to_server.take());
    assert!(reply_of(&client.answer(first))
        .text
        .starts_with("done\n[pirca: step 1 exited 0"));
    assert!(reply_of(&client.answer(second)).text.contains("A slow.txt"));
    assert_eq!(client.next(), None);
    assert_eq!(client.wait(), Some(0));
}

#[test]
fn a_server_that_is_told_to_stop_records_the_running_step_first() {
    let sandbox = Sandbox::new("mcp-term");
    let (mut client, shared) = with_a_shared_directory(&sandbox);
    let running = client.ask_tool(
        "exec",
        &format!(
            r#"{{"command":"echo kept > kept.txt; touch {}/running; sleep 300"}}"#,
            shared.display()
        ),
    );
    wait_for(&shared.join("running"), &client);
    assert!(Command::new("kill")
        .args(["-TERM", &client.server.id().to_string()])
        .status()
        .unwrap()
        .success());

    let stopped = reply_of(&client.answer(running));
    assert!(
        stopped.failed && stopped.text.contains("step 1 interrupted by signal 15"),
        "{}",
        stopped.text
    );
    assert_eq!(
        client.next(),
        None,
        "the server leaves, it does not go on to serve"
    );
    assert_eq!(client.wait(), Some(128 + 15));
    assert!(sandbox.ok(&["log"]).contains("interrupted by signal 15"));
    assert_eq!(sandbox.ok(&["diff", "--summary"]), "A kept.txt  5 B\n");
}

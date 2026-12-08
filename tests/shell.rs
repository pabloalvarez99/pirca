//! `pirca shell`, driven the two ways it is used: by a script on standard input, and by a
//! person at a terminal. The second kind runs the built binary on a pseudo terminal, sends
//! the bytes that keys send, and reads the screen.

mod support;

use std::io::Write;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;
use support::pty::Terminal;
use support::{text, Sandbox};

/// Runs `pirca shell` in `dir` with `lines` on its standard input.
fn script(sandbox: &Sandbox, dir: &Path, lines: &str) -> Output {
    let root = sandbox.root.to_str().unwrap();
    let mut child = sandbox
        .command(&["shell", "--root", root, "--timeout", "300"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(lines.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn lines_from_a_pipe_run_as_steps_and_carry_their_directory_and_variables() {
    let sandbox = Sandbox::new("shell-script");
    sandbox.write("src/lib.rs", "pub fn f() {}\n");
    let output = script(
        &sandbox,
        &sandbox.root,
        "echo one > new.txt\n\
         cd src\n\
         export GREETING='hello there'\n\
         echo \"$GREETING from $(basename \"$PWD\")\"\n\
         cat <<END\n\
         a here-document, $GREETING\n\
         END\n\
         echo first \\\n\
         second\n\
         ls ../new.txt\n",
    );
    assert!(
        output.status.success(),
        "{}{}",
        text(&output.stdout),
        text(&output.stderr)
    );
    assert_eq!(
        text(&output.stdout),
        "hello there from src\na here-document, hello there\nfirst second\n../new.txt\n"
    );
    assert!(
        !sandbox.root.join("new.txt").exists(),
        "nothing reaches the real directory"
    );
    assert!(
        text(&output.stderr).contains("stays open, with 7 steps"),
        "{}",
        text(&output.stderr)
    );
    // Each line is a step with its output kept, like any `exec`.
    assert_eq!(sandbox.ok(&["output", "4"]), "hello there from src\n");
    sandbox.ok(&["discard"]);
}

#[test]
fn pirca_commands_in_a_script_act_on_the_shells_workspace() {
    let sandbox = Sandbox::new("shell-commands");
    sandbox.write("keep.txt", "old\n");
    let output = script(
        &sandbox,
        &sandbox.root,
        "echo new > keep.txt\n\
         mkdir sub && cd sub\n\
         rm ../keep.txt\n\
         :undo\n\
         echo here > note.txt\n\
         :diff --summary note.txt\n\
         :fork other\n\
         :head other\n\
         echo forked > forked.txt\n\
         :head main\n\
         :commit\n\
         echo never runs\n",
    );
    let (out, err) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "{out}{err}");
    assert!(out.contains("main moved from step 3 to step 2."), "{out}");
    // A path given to a pirca command is read from the directory the shell is in.
    assert!(
        out.contains("A sub/note.txt") && !out.contains("keep.txt  "),
        "{out}"
    );
    assert!(
        out.contains("`:head other` switches this shell to it."),
        "{out}"
    );
    assert!(
        out.contains("this shell is on head other now, at step 4."),
        "{out}"
    );
    assert!(out.contains("committed step 4"), "{out}");
    assert!(
        !out.contains("never runs"),
        "the shell ends with its workspace\n{out}"
    );
    assert_eq!(sandbox.read("keep.txt"), "new\n");
    assert_eq!(sandbox.read("sub/note.txt"), "here\n");
    assert!(
        !sandbox.root.join("sub/forked.txt").exists(),
        "the other head was not the one committed"
    );
    assert!(sandbox.ok(&["ls"]).contains("no open workspaces"));
}

#[test]
fn the_shell_exits_with_the_status_of_its_last_line() {
    let sandbox = Sandbox::new("shell-status");
    assert_eq!(
        script(&sandbox, &sandbox.root, "true\nsh -c 'exit 7'\n")
            .status
            .code(),
        Some(7)
    );
    // `exit` alone leaves the shell, and what follows it does not run.
    let output = script(&sandbox, &sandbox.root, "echo before\nexit 3\necho after\n");
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(text(&output.stdout), "before\n");
    // A pirca command that fails says why, and the script goes on.
    let output = script(
        &sandbox,
        &sandbox.root,
        ":goto 99\n:nonsense\n:run ls\necho still here\n",
    );
    let err = text(&output.stderr);
    assert!(
        err.contains("there is no `:nonsense`") && err.contains("`run` is for the command line"),
        "{err}"
    );
    assert_eq!(text(&output.stdout), "still here\n");
    assert!(output.status.success());
    sandbox.ok(&["discard"]);
}

#[test]
fn a_shell_in_which_nothing_ran_leaves_no_workspace_behind() {
    let sandbox = Sandbox::new("shell-empty");
    let output = script(&sandbox, &sandbox.root, "\n   \n");
    assert!(output.status.success());
    assert!(
        text(&output.stderr).contains("nothing ran, so the workspace"),
        "{}",
        text(&output.stderr)
    );
    assert!(sandbox.ok(&["ls"]).contains("no open workspaces"));
    // A workspace that was already open is left as it was.
    sandbox.step_ok("echo kept > kept.txt");
    script(&sandbox, &sandbox.root, "");
    assert!(sandbox.ok(&["status"]).contains("A kept.txt"));
    sandbox.ok(&["discard"]);
}

#[test]
fn the_first_line_runs_where_pirca_was_started() {
    let sandbox = Sandbox::new("shell-start");
    sandbox.write("deep/down/here.txt", "found\n");
    let output = script(
        &sandbox,
        &sandbox.root.join("deep/down"),
        "cat here.txt\ncd ..\n",
    );
    assert_eq!(text(&output.stdout), "found\n", "{}", text(&output.stderr));
    // After that, a line starts where the one before it ended, wherever pirca is started.
    let output = script(&sandbox, &sandbox.root, "basename \"$PWD\"\n");
    assert_eq!(text(&output.stdout), "deep\n", "{}", text(&output.stderr));
    sandbox.ok(&["discard"]);
}

// ───────────────────────────── at a terminal ─────────────────────────────

const UP: &str = "\x1b[A";
const LEFT: &str = "\x1b[D";

fn terminal(sandbox: &Sandbox, cols: u16) -> Terminal {
    let mut command = sandbox.command(&["shell", "--root", "."]);
    command.env("TERM", "xterm-256color").env_remove("NO_COLOR");
    Terminal::spawn(command, cols, 30)
}

/// Waits until one row of the screen is exactly `row`.
fn wait_for_row(terminal: &mut Terminal, row: &str) {
    terminal.wait(&format!("a row that reads {row:?}"), |vt| {
        vt.lines().iter().any(|line| line == row)
    });
}

#[test]
fn a_person_types_lines_sees_what_they_changed_and_takes_them_back() {
    let sandbox = Sandbox::new("shell-person");
    let mut terminal = terminal(&sandbox, 100);
    terminal.wait_for_line("pirca:0 $ ");
    terminal.send("echo hello > new.txt\r");
    terminal.wait_for("[step 1: wrote 1 file]");
    terminal.wait_for_line("pirca:1 $ ");
    assert!(
        !sandbox.root.join("new.txt").exists(),
        "the real directory is untouched"
    );

    terminal.send("mkdir sub; cd sub\r");
    terminal.wait_for_line("pirca:2 sub $ ");
    terminal.send("cat ../new.txt; false\r");
    wait_for_row(&mut terminal, "hello");
    terminal.wait_for("[step 3: exited 1]");
    terminal.wait_for_line("pirca:3 sub $ ");

    // Undo takes the shell back along with the files: the directory it was in is gone.
    terminal.send(":undo 2\r");
    terminal.wait_for("main moved from step 3 to step 1.");
    terminal.wait_for_line("pirca:1 $ ");
    terminal.send(":fork try\r");
    terminal.wait_for("head try created at step 1.");
    terminal.wait_for_line("pirca:1 $ ");
    terminal.send(":head try\r");
    terminal.wait_for_line("pirca@try:1 $ ");

    // Ctrl-D on an empty line leaves, and says what stays behind.
    terminal.send("\x04");
    let (status, screen) = terminal.finish();
    assert!(status.success(), "{screen}");
    // The terminal breaks the sentence where its row ends.
    assert!(
        screen
            .replace('\n', "")
            .contains("stays open, with 3 steps"),
        "{screen}"
    );
    assert!(sandbox.ok(&["status"]).contains("A new.txt"));
    sandbox.ok(&["discard"]);
}

#[test]
fn editing_history_and_completion_work_on_a_real_terminal() {
    let sandbox = Sandbox::new("shell-keys");
    sandbox.write("real-file.txt", "real\n");
    let mut terminal = terminal(&sandbox, 100);
    terminal.wait_for_line("pirca:0 $ ");

    // Move back over what was typed and insert there.
    terminal.send(&format!("echo abc{LEFT}{LEFT}{LEFT}X"));
    terminal.wait("the cursor before `abc`", |vt| {
        vt.cursor().1 == "pirca:0 $ echo X".len()
    });
    terminal.send("\r");
    wait_for_row(&mut terminal, "Xabc");
    terminal.wait_for_line("pirca:1 $ ");

    // Tab offers the files of the transaction: one that exists only there, and not one
    // that the transaction deleted.
    terminal.send("echo x > transaction-only.txt; rm real-file.txt\r");
    terminal.wait_for_line("pirca:2 $ ");
    terminal.send("cat tran\t");
    terminal.wait_for_line("pirca:2 $ cat transaction-only.txt ");
    terminal.send("\x15cat re\t");
    terminal.settle(Duration::from_millis(500));
    terminal.wait_for_line("pirca:2 $ cat re");
    terminal.send("\x15");

    // Two candidates: Tab goes as far as they agree, and a second Tab lists them.
    terminal.send("touch notes-a.md notes-b.md\r");
    terminal.wait_for_line("pirca:3 $ ");
    terminal.send("ls no\t");
    terminal.wait_for_line("pirca:3 $ ls notes-");
    terminal.send("\t");
    wait_for_row(&mut terminal, "notes-a.md  notes-b.md");
    terminal.wait_for_line("pirca:3 $ ls notes-");
    terminal.send("\x15");

    // The arrow brings back the last line, and Ctrl-R finds an older one by a part of it.
    terminal.send(UP);
    terminal.wait_for_line("pirca:3 $ touch notes-a.md notes-b.md");
    terminal.send("\x15\x12Xab");
    terminal.wait_for_line("(search 'Xab') echo Xabc");
    terminal.send("\r");
    terminal.wait_for_line("pirca:4 $ ");

    // The history is kept for the next shell.
    terminal.send("\x04");
    assert!(terminal.finish().0.success());
    let history = std::fs::read_to_string(sandbox.store.join("history")).unwrap();
    assert_eq!(
        history.lines().collect::<Vec<_>>(),
        [
            "\"echo Xabc\"",
            "\"echo x > transaction-only.txt; rm real-file.txt\"",
            "\"touch notes-a.md notes-b.md\"",
            "\"echo Xabc\""
        ]
    );
    sandbox.ok(&["discard"]);
}

#[test]
fn ctrl_c_stops_the_command_or_gives_up_the_line_and_the_shell_goes_on() {
    let sandbox = Sandbox::new("shell-interrupt");
    let mut terminal = terminal(&sandbox, 100);
    terminal.wait_for_line("pirca:0 $ ");
    // The key is pressed the moment the line prints, which is while the shell in the jail
    // starts `sleep`. A shell that catches SIGINT loses the key there.
    terminal.send("echo started; sleep 300\r");
    wait_for_row(&mut terminal, "started");
    terminal.send("\x03");
    terminal.wait_for("[step 1: killed by signal 2]");
    terminal.wait_for_line("pirca:1 $ ");

    terminal.send("half a line");
    terminal.wait_for_line("pirca:1 $ half a line");
    terminal.send("\x03");
    wait_for_row(&mut terminal, "pirca:1 $ half a line^C");
    terminal.wait_for_line("pirca:1 $ ");

    terminal.send("echo still alive\r");
    wait_for_row(&mut terminal, "still alive");
    terminal.wait_for_line("pirca:2 $ ");
    terminal.send("exit 5\r");
    assert_eq!(terminal.finish().0.code(), Some(5));
    sandbox.ok(&["discard"]);
}

#[test]
fn ctrl_c_while_the_jail_is_still_being_built_is_not_lost() {
    let sandbox = Sandbox::new("shell-early");
    let mut command = sandbox.command(&["run", "--root", ".", "--", "sleep", "987"]);
    command.env("TERM", "xterm-256color");
    let mut terminal = Terminal::spawn(command, 100, 30);
    // pirca's first child is the jail's init process. The moment it exists, the jail is
    // being built, and there is no command yet for the terminal to send the signal to.
    let children = format!("/proc/{0}/task/{0}/children", terminal.pid());
    let started = std::time::Instant::now();
    while std::fs::read_to_string(&children).map_or(true, |children| children.trim().is_empty()) {
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "the jail never appeared\n{}",
            terminal.picture()
        );
        std::thread::yield_now();
    }
    terminal.send("\x03");
    // That the program ends at all is the test: `sleep` would hold it for a quarter of an hour.
    let (status, screen) = terminal.finish();
    assert_eq!(status.code(), Some(130), "{screen}");
    assert!(sandbox.ok(&["log"]).contains("killed by signal 2"));
    // The jail was killed half built. The next one is built over what it left.
    assert_eq!(sandbox.step_ok("echo built again"), "built again\n");
    sandbox.ok(&["discard"]);
}

#[test]
fn what_a_command_printed_is_never_drawn_over() {
    let sandbox = Sandbox::new("shell-partial");
    let mut terminal = terminal(&sandbox, 60);
    terminal.wait_for_line("pirca:0 $ ");
    // No line break at the end. The prompt starts on the next row, and a mark says why.
    terminal.send("printf 'no line break'\r");
    terminal.wait_for_line("pirca:1 $ ");
    assert!(
        terminal
            .vt
            .lines()
            .iter()
            .any(|line| line == "no line break%"),
        "{}",
        terminal.picture()
    );
    // With one, there is no mark and no empty row.
    terminal.send("echo complete\r");
    terminal.wait_for_line("pirca:2 $ ");
    let lines = terminal.vt.lines();
    let at = lines
        .iter()
        .position(|line| line == "complete")
        .unwrap_or_else(|| panic!("{}", terminal.picture()));
    assert_eq!(lines[at + 1], "pirca:2 $", "{}", terminal.picture());
    terminal.send("\x04");
    terminal.finish();
    sandbox.ok(&["discard"]);
}

#[test]
fn pasted_text_and_open_quotes_wait_for_enter() {
    let sandbox = Sandbox::new("shell-paste");
    let mut terminal = terminal(&sandbox, 100);
    terminal.wait_for_line("pirca:0 $ ");
    // A paste holds line breaks. None of them runs anything.
    terminal.send("\x1b[200~echo one\necho two\x1b[201~");
    terminal.wait_for_line("> echo two");
    terminal.settle(Duration::from_millis(500));
    assert!(
        !terminal.vt.lines().iter().any(|line| line == "one"),
        "{}",
        terminal.picture()
    );
    terminal.send("\r");
    wait_for_row(&mut terminal, "one");
    wait_for_row(&mut terminal, "two");
    terminal.wait_for_line("pirca:1 $ ");

    // Enter inside an open quote goes on to the next line.
    terminal.send("echo \"first\r");
    terminal.wait_for_line("> ");
    terminal.send("second\"\r");
    wait_for_row(&mut terminal, "first");
    wait_for_row(&mut terminal, "second");
    terminal.wait_for_line("pirca:2 $ ");
    terminal.send("\x04");
    terminal.finish();
    assert!(sandbox.ok(&["log"]).contains("echo one echo two"));
    sandbox.ok(&["discard"]);
}

#[test]
fn a_line_longer_than_the_terminal_wraps_and_stays_editable() {
    let sandbox = Sandbox::new("shell-narrow");
    let mut terminal = terminal(&sandbox, 20);
    terminal.wait_for_line("pirca:0 $ ");
    terminal.send("echo aaaaaaaaaabbbbbbbbbb");
    terminal.wait_for_line("aaaaabbbbbbbbbb");
    let first = terminal.vt.cursor().0 - 1;
    assert_eq!(
        terminal.vt.lines()[first],
        "pirca:0 $ echo aaaaa",
        "{}",
        terminal.picture()
    );
    // Insert at the start. Everything after it moves, across the row boundary.
    terminal.send("\x01X=1 ");
    terminal.wait("the cursor after the inserted text", |vt| {
        vt.cursor() == (first, "pirca:0 $ X=1 ".len())
    });
    assert_eq!(
        terminal.vt.lines()[first..first + 2],
        ["pirca:0 $ X=1 echo a", "aaaaaaaaabbbbbbbbbb"],
        "{}",
        terminal.picture()
    );
    terminal.send("\r");
    wait_for_row(&mut terminal, "aaaaaaaaaabbbbbbbbbb");
    terminal.wait_for_line("pirca:1 $ ");
    terminal.send("\x04");
    terminal.finish();
    sandbox.ok(&["discard"]);
}

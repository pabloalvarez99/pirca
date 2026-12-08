//! What the jail refuses and what it must not get in the way of, seen from inside it.

mod support;

use std::fs;
use support::pty::Terminal;
use support::{text, Sandbox};

/// True when the kernel of this machine has the Landlock that pirca's second fence needs.
fn has_second_fence(sandbox: &Sandbox) -> bool {
    sandbox.ok(&["policy"]).contains("\nlandlock     version ")
}

#[test]
fn a_read_only_path_is_not_written_even_when_its_mount_would_let_it() {
    let mut sandbox = Sandbox::new("fence");
    let kept = sandbox.beside("kept");
    fs::create_dir(&kept).unwrap();
    fs::write(kept.join("file"), "as it was\n").unwrap();
    let dir = kept.to_str().unwrap();
    let attempts = format!("echo changed > {dir}/file; echo new > {dir}/new; rm {dir}/file; mv {dir}/file {dir}/moved; mkdir {dir}/made; ln -s file {dir}/link; true");
    let run = |sandbox: &Sandbox| text(&sandbox.pirca(&["run", "--root", ".", "--ro", dir, "--", "sh", "-c", &attempts]).stderr);
    let is_as_it_was = || fs::read_dir(&kept).unwrap().count() == 1 && fs::read_to_string(kept.join("file")).unwrap() == "as it was\n";

    // The mount says no first.
    let said = run(&sandbox);
    assert_eq!(said.matches("Read-only file system").count(), 6, "{said}");
    assert!(is_as_it_was());
    if !has_second_fence(&sandbox) {
        eprintln!("not checked: this kernel has no Landlock for a second fence");
        return;
    }

    // pirca makes the mistake of leaving the mount writable, and the answer is still no.
    sandbox.ok(&["discard"]);
    sandbox.env.push(("PIRCA_FAULT", "binds-lose-read-only".into()));
    let said = run(&sandbox);
    assert_eq!((said.matches("Permission denied").count(), said.matches("Read-only file system").count()), (6, 0), "{said}");
    assert!(is_as_it_was());
}

#[test]
fn the_second_fence_leaves_alone_what_commands_do() {
    let sandbox = Sandbox::new("fence-free");
    sandbox.write("a.txt", "a\n");
    let script = r#"
        said() { echo "$1 $?"; }
        mkdir -p one two && echo x > one/x && mv one/x two/x;      said "move between directories"
        ln two/x two/hard && ln -s x two/soft && mkfifo two/fifo;   said "link"
        truncate -s 0 a.txt && rm -r one two;                        said "truncate and remove"
        echo x > /tmp/t && echo x > ~/h && echo x > /dev/shm/s;      said "tmp, home and shm"
        echo x > /dev/null && head -c 1 /dev/urandom > /dev/zero;    said "devices"
        echo 900 > /proc/self/oom_score_adj;                         said "proc"
        echo "by its other name" > /dev/stderr;                      said "the error stream"
    "#;
    // The error stream of the command is a file outside the jail's view.
    let errors = sandbox.beside("errors.txt");
    let output = sandbox.command(&["run", "--root", ".", "--", "sh", "-c", script]).stderr(fs::File::create(&errors).unwrap()).output().unwrap();
    let expected = ["move between directories", "link", "truncate and remove", "tmp, home and shm", "devices", "proc", "the error stream"].map(|what| format!("{what} 0\n")).concat();
    assert_eq!(text(&output.stdout), expected, "{}", fs::read_to_string(&errors).unwrap());
    assert!(fs::read_to_string(&errors).unwrap().contains("by its other name\n"));

    // And /dev holds devices, not files. Without the second fence it is a place to write.
    let made = sandbox.step_ok("echo x > /dev/made 2>/dev/null; echo $?");
    assert_eq!(made, if has_second_fence(&sandbox) { "1\n" } else { "0\n" });
}

#[test]
fn a_command_can_write_to_the_terminal_by_name() {
    let sandbox = Sandbox::new("fence-tty");
    let script = "echo through-stderr > /dev/stderr && echo through-tty > /dev/tty && echo status-$?";
    let terminal = Terminal::spawn(sandbox.command(&["run", "--root", ".", "--", "sh", "-c", script]), 100, 24);
    let (status, screen) = terminal.finish();
    assert!(status.success(), "{screen}");
    for line in ["through-stderr", "through-tty", "status-0"] {
        assert!(screen.lines().any(|shown| shown.trim_end() == line), "{line} is missing:\n{screen}");
    }
}

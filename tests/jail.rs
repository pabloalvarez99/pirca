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
    let run = |sandbox: &Sandbox| {
        text(
            &sandbox
                .pirca(&[
                    "run", "--root", ".", "--ro", dir, "--", "sh", "-c", &attempts,
                ])
                .stderr,
        )
    };
    let is_as_it_was = || {
        fs::read_dir(&kept).unwrap().count() == 1
            && fs::read_to_string(kept.join("file")).unwrap() == "as it was\n"
    };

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
    sandbox
        .env
        .push(("PIRCA_FAULT", "binds-lose-read-only".into()));
    let said = run(&sandbox);
    assert_eq!(
        (
            said.matches("Permission denied").count(),
            said.matches("Read-only file system").count()
        ),
        (6, 0),
        "{said}"
    );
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
    let output = sandbox
        .command(&["run", "--root", ".", "--", "sh", "-c", script])
        .stderr(fs::File::create(&errors).unwrap())
        .output()
        .unwrap();
    let expected = [
        "move between directories",
        "link",
        "truncate and remove",
        "tmp, home and shm",
        "devices",
        "proc",
        "the error stream",
    ]
    .map(|what| format!("{what} 0\n"))
    .concat();
    assert_eq!(
        text(&output.stdout),
        expected,
        "{}",
        fs::read_to_string(&errors).unwrap()
    );
    assert!(fs::read_to_string(&errors)
        .unwrap()
        .contains("by its other name\n"));

    // And /dev holds devices, not files. Without the second fence it is a place to write.
    // The status of a redirection that fails is the shell's own choice, 1 in bash and 2 in
    // dash, so the script says in words which way it went.
    let made = sandbox.step_ok("{ echo x > /dev/made; } 2>/dev/null && echo made || echo refused");
    assert_eq!(
        made,
        if has_second_fence(&sandbox) {
            "refused\n"
        } else {
            "made\n"
        }
    );
}

#[test]
fn a_command_can_write_to_the_terminal_by_name() {
    let sandbox = Sandbox::new("fence-tty");
    let script =
        "echo through-stderr > /dev/stderr && echo through-tty > /dev/tty && echo status-$?";
    let terminal = Terminal::spawn(
        sandbox.command(&["run", "--root", ".", "--", "sh", "-c", script]),
        100,
        24,
    );
    let (status, screen) = terminal.finish();
    assert!(status.success(), "{screen}");
    for line in ["through-stderr", "through-tty", "status-0"] {
        assert!(
            screen.lines().any(|shown| shown.trim_end() == line),
            "{line} is missing:\n{screen}"
        );
    }
}

#[test]
fn selftest_tries_what_a_jail_refuses_and_leaves_nothing_behind() {
    let sandbox = Sandbox::new("selftest");
    let output = sandbox.pirca(&["selftest"]);
    let said = text(&output.stdout);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{said}{}",
        text(&output.stderr)
    );
    // Nothing is marked NO, and the lines that are there cover every part of the jail.
    assert!(!said.contains("\n  NO  "), "{said}");
    for line in [
        "  ok  a file next to the root directory",
        "  ok  the home directory",
        "  ok  the network",
        "  ok  the kernel's settings in /proc",
        "  ok  the root directory",
        "  ok  capabilities",
        "  ok  the open files of the jail's init",
        "  ok  the filter",
        "  ok  changing the mount table",
        "  ok  the kernel's log",
        "  ok  a user namespace inside the jail",
        "  ok  a process it left running",
    ] {
        assert!(
            said.contains(&format!("\n{line} ")),
            "{line:?} is missing:\n{said}"
        );
    }
    let held = said
        .lines()
        .filter(|line| line.starts_with("  ok  "))
        .count();
    assert!(said.contains(&format!("\nAll {held} held.\n")), "{said}");
    // A kernel that cannot fence abstract sockets says so, and does not call it held.
    let fenced = said
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .contains("no abstract socket made outside the jail is reached");
    let socket = said
        .lines()
        .find(|line| line.contains("an abstract socket made outside the jail"))
        .unwrap();
    assert_eq!(socket.starts_with("  ok  "), fenced, "{said}");
    assert_eq!(socket.starts_with("  --  "), !fenced, "{said}");

    // The workspaces it opened are gone, and so is the directory it made for them.
    assert_eq!(fs::read_dir(sandbox.store.join("ws")).unwrap().count(), 0);
    assert!(!sandbox.store.join("selftest").exists());
    assert_eq!(fs::read_dir(&sandbox.root).unwrap().count(), 0);
}

#[test]
fn the_parts_of_proc_that_speak_for_the_machine_are_covered() {
    let sandbox = Sandbox::new("proc");
    // Only root gets past the modes of these files, and this test does not run as root. So
    // it reads the mount table for what would stop root. `pirca selftest` run as root, which
    // the CI does, opens the files themselves.
    let mounts = sandbox.ok(&["exec", "--root", ".", "cat /proc/self/mountinfo"]);
    for covered in [
        "/proc/sys",
        "/proc/sysrq-trigger",
        "/proc/irq",
        "/proc/bus",
        "/proc/fs",
    ] {
        let options = mounts
            .lines()
            .map(|line| line.split(' ').collect::<Vec<_>>())
            .find(|fields| fields.get(4) == Some(&covered))
            .map(|fields| fields[5].to_string());
        assert!(
            options
                .as_deref()
                .is_some_and(|options| options.split(',').any(|option| option == "ro")),
            "{covered} is not mounted read-only:\n{mounts}"
        );
    }
    // The names of the keys in the caller's keyrings are not for a command to read.
    assert_eq!(
        sandbox
            .ok(&["exec", "wc -c < /proc/keys; cat /proc/timer_list | wc -c"])
            .lines()
            .take(2)
            .collect::<Vec<_>>(),
        ["0", "0"]
    );
    // What a process says about itself can still be written.
    sandbox.ok(&[
        "exec",
        "echo 300 > /proc/self/oom_score_adj && test \"$(cat /proc/self/oom_score_adj)\" = 300",
    ]);
}

#[test]
fn nothing_of_the_assembly_is_left_in_the_root_a_command_gets() {
    let sandbox = Sandbox::new("assembly");
    let seen = sandbox.ok(&[
        "exec",
        "--root",
        ".",
        "ls -A /; echo ---; touch /new 2>&1; echo ---; cat /proc/self/mountinfo",
    ]);
    let parts: Vec<&str> = seen.split("---\n").collect();
    let [names, touched, mounts] = parts.as_slice() else {
        panic!("{seen}");
    };
    // While the root is built, the host's tree hangs in a directory of it. That directory is
    // gone when the command starts, and the top of the root cannot be written.
    assert!(!names.contains("pirca"), "{names}");
    assert!(touched.contains("Read-only file system"), "{touched}");
    let points: Vec<&str> = mounts
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .collect();
    assert!(
        !points.iter().any(|point| point.contains("pirca-assembly")),
        "{mounts}"
    );
    // One mount is the root. Nothing lies under it or over it.
    assert_eq!(
        points.iter().filter(|point| **point == "/").count(),
        1,
        "{mounts}"
    );
}

#[test]
fn a_command_of_root_has_no_capabilities_either() {
    let sandbox = Sandbox::new("selftest-root");
    // `unshare -r` runs pirca as uid 0 of a user namespace, which is how pirca finds itself
    // when root runs it, in a container for example.
    let mut as_root = std::process::Command::new("unshare");
    as_root
        .arg("-r")
        .arg(env!("CARGO_BIN_EXE_pirca"))
        .arg("selftest")
        .current_dir(&sandbox.root)
        .env("PIRCA_STORE", &sandbox.store)
        .env("HOME", &sandbox.home)
        .env_remove("PIRCA_FAULT");
    let Ok(output) = as_root.output() else {
        eprintln!("not checked: there is no `unshare` program here");
        return;
    };
    let said = text(&output.stdout);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{said}{}",
        text(&output.stderr)
    );
    assert!(
        said.contains("the caller's own (uid 0)") && said.contains("\n  ok  capabilities "),
        "{said}"
    );
}

/// Root's jail has one user, root, and a user namespace gives that user no power over what
/// belongs to others. So root's jail cannot enter a directory that another user owns and
/// has closed, and pirca says that this is why.
#[test]
fn root_is_told_what_its_jail_cannot_reach() {
    let sandbox = Sandbox::new("root-closed");
    // With `--map-auto` this test is root over a range of other users, as real root is, and
    // can give a directory to one of them. That takes subordinate ids, which not every
    // machine hands out.
    let as_root = || {
        let mut command = std::process::Command::new("unshare");
        command
            .args(["--user", "--map-root-user", "--map-auto"])
            .env("PIRCA_STORE", &sandbox.store)
            .env("HOME", &sandbox.home)
            .env_remove("PIRCA_FAULT");
        command
    };
    if !as_root()
        .arg("true")
        .output()
        .is_ok_and(|tried| tried.status.success())
    {
        eprintln!("not checked: `unshare --map-auto` cannot map other users here");
        return;
    }
    // The directory goes back to this test's user in the end, so that it can be removed.
    let script = r#"trap 'chown -R 0:0 "$1"' EXIT
mkdir -p "$1/app" && echo text > "$1/app/file.txt" && chown -R 1:1 "$1" && chmod 700 "$1" || exit 99
"$2" exec --root "$1/app" true"#;
    let closed = sandbox.beside("closed");
    let output = as_root()
        .args(["sh", "-c", script, "sh"])
        .arg(&closed)
        .arg(env!("CARGO_BIN_EXE_pirca"))
        .output()
        .unwrap();
    let said = text(&output.stderr);
    assert_eq!(output.status.code(), Some(125), "{said}");
    assert!(
        said.contains(&format!(
            "could not build the jail (overlay): {}/app: Permission denied",
            closed.display()
        )) && said.contains("\nRoot started pirca. The jail's one user is root,")
            && said.ends_with("\nThe command did not run.\n"),
        "{said}"
    );
    assert_eq!(
        fs::read_to_string(closed.join("app/file.txt")).unwrap(),
        "text\n"
    );
}

#[test]
fn selftest_says_so_when_the_jail_has_a_hole() {
    let mut sandbox = Sandbox::new("selftest-hole");
    // pirca starts the command without its system call filter, as a mistake in it would.
    sandbox.env.push(("PIRCA_FAULT", "no-filter".into()));
    let output = sandbox.pirca(&["selftest"]);
    let said = text(&output.stdout);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{said}{}",
        text(&output.stderr)
    );
    for line in [
        "  NO  the filter",
        "  NO  changing the mount table",
        "  NO  typing into the terminal",
        "  NO  a user namespace inside the jail",
    ] {
        assert!(
            said.contains(&format!("\n{line} ")),
            "{line:?} is missing:\n{said}"
        );
    }
    // What does not depend on the filter still holds.
    assert!(
        said.contains("\n  ok  a file next to the root directory "),
        "{said}"
    );
    assert!(
        said.contains(" did not hold. They are marked NO.\n"),
        "{said}"
    );
}

#[test]
fn the_half_of_selftest_that_runs_inside_refuses_to_run_anywhere_else() {
    let sandbox = Sandbox::new("selftest-inside");
    sandbox.write("kept.txt", "as it was\n");
    let said = sandbox.fails(&["selftest", "--inside", "jail", "/nowhere", "0:0"], 2);
    assert!(said.contains("Run `pirca selftest`"), "{said}");
    assert_eq!(sandbox.read("kept.txt"), "as it was\n");
    assert_eq!(fs::read_dir(&sandbox.root).unwrap().count(), 1);
}

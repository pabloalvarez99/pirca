//! pirca used the way a person or an agent uses it: through its command line.

mod support;

use std::fs;
use support::{text, Sandbox};

/// Lists a tree with the content of its files, to compare two states of a directory.
const LISTING: &str =
    "find . -mindepth 1 | LC_ALL=C sort; find . -type f -exec sha256sum {} + | LC_ALL=C sort";

#[test]
fn nothing_reaches_the_real_directory_until_commit() {
    let sandbox = Sandbox::new("commit");
    sandbox.write("src/main.rs", "fn main() {}\n");
    sandbox.write("old.txt", "to be deleted\n");

    let output =
        sandbox.step("echo 'pub fn f() {}' > src/lib.rs; echo changed >> src/main.rs; rm old.txt");
    assert!(
        text(&output.stderr).contains("step 1 exited 0"),
        "{}",
        text(&output.stderr)
    );
    assert!(
        text(&output.stderr).contains("wrote 2 files, deleted 1 path"),
        "{}",
        text(&output.stderr)
    );
    assert_eq!(sandbox.read("src/main.rs"), "fn main() {}\n");
    assert!(!sandbox.root.join("src/lib.rs").exists() && sandbox.root.join("old.txt").exists());

    // A second step sees what the first one left.
    assert_eq!(
        sandbox.step_ok("cat src/lib.rs; ls old.txt 2>/dev/null; true"),
        "pub fn f() {}\n"
    );
    let status = sandbox.ok(&["status"]);
    assert!(
        status.contains("A commit would write 3 paths (1 added, 1 modified, 1 deleted):"),
        "{status}"
    );
    assert!(status.contains("Nothing has been written"), "{status}");

    let committed = sandbox.ok(&["commit"]);
    assert!(
        committed
            .starts_with("committed step 2: wrote 3 paths (1 added, 1 modified, 1 deleted) to "),
        "{committed}"
    );
    assert_eq!(sandbox.read("src/main.rs"), "fn main() {}\nchanged\n");
    assert_eq!(sandbox.read("src/lib.rs"), "pub fn f() {}\n");
    assert!(!sandbox.root.join("old.txt").exists());
    assert!(sandbox
        .fails(&["status"], 125)
        .contains("no workspace is open"));
}

#[test]
fn undo_redo_and_goto_move_the_head_through_the_states() {
    let sandbox = Sandbox::new("undo");
    sandbox.write("a.txt", "zero\n");
    sandbox.step_ok("echo one > a.txt");
    sandbox.step_ok("echo two > a.txt; echo extra > b.txt");
    sandbox.step_ok("rm a.txt");

    assert!(sandbox.ok(&["undo"]).starts_with(
        "main moved from step 3 to step 2. A commit would write 2 paths (1 added, 1 modified)."
    ));
    assert_eq!(sandbox.step_ok("cat a.txt"), "two\n");
    // The `cat` above was step 4, on top of step 2. Two steps back from it is step 1.
    assert!(sandbox
        .ok(&["undo", "2"])
        .starts_with("main moved from step 4 to step 1."));
    assert_eq!(sandbox.step_ok("cat a.txt; ls"), "one\na.txt\n");
    assert!(sandbox
        .ok(&["goto", "3"])
        .contains("to step 3. A commit would write 2 paths (1 added, 1 deleted)."));
    assert_eq!(sandbox.step_ok("ls"), "b.txt\n");
    assert!(sandbox
        .ok(&["goto", "0"])
        .contains("A commit would write nothing."));
    assert_eq!(sandbox.step_ok("cat a.txt"), "zero\n");

    // Undo never deletes a state. The log of everything still holds all of them.
    assert!(sandbox
        .fails(&["undo", "9"], 2)
        .contains("cannot undo 9 steps"));
    let log = sandbox.ok(&["log", "--all"]);
    for command in ["echo one > a.txt", "rm a.txt", "cat a.txt"] {
        assert!(log.contains(command), "{log}");
    }
    assert_eq!(sandbox.read("a.txt"), "zero\n");
}

#[test]
fn redo_goes_forward_the_way_the_head_came_back() {
    let sandbox = Sandbox::new("redo");
    sandbox.step_ok("echo first > f.txt");
    sandbox.ok(&["undo"]);
    sandbox.step_ok("echo second > f.txt");
    sandbox.ok(&["undo"]);
    assert!(sandbox
        .ok(&["redo"])
        .starts_with("main moved from step 0 to step 2."));
    assert_eq!(sandbox.step_ok("cat f.txt"), "second\n");
    // The `cat` was step 3, and the head has not come back from anything after it.
    assert!(sandbox
        .fails(&["redo", "5"], 2)
        .contains("there is nothing to redo at step 3."));
    // `goto` to a step behind the head is a way back too, and `redo` follows it forward.
    sandbox.ok(&["goto", "0"]);
    assert!(sandbox
        .fails(&["redo", "5"], 2)
        .contains("cannot redo 5 steps: only 2 can be brought back at step 0"));
    assert!(sandbox
        .ok(&["redo", "2"])
        .starts_with("main moved from step 0 to step 3."));
}

#[test]
fn discard_leaves_the_directory_as_it_was() {
    let sandbox = Sandbox::new("discard");
    sandbox.write("keep/a.txt", "a\n");
    let before = sandbox.outside(&sandbox.root, LISTING);
    sandbox.step_ok("rm -rf keep; mkdir new; echo x > new/x; ln -s new link");
    assert!(sandbox.ok(&["discard"]).starts_with("discarded 1 step on "));
    assert_eq!(sandbox.outside(&sandbox.root, LISTING), before);
    assert!(sandbox.ok(&["ls"]).starts_with("no open workspaces"));
    assert_eq!(
        fs::read_dir(sandbox.store.join("closed")).unwrap().count(),
        1,
        "the journal of an ended workspace is kept"
    );
}

#[test]
fn the_exit_status_is_the_commands_unless_pirca_itself_failed() {
    let sandbox = Sandbox::new("status");
    assert_eq!(sandbox.step("exit 3").status.code(), Some(3));
    assert_eq!(sandbox.step("kill -TERM $$").status.code(), Some(128 + 15));
    assert_eq!(
        sandbox
            .pirca(&["run", "--timeout", "0.3", "--", "sleep", "30"])
            .status
            .code(),
        Some(124)
    );
    assert!(sandbox
        .fails(&["run", "--", "no-such-program-anywhere"], 127)
        .contains("command not found"));
    sandbox.write("data.txt", "not a program\n");
    assert!(sandbox
        .fails(&["run", "--", "./data.txt"], 126)
        .contains("cannot run"));
    assert!(sandbox
        .fails(&["frobnicate"], 2)
        .contains("there is no `pirca frobnicate`"));
    assert!(sandbox
        .fails(&["run", "--no-such-flag", "true"], 2)
        .contains("has no option"));
    assert!(sandbox
        .fails(&["goto", "99"], 2)
        .contains("there is no step 99"));
}

#[test]
fn atomic_keeps_nothing_from_a_command_that_failed() {
    let sandbox = Sandbox::new("atomic");
    let failed = sandbox.pirca(&[
        "run",
        "--root",
        ".",
        "--atomic",
        "--",
        "sh",
        "-c",
        "echo half > half.txt; exit 1",
    ]);
    assert_eq!(failed.status.code(), Some(1));
    assert!(
        text(&failed.stderr).contains("its changes were dropped (--atomic)"),
        "{}",
        text(&failed.stderr)
    );
    assert_eq!(sandbox.step_ok("ls"), "");
    let passed = sandbox.pirca(&[
        "run",
        "--atomic",
        "--",
        "sh",
        "-c",
        "echo whole > whole.txt",
    ]);
    assert!(
        text(&passed.stderr).contains("wrote 1 file"),
        "{}",
        text(&passed.stderr)
    );
    assert_eq!(sandbox.step_ok("ls"), "whole.txt\n");
}

#[test]
fn a_commit_refuses_to_write_over_what_changed_outside() {
    let sandbox = Sandbox::new("conflict");
    sandbox.write("shared.txt", "original\n");
    sandbox.write("mine.txt", "original\n");
    sandbox.step_ok("echo 'from the jail' > shared.txt; echo 'from the jail' > mine.txt");

    // Someone edits the real file while the workspace is open.
    sandbox.write("shared.txt", "edited outside\n");

    let status = sandbox.ok(&["status"]);
    assert!(
        status.contains("1 path changed in")
            && status.contains("`pirca commit` will refuse to write over it."),
        "{status}"
    );
    let refused = sandbox.fails(&["commit"], 125);
    assert!(
        refused.contains("M shared.txt") && !refused.contains("mine.txt"),
        "{refused}"
    );
    assert!(refused.contains("Nothing was written."), "{refused}");
    assert_eq!(sandbox.read("shared.txt"), "edited outside\n");
    assert_eq!(
        sandbox.read("mine.txt"),
        "original\n",
        "a refused commit writes nothing at all"
    );

    sandbox.ok(&["commit", "--force"]);
    assert_eq!(sandbox.read("shared.txt"), "from the jail\n");
    assert_eq!(sandbox.read("mine.txt"), "from the jail\n");
}

#[test]
fn a_file_changed_outside_before_the_step_that_replaces_it_is_no_conflict() {
    let sandbox = Sandbox::new("no-conflict");
    sandbox.write("a.txt", "original\n");
    sandbox.step_ok("echo unrelated > b.txt");
    for round in 0..10 {
        // The step that follows sees this edit, so the workspace is not behind.
        sandbox.write("a.txt", &format!("edited outside, round {round}\n"));
        sandbox.step_ok("echo 'and the jail adds a line' >> a.txt");
        let status = sandbox.ok(&["status"]);
        assert!(!status.contains("will refuse"), "round {round}: {status}");
        sandbox.ok(&["undo"]);
    }
    sandbox.ok(&["redo"]);
    sandbox.ok(&["commit"]);
    assert_eq!(
        sandbox.read("a.txt"),
        "edited outside, round 9\nand the jail adds a line\n"
    );
}

#[test]
fn an_interrupted_commit_finishes_when_it_is_run_again() {
    for point in [
        "commit-started",
        "commit-removed",
        "commit-write:2",
        "commit-write:5",
        "commit-written",
        "commit-recorded",
    ] {
        let sandbox = Sandbox::new("crash");
        sandbox.write("a.txt", "a\n");
        sandbox.write("dir/b.txt", "b\n");
        sandbox.write("dir/c.txt", "c\n");
        sandbox.write("gone.txt", "gone\n");
        // The read-only directory is there for the second run, which writes into it again
        // after the first run already took its write permission away.
        sandbox.step_ok("echo A > a.txt; rm -rf dir; echo 'now a file' > dir; rm gone.txt; mkdir -p new/deep; echo n > new/deep/n.txt; echo z > z.txt; mkdir ro; echo r > ro/r.txt; chmod 555 ro");
        let in_jail = sandbox.step_ok(LISTING);

        sandbox.crash(&["commit"], point);
        if point == "commit-recorded" {
            // The journal already says the commit is done. The next command tidies up.
            assert!(
                sandbox
                    .fails(&["status"], 125)
                    .contains("no workspace is open"),
                "{point}"
            );
        } else {
            let status = sandbox.ok(&["status"]);
            assert!(
                status.contains("A commit of head \"main\" was interrupted"),
                "{point}: {status}"
            );
            assert!(
                sandbox
                    .fails(&["run", "--", "true"], 125)
                    .contains("was interrupted"),
                "{point}: no step may run on a half-written directory"
            );
            assert!(
                sandbox.fails(&["discard"], 125).contains("was interrupted"),
                "{point}"
            );
            assert!(
                sandbox.ok(&["commit"]).starts_with("committed step 2"),
                "{point}"
            );
        }
        assert_eq!(
            sandbox.outside(&sandbox.root, LISTING),
            in_jail,
            "{point}: the real directory is what the jail showed"
        );
        assert!(
            sandbox.ok(&["ls"]).starts_with("no open workspaces"),
            "{point}"
        );
    }
}

#[test]
fn an_interrupted_commit_can_be_given_up() {
    let sandbox = Sandbox::new("give-up");
    sandbox.write("a.txt", "a\n");
    sandbox.step_ok("echo A > a.txt; echo B > b.txt; echo C > c.txt");
    // pirca dies with the first of three paths written.
    sandbox.crash(&["commit"], "commit-write:2");
    assert_eq!(sandbox.read("a.txt"), "A\n");

    let refused = sandbox.fails(&["discard"], 125);
    assert!(
        refused.contains("was interrupted")
            && refused.contains("`pirca discard --force` gives up the rest"),
        "{refused}"
    );
    let discarded = sandbox.ok(&["discard", "--force"]);
    assert!(discarded.contains("A commit of head \"main\" had begun there. 2 paths it had not written will not be written, and what it wrote stays."), "{discarded}");

    // What was written is still there, the rest never arrives, and the workspace is gone.
    assert_eq!(sandbox.read("a.txt"), "A\n");
    assert!(!sandbox.root.join("b.txt").exists() && !sandbox.root.join("c.txt").exists());
    assert!(sandbox.ok(&["ls"]).starts_with("no open workspaces"));
    // On an open workspace the flag changes nothing.
    sandbox.step_ok("echo again > d.txt");
    assert!(sandbox
        .ok(&["discard", "--force"])
        .ends_with("The directory is as it was.\n"));
}

#[test]
fn a_commit_that_cannot_write_is_refused_before_it_begins() {
    let sandbox = Sandbox::new("read-only");
    // pirca gets into its caller's own directories whatever their modes are. So the directory
    // is made one that nobody can write: a file system of its own, mounted read-only, in
    // namespaces that end with the script.
    let script = r#"set -e
        mount -t tmpfs none "$ROOT"
        mkdir "$ROOT/app" && cd "$ROOT/app" && echo one > a.txt
        "$PIRCA" exec --root . 'echo two > a.txt; echo new > b.txt' 2>/dev/null
        mount -o remount,bind,ro "$ROOT"
        if "$PIRCA" commit 2>refused.txt; then echo "the commit went through"; fi
        cat "$HOME/refused.txt" 2>/dev/null
        echo "--- then"
        "$PIRCA" status | grep -c "was interrupted" || true
        "$PIRCA" discard
        cat a.txt; ls
        echo "--- opened where nothing can be written"
        "$PIRCA" exec --root . true 2>&1 | grep -c "so a commit there will be refused"
        "$PIRCA" discard >/dev/null
    "#;
    let mut command = std::process::Command::new("unshare");
    command.args([
        "-r",
        "-m",
        "sh",
        "-c",
        &script.replace("2>refused.txt", "2>\"$HOME/refused.txt\""),
    ]);
    command
        .env("ROOT", &sandbox.root)
        .env("PIRCA", env!("CARGO_BIN_EXE_pirca"))
        .env("PIRCA_STORE", &sandbox.store)
        .env("HOME", &sandbox.home);
    let Ok(output) = command.output() else {
        eprintln!("not checked: there is no `unshare` program here");
        return;
    };
    let said = text(&output.stdout);
    assert!(output.status.success(), "{said}{}", text(&output.stderr));
    let (refused, then) = said
        .split_once("--- then\n")
        .unwrap_or_else(|| panic!("{said}{}", text(&output.stderr)));
    assert!(
        refused.contains("/app cannot be written to: Read-only file system")
            && refused.contains("Nothing was written, and the workspace is as it was."),
        "{said}"
    );
    // The workspace is open as before, so it can be discarded, and the directory is as it was.
    assert!(then.starts_with("0\ndiscarded 1 step on "), "{said}");
    let (then, opened) = then
        .split_once("--- opened where nothing can be written\n")
        .unwrap_or_else(|| panic!("{said}"));
    assert!(
        then.ends_with("The directory is as it was.\none\na.txt\n"),
        "{said}"
    );
    // Whoever opens a workspace there is told at once, not after the work is done.
    assert_eq!(opened, "1\n", "{said}");
}

#[test]
fn modes_that_shut_out_their_own_owner_are_read_and_written_all_the_same() {
    let sandbox = Sandbox::new("modes");
    // Before any step: a read-only directory with a read-only file, and a directory that
    // nobody may enter.
    sandbox.write("locked/old.txt", "old\n");
    sandbox.write("locked/stays.txt", "stays\n");
    sandbox.write("vault/inner/x.txt", "x\n");
    sandbox.outside(
        &sandbox.root,
        "chmod 444 locked/old.txt && chmod 555 locked && chmod 000 vault/inner && chmod 000 vault",
    );

    // One step builds a tree, lists it, and only then closes it, because the command is shut
    // out by its own modes like anyone else.
    let in_jail = sandbox.step_ok(&format!(
        "set -e
         mkdir -p closed/deep listable
         echo hi > closed/deep/f; echo top > closed/g; echo x > listable/h
         chmod 755 locked; rm locked/old.txt; echo new > locked/old.txt; echo more > locked/added.txt
         chmod 700 vault vault/inner; rm -r vault
         {LISTING}
         chmod 444 locked/old.txt; chmod 555 locked
         chmod 000 closed/deep/f closed/deep closed; chmod 644 listable"
    ));

    let summary = sandbox.ok(&["diff", "--summary"]);
    for line in [
        "A closed  directory",
        "A closed/deep/f  3 B",
        "A listable/h  2 B",
        "M locked/old.txt  4 B",
        "A locked/added.txt  5 B",
        "D vault  directory",
        "D vault/inner/x.txt  2 B",
    ] {
        assert!(
            summary.lines().any(|found| found == line),
            "{line:?} is missing from:\n{summary}"
        );
    }
    let patch = sandbox.ok(&["diff"]);
    assert!(
        patch.contains("+++ b/closed/deep/f\n@@ -0,0 +1 @@\n+hi\n"),
        "{patch}"
    );
    // Reading the layer left its modes alone.
    assert_eq!(
        sandbox.outside(&sandbox.store, "find . -name closed -printf '%m\n'"),
        "0\n"
    );
    // The next step sees the modes the last one set.
    assert_eq!(
        sandbox.step_ok(
            "stat -c '%a %n' closed listable locked locked/old.txt; ls vault 2>&1 | wc -l"
        ),
        "0 closed\n644 listable\n555 locked\n444 locked/old.txt\n1\n"
    );

    assert!(sandbox.ok(&["commit"]).starts_with("committed step 2"));
    assert_eq!(
        sandbox.outside(
            &sandbox.root,
            "stat -c '%a %n' closed listable locked locked/old.txt; ls -d vault 2>&1 | wc -l"
        ),
        "0 closed\n644 listable\n555 locked\n444 locked/old.txt\n1\n"
    );
    // Opened up, the real directory holds exactly what the jail listed before it closed it.
    sandbox.outside(
        &sandbox.root,
        "chmod 700 closed && chmod 700 closed/deep && chmod -R u+rwX .",
    );
    assert_eq!(sandbox.outside(&sandbox.root, LISTING), in_jail);
    assert!(sandbox.ok(&["ls"]).starts_with("no open workspaces"));
}

#[test]
fn trees_nobody_may_enter_are_dropped_like_any_other() {
    let sandbox = Sandbox::new("drop");
    let closed = "mkdir -p a/b && echo x > a/b/c && chmod 000 a/b && chmod 000 a";
    // With --atomic, what a failed command wrote is thrown away at once.
    let failed = sandbox.pirca(&[
        "run",
        "--root",
        ".",
        "--atomic",
        "--",
        "sh",
        "-c",
        &format!("{closed}; exit 1"),
    ]);
    assert_eq!(failed.status.code(), Some(1), "{}", text(&failed.stderr));
    sandbox.step_ok(closed);
    sandbox.step_ok("true");
    assert!(sandbox
        .ok(&["undo", "2"])
        .contains("moved from step 3 to step 1"));
    sandbox.ok(&["discard"]);
    assert_eq!(
        sandbox.outside(&sandbox.store, "ls ws"),
        "",
        "nothing of the workspace is left"
    );
    assert_eq!(sandbox.outside(&sandbox.root, "ls -A"), "");
}

#[test]
fn a_fork_can_be_committed_instead_of_main() {
    let sandbox = Sandbox::new("fork");
    sandbox.step_ok("echo shared > shared.txt");
    assert!(sandbox
        .ok(&["fork", "lane"])
        .starts_with("head lane created at step 1."));
    sandbox.step_ok("echo main > main.txt");
    sandbox.step_ok("echo more >> main.txt");
    let on_lane = sandbox.pirca(&[
        "run",
        "--head",
        "lane",
        "--",
        "sh",
        "-c",
        "echo lane > lane.txt; ls",
    ]);
    assert_eq!(
        text(&on_lane.stdout),
        "lane.txt\nshared.txt\n",
        "a head sees its own history only"
    );

    let heads = sandbox.ok(&["heads"]);
    assert!(heads.contains("lane") && heads.contains("main"), "{heads}");
    assert!(sandbox
        .fails(&["fork", "lane"], 2)
        .contains("already exists"));
    assert!(sandbox.fails(&["fork", "Not A Name"], 2).contains("head"));

    let committed = sandbox.ok(&["commit", "--head", "lane"]);
    assert!(
        committed.contains("head main was dropped with 2 steps that were not committed."),
        "{committed}"
    );
    assert_eq!(sandbox.read("lane.txt"), "lane\n");
    assert!(!sandbox.root.join("main.txt").exists());
}

#[test]
fn a_lost_layer_is_reported_with_the_step_to_go_back_to() {
    let sandbox = Sandbox::new("lost");
    sandbox.step_ok("echo one > one.txt");
    sandbox.step_ok("echo two > two.txt");
    sandbox.step_ok("echo three > three.txt");
    let workspace = fs::read_dir(sandbox.store.join("ws"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let journal = fs::read_to_string(workspace.join("journal")).unwrap();
    let second = journal.lines().nth(2).unwrap();
    let id = second
        .split("\"layer\":{\"id\":\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    fs::remove_dir_all(workspace.join("layers").join(id)).unwrap();

    for args in [&["run", "--", "true"][..], &["commit"], &["diff"]] {
        let said = sandbox.fails(args, 125);
        assert!(
            said.contains("the layer of step 2 is gone") && said.contains("`pirca goto 1`"),
            "{args:?}: {said}"
        );
    }
    sandbox.ok(&["goto", "1"]);
    assert_eq!(sandbox.step_ok("ls"), "one.txt\n");
}

#[test]
fn a_journal_that_was_edited_is_refused() {
    let sandbox = Sandbox::new("tamper");
    sandbox.step_ok("exit 0");
    sandbox.step("exit 7");
    sandbox.step_ok("exit 0");
    let workspace = fs::read_dir(sandbox.store.join("ws"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let journal = fs::read_to_string(workspace.join("journal")).unwrap();
    assert!(journal.contains("\"code\":7"));
    fs::write(
        workspace.join("journal"),
        journal.replace("\"code\":7", "\"code\":0"),
    )
    .unwrap();
    let said = sandbox.fails(&["log"], 125);
    assert!(
        said.contains("journal line 3") && said.contains("does not match its hash"),
        "{said}"
    );
}

#[test]
fn a_file_changed_in_a_layer_behind_pircas_back_stops_the_commit() {
    let sandbox = Sandbox::new("torn");
    sandbox.write("a.txt", "original\n");
    sandbox.step_ok("echo 'what the step wrote' > a.txt");
    let workspace = fs::read_dir(sandbox.store.join("ws"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let layer = fs::read_dir(workspace.join("layers"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(layer.join("a.txt"), "what a crash left here\n").unwrap();
    let said = sandbox.fails(&["commit"], 125);
    assert!(
        said.contains("a.txt is not what its step wrote") && said.contains("Nothing was written"),
        "{said}"
    );
    assert_eq!(sandbox.read("a.txt"), "original\n");
}

/// The directory of the only workspace in the sandbox's store.
fn workspace_of(sandbox: &Sandbox) -> std::path::PathBuf {
    fs::read_dir(sandbox.store.join("ws"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
}

#[test]
fn verify_reads_every_layer_again_and_names_what_is_not_as_it_was() {
    let sandbox = Sandbox::new("verify");
    sandbox.write("a.txt", "base\n");
    sandbox.ok(&["exec", "--root", ".", "echo one > one.txt; echo printed"]);
    sandbox.ok(&[
        "exec",
        "mkdir d; echo two > d/two.txt; echo kept > d/kept.txt",
    ]);
    sandbox.ok(&["exec", "echo three > three.txt"]);
    let whole = sandbox.ok(&["verify"]);
    assert!(
        whole.starts_with("journal  4 records, each holding the hash of the one before\n"),
        "{whole}"
    );
    assert!(
        whole.contains("layers   3 of 3 whole\noutputs  3 of 3 whole\n")
            && whole.ends_with("Everything is as the journal recorded it.\n"),
        "{whole}"
    );
    // The hash it names is the one the last line of the journal ends with.
    let workspace = workspace_of(&sandbox);
    let journal = fs::read_to_string(workspace.join("journal")).unwrap();
    let last = journal
        .lines()
        .last()
        .unwrap()
        .rsplit("\"hash\":\"")
        .next()
        .unwrap()
        .trim_end_matches("\"}");
    assert!(
        last.len() == 64 && whole.contains(&format!("the last one hashes to {last}\n")),
        "{whole}"
    );

    // A file with other bytes, a file that was not there, a layer that is gone, an output that is gone.
    for layer in fs::read_dir(workspace.join("layers"))
        .unwrap()
        .map(|layer| layer.unwrap().path())
    {
        if layer.join("d").exists() {
            fs::write(layer.join("d/two.txt"), "TWO\n").unwrap();
            fs::write(layer.join("d/extra.txt"), "extra\n").unwrap();
        }
        if layer.join("three.txt").exists() {
            fs::remove_dir_all(&layer).unwrap();
        }
    }
    let printed = fs::read_dir(workspace.join("out"))
        .unwrap()
        .map(|file| file.unwrap().path())
        .find(|file| fs::read(file).unwrap() == b"printed\n")
        .unwrap();
    fs::remove_file(printed).unwrap();
    let output = sandbox.pirca(&["verify"]);
    let damaged = text(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{damaged}");
    assert!(damaged.contains("layers   1 of 3 whole\n"), "{damaged}");
    assert!(damaged.contains("step 2: layer ") && damaged.contains("           d/extra.txt was not there\n           d/two.txt is not what the step wrote\n"), "{damaged}");
    assert!(
        damaged.contains("step 3: layer ") && damaged.contains(" is gone\n"),
        "{damaged}"
    );
    assert!(
        damaged.contains("outputs  2 of 3 whole\n         step 1: its stdout is gone\n"),
        "{damaged}"
    );
    assert!(damaged.ends_with("Step 1 is the last one behind main with every layer whole. `pirca goto 1` continues from there.\n"), "{damaged}");

    // The advice holds: from step 1 on, work goes on.
    sandbox.ok(&["goto", "1"]);
    assert_eq!(sandbox.step_ok("cat one.txt"), "one\n");
}

/// The limits pirca ships with, on a session that is long enough to pass them: a mount is
/// given 128 layers, and the state here has more.
#[test]
fn a_session_with_more_layers_than_one_mount_takes_goes_on() {
    let sandbox = Sandbox::new("long");
    sandbox.write("count.txt", "0\n");
    let steps = 140;
    for number in 1..=steps {
        sandbox.ok(&["exec", "--root", ".", &format!("echo {number} > count.txt; echo {number} > only-{number}.txt; [ {number} -lt 3 ] || rm only-$(({number} - 2)).txt")]);
    }
    assert_eq!(
        sandbox.ok(&["exec", "cat count.txt; ls | wc -l"]),
        format!("{steps}\n3\n")
    );
    let squashes: Vec<_> = fs::read_dir(workspace_of(&sandbox).join("squash"))
        .unwrap()
        .collect();
    assert_eq!(squashes.len(), 1, "the oldest layers stand as one");
    let verified = sandbox.ok(&["verify"]);
    assert!(
        verified.contains(&format!("layers   {steps} of {steps} whole\n"))
            && verified.contains("squash   1 of 1 whole\n"),
        "{verified}"
    );

    // Going back to a state from before the squash, and forward again, are both fine.
    sandbox.ok(&["goto", "100"]);
    assert_eq!(
        sandbox.ok(&["exec", "cat count.txt; ls"]),
        "100\ncount.txt\nonly-100.txt\nonly-99.txt\n"
    );
    sandbox.ok(&["goto", &steps.to_string()]);
    sandbox.ok(&["commit"]);
    assert_eq!(sandbox.read("count.txt"), format!("{steps}\n"));
    assert_eq!(
        sandbox.outside(&sandbox.root, "ls"),
        format!("count.txt\nonly-{}.txt\nonly-{steps}.txt\n", steps - 1)
    );
}

/// A command that looked at every layer would look at one directory for each step behind
/// it. A step looks at the layers its mount names. The older ones are behind a squash, which
/// was built from all of them, and a crash loses the newest layers first.
#[test]
fn a_step_looks_at_the_layers_it_mounts_and_a_commit_at_all_of_them() {
    let mut sandbox = Sandbox::new("lost-behind");
    sandbox.env.push(("PIRCA_SQUASH", "3:1".to_string()));
    for number in 1..=5 {
        sandbox.ok(&[
            "exec",
            "--root",
            ".",
            &format!("echo {number} > f{number}.txt"),
        ]);
    }
    let workspace = workspace_of(&sandbox);
    let journal = fs::read_to_string(workspace.join("journal")).unwrap();
    let layer_of = |step: usize| {
        let record = journal.lines().nth(step).unwrap();
        let id = record.split("\"layer\":{\"id\":\"").nth(1).unwrap();
        workspace.join("layers").join(id.split('"').next().unwrap())
    };

    // The layer of step 1 stands behind the squash, which holds second names for its files.
    fs::remove_dir_all(layer_of(1)).unwrap();
    assert_eq!(sandbox.ok(&["exec", "cat f1.txt f5.txt"]), "1\n5\n");
    // A commit reads every layer, and so it finds the one that is gone.
    let said = sandbox.fails(&["commit"], 125);
    assert!(
        said.contains("the layer of step 1 is gone") && said.contains("`pirca goto 0`"),
        "{said}"
    );
    // The newest layer is one the mount names.
    fs::remove_dir_all(layer_of(5)).unwrap();
    let said = sandbox.fails(&["exec", "true"], 125);
    assert!(
        said.contains("the layer of step 5 is gone") && said.contains("`pirca goto 4`"),
        "{said}"
    );
}

/// A squash is what commands run on, so one that does not hold what its layers hold is
/// worse than a damaged layer: `diff` and `commit` would not show what the commands saw.
#[test]
fn verify_finds_a_squash_that_is_not_what_its_layers_hold_and_removes_it() {
    let mut sandbox = Sandbox::new("squash-damage");
    sandbox.env.push(("PIRCA_SQUASH", "2:1".to_string()));
    for number in 1..=4 {
        sandbox.ok(&[
            "exec",
            "--root",
            ".",
            &format!("echo {number} > file-{number}.txt"),
        ]);
    }
    let squash = fs::read_dir(workspace_of(&sandbox).join("squash"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::remove_file(squash.join("file-1.txt")).unwrap();
    fs::write(squash.join("planted.txt"), "not from any step\n").unwrap();

    let output = sandbox.pirca(&["verify"]);
    let said = text(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(
        said.contains("layers   4 of 4 whole\n") && said.contains("squash   0 of 1 whole\n"),
        "{said}"
    );
    assert!(
        said.contains("It is removed, and the next command that needs it builds it again."),
        "{said}"
    );
    assert!(
        said.contains("           file-1.txt is gone\n           planted.txt was not there\n"),
        "{said}"
    );
    assert!(!squash.exists());

    // The layers were whole all along, so the next command sees every file, on a new squash.
    assert_eq!(
        sandbox.ok(&["exec", "ls"]),
        "file-1.txt\nfile-2.txt\nfile-3.txt\nfile-4.txt\n"
    );
    assert!(sandbox.ok(&["verify"]).contains("squash   1 of 1 whole\n"));
}

#[test]
fn a_journal_that_lost_its_last_lines_still_reads_and_only_its_last_hash_tells() {
    let sandbox = Sandbox::new("cut");
    sandbox.step_ok("echo one > one.txt");
    sandbox.step_ok("echo two > two.txt");
    let before = sandbox.ok(&["verify"]);
    let workspace = workspace_of(&sandbox);
    let journal = fs::read_to_string(workspace.join("journal")).unwrap();
    let kept: Vec<&str> = journal.lines().take(2).collect();
    fs::write(workspace.join("journal"), format!("{}\n", kept.join("\n"))).unwrap();

    let after = sandbox.ok(&["verify"]);
    assert!(
        after.starts_with("journal  2 records")
            && after.contains("layers   1 of 1 whole")
            && after.ends_with("Everything is as the journal recorded it.\n"),
        "{after}"
    );
    let seal = |said: &str| said.lines().nth(1).unwrap().to_string();
    assert_ne!(
        seal(&before),
        seal(&after),
        "the hash of the last record is what a cut changes"
    );
    assert_eq!(sandbox.step_ok("ls"), "one.txt\n");
}

#[test]
fn the_jail_shows_a_private_home_and_no_network() {
    let sandbox = Sandbox::new("jail");
    sandbox.write("project.txt", "visible\n");
    let home = sandbox.home.display().to_string();
    assert_eq!(
        fs::read_to_string(sandbox.home.join("secret.txt")).unwrap(),
        "a secret of the host\n"
    );

    let seen = sandbox.step_ok(
        r#"echo "home=$HOME"
           cat "$HOME/secret.txt" 2>/dev/null && echo "LEAK: the host's home is readable"
           echo "interfaces=$(ls /sys/class/net | tr '\n' ' ')"
           echo "processes=$(ls /proc | grep -c '^[0-9]')"
           echo "user=$(id -u)"
           touch /usr/pirca-probe 2>/dev/null && echo "LEAK: /usr is writable"
           touch /etc/pirca-probe 2>/dev/null && echo "LEAK: /etc is writable"
           echo scratch > "$HOME/scratch.txt" && echo "home is writable"
           cat project.txt"#,
    );
    assert!(!seen.contains("LEAK"), "{seen}");
    assert!(seen.contains(&format!("home={home}\n")), "{seen}");
    assert!(seen.contains("interfaces=lo \n"), "{seen}");
    assert!(seen.contains("home is writable\nvisible\n"), "{seen}");
    let processes: u32 = seen
        .lines()
        .find_map(|line| line.strip_prefix("processes="))
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        processes <= 6,
        "the jail sees {processes} processes, so it sees the host's"
    );
    assert!(
        !sandbox.home.join("scratch.txt").exists(),
        "what a command writes in its home stays in the workspace"
    );
    // The private home lasts as long as the workspace does.
    assert_eq!(sandbox.step_ok(r#"cat "$HOME/scratch.txt""#), "scratch\n");
}

#[test]
fn a_workspace_cannot_be_opened_inside_another() {
    let sandbox = Sandbox::new("nested");
    sandbox.write("sub/file.txt", "x\n");
    sandbox.step_ok("true");
    let inner = std::process::Command::new(env!("CARGO_BIN_EXE_pirca"))
        .args(["run", "--root", ".", "--", "true"])
        .current_dir(sandbox.root.join("sub"))
        .env("PIRCA_STORE", &sandbox.store)
        .env("HOME", &sandbox.home)
        .output()
        .unwrap();
    assert_eq!(inner.status.code(), Some(125));
    assert!(
        text(&inner.stderr).contains("workspaces cannot be nested"),
        "{}",
        text(&inner.stderr)
    );
}

#[test]
fn a_workspace_opened_for_a_command_that_could_not_run_is_closed_again() {
    let sandbox = Sandbox::new("unused");
    // The first command of a workspace opens it. This one does not exist, so nothing ran,
    // and an empty workspace that nobody asked for is not left behind.
    let said = sandbox.fails(
        &["run", "--root", ".", "--", "no-such-program-anywhere"],
        127,
    );
    assert!(
        said.contains("command not found")
            && said.contains(&format!(
                "pirca: nothing ran, so the workspace on {} was closed again.",
                sandbox.root.display()
            )),
        "{said}"
    );
    assert!(sandbox.ok(&["ls"]).starts_with("no open workspaces"));
    let refused = sandbox.fails(&["exec", "--root", ".", "--head", "nowhere", "true"], 2);
    assert!(refused.contains("closed again"), "{refused}");
    assert!(sandbox.ok(&["ls"]).starts_with("no open workspaces"));

    // A workspace that has a step is someone's work, and stays whatever fails in it later.
    sandbox.step_ok("echo kept > kept.txt");
    let said = sandbox.fails(&["run", "--", "no-such-program-anywhere"], 127);
    assert!(!said.contains("closed again"), "{said}");
    assert_eq!(sandbox.ok(&["diff", "--summary"]), "A kept.txt  5 B\n");
}

#[test]
fn the_top_of_the_machine_cannot_be_added_to_a_view() {
    let sandbox = Sandbox::new("whole-machine");
    sandbox.write("a.txt", "a\n");
    // A bind of `/` would lie over the fresh `/proc`, the private home and the layers of the
    // root directory, and the commands would then write to the real files.
    for flag in ["--ro", "--share", "--mask"] {
        let refused = sandbox.fails(&["run", "--root", ".", flag, "/", "--", "true"], 125);
        assert!(
            refused.contains(&format!(
                "{flag} /: the top of the machine cannot be part of a view"
            )),
            "{refused}"
        );
    }
    assert!(sandbox.ok(&["ls"]).starts_with("no open workspaces"));
}

#[test]
fn a_command_may_ask_again_for_what_the_open_workspace_gives_and_not_for_more() {
    let sandbox = Sandbox::new("policy-again");
    let extra = sandbox.beside("extra");
    std::fs::create_dir_all(&extra).unwrap();
    std::fs::write(extra.join("data.txt"), "from outside\n").unwrap();
    let extra = extra.to_str().unwrap();
    let read = format!("echo $GREETING; cat {extra}/data.txt");

    let opened = sandbox.ok(&[
        "run",
        "--root",
        ".",
        "--ro",
        extra,
        "--env",
        "GREETING=hola",
        "--",
        "sh",
        "-c",
        &read,
    ]);
    assert_eq!(opened, "hola\nfrom outside\n");
    // The policy was fixed when the workspace opened. Asking for the same again, or for a
    // part of it, or for nothing, changes nothing and is not refused.
    assert_eq!(
        sandbox.ok(&[
            "run",
            "--ro",
            extra,
            "--env",
            "GREETING=hola",
            "--",
            "sh",
            "-c",
            &read
        ]),
        opened
    );
    assert_eq!(
        sandbox.ok(&["run", "--env", "GREETING=hola", "--", "sh", "-c", &read]),
        opened
    );
    assert_eq!(sandbox.ok(&["run", "--", "sh", "-c", &read]), opened);

    // Asking for something it does not give is refused, and the command does not run.
    for more in [
        ["--net", "host"],
        ["--env", "GREETING=adios"],
        ["--share", extra],
        ["--mask", "/etc/hostname"],
    ] {
        let refused = sandbox.fails(&["run", more[0], more[1], "--", "touch", "ran.txt"], 125);
        assert!(
            refused.contains("its policy was fixed when it opened"),
            "{more:?}: {refused}"
        );
    }
    assert!(!sandbox.ok(&["diff", "--summary"]).contains("ran.txt"));
}

#[test]
fn diff_shows_one_step_or_everything_and_can_be_narrowed_to_a_path() {
    let sandbox = Sandbox::new("diff");
    sandbox.write("src/a.rs", "one\ntwo\nthree\n");
    sandbox.write("docs/b.md", "doc\n");
    sandbox.step_ok("sed -i s/two/TWO/ src/a.rs");
    sandbox.step_ok("echo more >> docs/b.md; echo new > src/c.rs");

    let everything = sandbox.ok(&["diff", "--summary"]);
    assert_eq!(
        everything
            .lines()
            .map(|line| &line[..line.find("  ").unwrap()])
            .collect::<Vec<_>>(),
        ["M docs/b.md", "M src/a.rs", "A src/c.rs"]
    );
    let first = sandbox.ok(&["diff", "--step", "1"]);
    assert!(
        first.contains("-two\n+TWO\n") && !first.contains("docs/b.md"),
        "{first}"
    );
    let second = sandbox.ok(&["diff", "--step", "2", "--summary"]);
    assert!(
        second.contains("M docs/b.md")
            && second.contains("A src/c.rs")
            && !second.contains("src/a.rs"),
        "{second}"
    );
    let narrowed = sandbox.ok(&["diff", "--summary", "src"]);
    assert!(
        !narrowed.contains("docs")
            && narrowed.contains("src/a.rs")
            && narrowed.contains("src/c.rs"),
        "{narrowed}"
    );
    assert!(sandbox
        .fails(&["diff", "--step", "9"], 2)
        .contains("there is no step 9"));
    assert!(sandbox
        .fails(&["diff", "../outside"], 2)
        .contains("is outside the workspace"));
}

#[test]
fn a_bit_that_makes_a_program_run_as_its_owner_is_named_before_a_commit() {
    let sandbox = Sandbox::new("setuid");
    sandbox.write("tool.sh", "echo hi\n");
    sandbox.write("old", "x\n");
    sandbox.step_ok("printf '#!/bin/sh\\n' > new; chmod 4755 new; chmod 2755 old; chmod 755 tool.sh; mkdir shared; chmod 2775 shared");
    let status = sandbox.ok(&["status"]);
    for line in [
        "  A new  10 B  mode 4755 (setuid)",
        "  M old  2 B  mode 644 -> 2755 (setgid)",
        "  A shared  directory  mode 2775 (setgid)",
        "  M tool.sh  8 B  mode 644 -> 755\n",
    ] {
        assert!(status.contains(line), "{line:?} is missing:\n{status}");
    }
    // A commit writes the bits as the jail showed them.
    sandbox.ok(&["commit"]);
    assert_eq!(
        sandbox.outside(&sandbox.root, "stat -c '%a %n' new old shared"),
        "4755 new\n2755 old\n2775 shared\n"
    );
}

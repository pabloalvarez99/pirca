//! `pirca replay`: the steps of a session run again, each on the state it ran on.

mod support;

use std::fs;
use support::{text, Sandbox};

fn exec(sandbox: &Sandbox, line: &str) {
    sandbox.pirca(&["exec", "--root", ".", line]);
}

#[test]
fn steps_that_depend_only_on_their_state_come_out_the_same_and_the_others_are_named() {
    let sandbox = Sandbox::new("replay");
    sandbox.write("a.txt", "b\na\n");
    // The directory and the variable this line ends with are where the next lines start.
    exec(
        &sandbox,
        "sort a.txt > sorted.txt; mkdir out; cd out; export GREETING=hello",
    );
    exec(&sandbox, "echo $GREETING > here.txt");
    // The home directory is outside every state, so what this line writes depends on how
    // many times it has run.
    exec(
        &sandbox,
        "echo x >> ~/counter; wc -l < ~/counter > runs.txt",
    );
    exec(
        &sandbox,
        "test ! -e ~/flag && touch ~/flag && echo first > ../flag.txt",
    );
    exec(&sandbox, "rm ../a.txt; chmod 600 here.txt");
    let journal = fs::read_to_string(workspace_of(&sandbox).join("journal")).unwrap();

    let output = sandbox.pirca(&["replay"]);
    let said = text(&output.stdout);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{said}{}",
        text(&output.stderr)
    );
    let lines: Vec<&str> = said.lines().collect();
    let line_of = |step: usize| {
        lines
            .iter()
            .position(|line| line.starts_with(&format!("  {step:>4}  ")))
            .unwrap_or_else(|| panic!("no line for step {step}:\n{said}"))
    };
    for (step, word) in [
        (1, "same"),
        (2, "same"),
        (3, "differs"),
        (4, "differs"),
        (5, "same"),
    ] {
        assert!(
            lines[line_of(step)].contains(&format!("  {word} ")),
            "step {step} should be {word}:\n{said}"
        );
    }
    assert_eq!(
        lines[line_of(3) + 1].trim(),
        "out/runs.txt comes out different",
        "{said}"
    );
    assert_eq!(
        lines[line_of(4) + 1].trim(),
        "this time it exited 1, and the first time it exited 0",
        "{said}"
    );
    assert_eq!(
        lines[line_of(4) + 2].trim(),
        "flag.txt is left alone this time",
        "{said}"
    );
    assert_eq!(
        *lines.last().unwrap(),
        "5 steps run again: 3 came out the same, 2 did not. Nothing was recorded."
    );

    // Nothing was recorded, and nothing is left of the replay.
    assert_eq!(
        fs::read_to_string(workspace_of(&sandbox).join("journal")).unwrap(),
        journal
    );
    assert!(!workspace_of(&sandbox).join("heads/main.replay").exists());
    assert_eq!(
        sandbox.ok(&["exec", "cat here.txt; ls .."]),
        "hello\nflag.txt\nout\nsorted.txt\n"
    );
}

#[test]
fn one_step_can_be_run_again_and_a_step_that_is_not_there_is_refused() {
    let sandbox = Sandbox::new("replay-one");
    exec(&sandbox, "echo one > one.txt");
    exec(&sandbox, "cat one.txt > two.txt");
    sandbox.ok(&["undo"]);
    // Step 2 is no longer behind the head, and can be run again all the same.
    let said = sandbox.ok(&["replay", "2"]);
    assert!(
        said.contains("     2  same ")
            && said.ends_with(
                "1 step run again: 1 came out the same, 0 did not. Nothing was recorded.\n"
            ),
        "{said}"
    );
    assert!(sandbox
        .fails(&["replay", "7"], 2)
        .contains("there is no step 7 to run again"));
    assert!(sandbox
        .fails(&["replay", "0"], 2)
        .contains("there is no step 0 to run again"));
    assert!(sandbox
        .fails(&["replay", "two"], 2)
        .contains("two: not a step number"));
}

#[test]
fn what_a_step_was_meant_to_keep_decides_what_is_compared() {
    let sandbox = Sandbox::new("replay-keep");
    // Its changes were dropped because it failed. Run again it fails again, and that is all
    // there is to compare.
    sandbox.pirca(&[
        "exec",
        "--root",
        ".",
        "--atomic",
        "echo junk > junk.txt; false",
    ]);
    // It was stopped, so what it had written by then says nothing.
    sandbox.pirca(&["exec", "--timeout", "0.3", "echo part > part.txt; sleep 30"]);
    // It changed nothing the first time. A file now would be a difference.
    exec(&sandbox, "true");
    let said = sandbox.ok(&["replay"]);
    assert!(
        said.contains("     1  same ")
            && said.contains("     2  skipped ")
            && said.contains("     3  same "),
        "{said}"
    );
    assert!(
        said.contains("it was stopped before it ended, so what it had changed by then is chance"),
        "{said}"
    );
    assert!(said.ends_with("2 steps run again: 2 came out the same, 0 did not. 1 step was not run again. Nothing was recorded.\n"), "{said}");
}

#[test]
fn the_lane_that_won_a_race_runs_again_as_the_lane_it_was() {
    let sandbox = Sandbox::new("replay-lane");
    sandbox.write("a.txt", "a\n");
    let raced = sandbox.pirca(&[
        "race",
        "--root",
        ".",
        "--max-load",
        "none",
        "-n",
        "3",
        "[ $PIRCA_LANE = 2 ] && echo lane $PIRCA_LANE > won.txt",
    ]);
    assert_eq!(
        raced.status.code(),
        Some(0),
        "{}{}",
        text(&raced.stdout),
        text(&raced.stderr)
    );
    let said = sandbox.ok(&["replay"]);
    assert!(
        said.ends_with("1 step run again: 1 came out the same, 0 did not. Nothing was recorded.\n"),
        "{said}"
    );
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

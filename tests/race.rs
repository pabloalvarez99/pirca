//! `pirca race`: several lanes from one state, and the first that passes is kept.
//!
//! The machine these tests run on can be busy, and a busy machine makes pirca start lanes
//! one at a time. So the tests say what they want from the load gate: `--max-load none`
//! where lanes must run together, and `--max-load 0` where they must not.
//!
//! It can also be small. pirca runs as many lanes at once as the machine has processors,
//! and a test that needs three lanes together would never end on a machine with two. So
//! every test gets a number of slots of its own, through `PIRCA_SLOTS`.

mod support;

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use support::{text, Sandbox};

/// How long a test waits for something that should take a moment.
const PATIENCE: Duration = Duration::from_secs(120);

/// A sandbox whose races have more slots than any test has lanes, whatever the machine.
fn roomy(label: &str) -> Sandbox {
    let mut sandbox = Sandbox::new(label);
    sandbox.env.push(("PIRCA_SLOTS", "8".to_string()));
    sandbox
}

/// A directory that the lanes of a test and the test itself both see for real. Lanes meet
/// there, since nothing else a lane writes can reach another lane.
struct Shared {
    dir: PathBuf,
}

impl Shared {
    fn of(sandbox: &Sandbox) -> Shared {
        let dir = sandbox.beside("shared");
        fs::create_dir_all(&dir).unwrap();
        Shared { dir }
    }

    /// The options that give the lanes this directory, as `$S`.
    fn options(&self) -> Vec<String> {
        vec![
            "--share".into(),
            self.dir.display().to_string(),
            "--env".into(),
            format!("S={}", self.dir.display()),
        ]
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.join(name)).unwrap_or_default()
    }

    /// Waits until every one of these files is there.
    fn wait_for(&self, names: &[&str]) {
        let started = Instant::now();
        while !names.iter().all(|name| self.dir.join(name).exists()) {
            assert!(
                started.elapsed() < PATIENCE,
                "{names:?} never all appeared in {}",
                self.dir.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The arguments of a race on the sandbox's root, with no limit on the load.
fn race_args(extra: &[String], rest: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = [
        "race",
        "--root",
        ".",
        "--max-load",
        "none",
        "--timeout",
        "300",
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect();
    args.extend(extra.iter().cloned());
    args.extend(rest.iter().map(|arg| arg.to_string()));
    args
}

fn race(sandbox: &Sandbox, extra: &[String], rest: &[&str]) -> Output {
    let args = race_args(extra, rest);
    sandbox.pirca(&args.iter().map(String::as_str).collect::<Vec<_>>())
}

/// Starts a race and returns at once, for a test that does something to it while it runs.
fn start_race(sandbox: &Sandbox, extra: &[String], rest: &[&str]) -> Child {
    let args = race_args(extra, rest);
    sandbox
        .command(&args.iter().map(String::as_str).collect::<Vec<_>>())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn signal(child: &Child, name: &str) {
    assert!(Command::new("kill")
        .args([&format!("-{name}"), &child.id().to_string()])
        .status()
        .unwrap()
        .success());
}

/// The lines of `pirca log --all` whose command is `command`, as (step, result).
fn steps_of(sandbox: &Sandbox, command: &str) -> Vec<(usize, String)> {
    sandbox
        .ok(&["log", "--all"])
        .lines()
        .filter(|line| line.contains(command))
        .map(|line| {
            let fields: Vec<&str> = line.trim_start_matches('*').split_whitespace().collect();
            (fields[0].parse().unwrap(), line.to_string())
        })
        .collect()
}

fn heads(sandbox: &Sandbox) -> Vec<String> {
    sandbox
        .ok(&["heads"])
        .lines()
        .map(|line| line.split_whitespace().next().unwrap().to_string())
        .collect()
}

#[test]
fn the_first_lane_that_passes_the_judge_becomes_the_next_step() {
    let sandbox = roomy("race");
    sandbox.write("notes.txt", "base\n");
    // Every lane writes its number. The judge wants a 2, and leaves a file of its own.
    let output = race(
        &sandbox,
        &[],
        &[
            "-n",
            "3",
            "--judge",
            "touch judged; test \"$(cat answer.txt)\" = 2",
            "echo \"lane $PIRCA_LANE was here\"; echo $PIRCA_LANE > answer.txt",
        ],
    );
    let (said, printed) = (text(&output.stderr), text(&output.stdout));
    assert_eq!(output.status.code(), Some(0), "{said}{printed}");
    assert!(
        said.contains("pirca: 3 lanes race from step 0 of main.\n"),
        "{said}"
    );
    assert!(
        said.contains("pirca: lane 2 passed. Its line exited 0 after ")
            && said.contains(" and wrote 1 file (step "),
        "{said}"
    );
    assert!(
        said.contains("pirca: lane 1 failed. Its line exited 0 after ")
            || said.contains("pirca: lane 1 was stopped"),
        "{said}"
    );

    // The head is on the step that lane 2's line made.
    let won = steps_of(&sandbox, "echo $PIRCA_LANE")
        .into_iter()
        .find(|(_, line)| line.contains("[main]"))
        .expect("the head is on a lane's step")
        .0;
    let lines: Vec<&str> = printed.lines().collect();
    assert!(lines[0].starts_with("lane 2 won after "), "{printed}");
    assert_eq!(
        lines[1],
        format!("main moved from step 0 to step {won}. A commit would write 1 path (1 added).")
    );

    // It holds what that line wrote, and nothing of what the judge wrote. The other lanes'
    // heads are gone, and nothing reached the real directory. What the line printed was
    // recorded with its step, as for any line.
    assert_eq!(sandbox.ok(&["diff", "--summary"]), "A answer.txt  2 B\n");
    assert_eq!(
        sandbox.ok(&["output", &won.to_string()]),
        "lane 2 was here\n"
    );
    assert_eq!(heads(&sandbox), ["main"]);
    assert!(!sandbox.root.join("answer.txt").exists());

    // One undo takes the whole race back, and redo returns to the lane that won, though
    // states of other lanes follow step 0 as well and some are newer.
    assert!(sandbox
        .ok(&["undo"])
        .starts_with(&format!("main moved from step {won} to step 0.")));
    assert!(sandbox
        .ok(&["redo"])
        .starts_with(&format!("main moved from step 0 to step {won}.")));
    // The judge's step follows the winner's in the tree. The head was never on it.
    assert!(sandbox
        .fails(&["redo"], 2)
        .contains(&format!("there is nothing to redo at step {won}.")));
    // The lane's number was for the lane's line alone. The shell does not carry it on.
    assert_eq!(
        sandbox.ok(&["exec", "cat answer.txt; echo \"[$PIRCA_LANE]\"; ls"]),
        "2\n[]\nanswer.txt\nnotes.txt\n"
    );
}

#[test]
fn when_no_lane_passes_the_head_stays_and_the_lanes_can_still_be_looked_at() {
    let sandbox = roomy("race-none");
    let output = race(
        &sandbox,
        &[],
        &["--judge", "false", "echo $PIRCA_LANE > answer.txt"],
    );
    assert_eq!(output.status.code(), Some(1), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "no lane passed, so main stays at step 0. `pirca log --all` lists what every lane did, and `pirca goto STEP` takes one of them all the same.\n");
    let said = text(&output.stderr);
    assert!(
        said.contains("pirca: lane 1 failed.")
            && said.contains("pirca: lane 2 failed.")
            && said.contains("The judge exited 1 after "),
        "{said}"
    );
    assert!(sandbox
        .ok(&["status"])
        .contains("A commit would write nothing."));
    assert_eq!(heads(&sandbox), ["main"]);

    // Two lanes ran by default, each a line and a judge. A person can take one all the same.
    let attempts = steps_of(&sandbox, "echo $PIRCA_LANE");
    assert_eq!((attempts.len(), steps_of(&sandbox, "false").len()), (2, 2));
    sandbox.ok(&["goto", &attempts[0].0.to_string()]);
    assert!(sandbox
        .ok(&["diff", "--summary"])
        .starts_with("A answer.txt"));
}

#[test]
fn lanes_run_at_the_same_time_and_none_sees_what_another_does() {
    let sandbox = roomy("race-together");
    sandbox.write("count.txt", "0\n");
    let shared = Shared::of(&sandbox);
    // A lane goes on only when both lanes are running, so two lanes that ran one after the
    // other would never end. Each writes to the root and to /tmp, and then says what it
    // finds there.
    let line = "echo $PIRCA_LANE > count.txt; echo $PIRCA_LANE > /tmp/mine; touch $S/started.$PIRCA_LANE; \
                while ! [ -e $S/started.1 -a -e $S/started.2 ]; do sleep 0.05; done; sleep 0.3; \
                echo \"$(cat count.txt) $(cat /tmp/mine)\" > $S/saw.$PIRCA_LANE; false";
    let output = race(&sandbox, &shared.options(), &[line]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output.stderr));
    assert_eq!(
        (shared.read("saw.1").as_str(), shared.read("saw.2").as_str()),
        ("1 1\n", "2 2\n")
    );
    assert_eq!(sandbox.read("count.txt"), "0\n");
}

#[test]
fn the_lanes_that_lost_are_stopped_and_their_steps_stay_in_the_tree() {
    let sandbox = roomy("race-stop");
    let shared = Shared::of(&sandbox);
    // Lane 1 ends once the other two are running. They would sleep for five minutes.
    let line = "touch $S/started.$PIRCA_LANE; echo $PIRCA_LANE > who.txt; if [ $PIRCA_LANE = 1 ]; then \
                while ! [ -e $S/started.2 -a -e $S/started.3 ]; do sleep 0.05; done; else sleep 300; fi";
    let started = Instant::now();
    let output = race(&sandbox, &shared.options(), &["-n", "3", line]);
    let said = text(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert!(
        started.elapsed() < PATIENCE,
        "the race took {:?}",
        started.elapsed()
    );
    assert!(text(&output.stdout).starts_with("lane 1 won after "));
    for lane in [2, 3] {
        assert!(
            said.contains(&format!(
                "pirca: lane {lane} was stopped. Its line was interrupted by signal 15 after "
            )),
            "{said}"
        );
    }
    let steps = steps_of(&sandbox, "touch $S/started");
    assert_eq!(
        steps
            .iter()
            .filter(|(_, line)| line.contains("interrupted by signal 15"))
            .count(),
        2,
        "{steps:?}"
    );
    assert_eq!(sandbox.ok(&["exec", "cat who.txt"]), "1\n");
}

#[test]
fn a_busy_machine_runs_one_lane_at_a_time() {
    let line = "echo start >> $S/log; sleep 0.3; echo end >> $S/log; false";
    let one_by_one = "start\nend\nstart\nend\nstart\nend\n";

    // No load is under a limit of 0, so the gate is shut whatever this machine is doing.
    let sandbox = roomy("race-gate");
    let shared = Shared::of(&sandbox);
    let mut args = shared.options();
    args.extend([
        "--max-load".to_string(),
        "0".to_string(),
        "-n".to_string(),
        "3".to_string(),
    ]);
    let output = race(&sandbox, &args, &[line]);
    let said = text(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert_eq!(shared.read("log"), one_by_one);
    assert!(
        said.contains(" waits. The load is ")
            && said.contains(", and only one lane runs while it is 0 or more."),
        "{said}"
    );

    // A machine with one slot does the same, for the other reason.
    let sandbox = roomy("race-slots");
    let shared = Shared::of(&sandbox);
    let args = race_args(&shared.options(), &["-n", "3", line]);
    let output = sandbox
        .command(&args.iter().map(String::as_str).collect::<Vec<_>>())
        .env("PIRCA_SLOTS", "1")
        .output()
        .unwrap();
    let said = text(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert_eq!(shared.read("log"), one_by_one);
    assert!(
        said.contains(
            " waits. Every slot of this machine is taken, and it has 1. PIRCA_SLOTS sets how many."
        ),
        "{said}"
    );
}

#[test]
fn a_race_that_is_interrupted_stops_every_lane_and_moves_nothing() {
    let sandbox = roomy("race-int");
    let shared = Shared::of(&sandbox);
    let child = start_race(
        &sandbox,
        &shared.options(),
        &["touch $S/started.$PIRCA_LANE; sleep 300"],
    );
    shared.wait_for(&["started.1", "started.2"]);
    signal(&child, "INT");
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        "the race was stopped by signal 2, so main stays at step 0.\n"
    );
    // Each lane recorded how far it got before it stopped, and then its head went.
    let steps = steps_of(&sandbox, "touch $S/started");
    assert_eq!(
        steps
            .iter()
            .filter(|(_, line)| line.contains("interrupted by signal 15"))
            .count(),
        2,
        "{steps:?}"
    );
    assert_eq!(heads(&sandbox), ["main"]);
    assert!(sandbox
        .ok(&["status"])
        .contains("head       main at step 0\n"));
}

/// Ctrl-C at a terminal goes to every process in the foreground at once: the supervisor,
/// the lanes, and here also the commands. Each lane is then told to stop twice, by the
/// keyboard and by the supervisor.
#[test]
fn ctrl_c_reaches_the_whole_race_at_once_and_it_still_ends_in_order() {
    use std::os::unix::process::CommandExt;
    let sandbox = roomy("race-group");
    let shared = Shared::of(&sandbox);
    let args = race_args(
        &shared.options(),
        &["-n", "3", "touch $S/started.$PIRCA_LANE; sleep 300"],
    );
    let child = sandbox
        .command(&args.iter().map(String::as_str).collect::<Vec<_>>())
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    shared.wait_for(&["started.1", "started.2", "started.3"]);
    assert!(Command::new("kill")
        .args(["-INT", &format!("-{}", child.id())])
        .status()
        .unwrap()
        .success());
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130), "{}", text(&output.stderr));
    assert_eq!(
        text(&output.stdout),
        "the race was stopped by signal 2, so main stays at step 0.\n"
    );
    let steps = steps_of(&sandbox, "touch $S/started");
    assert_eq!(
        steps
            .iter()
            .filter(|(_, line)| line.contains("interrupted by signal "))
            .count(),
        3,
        "{steps:?}"
    );
    assert_eq!(heads(&sandbox), ["main"]);
}

#[test]
fn a_supervisor_that_is_killed_takes_its_lanes_along_and_the_next_race_tidies_up() {
    let sandbox = roomy("race-kill");
    let shared = Shared::of(&sandbox);
    let mut child = start_race(
        &sandbox,
        &shared.options(),
        &["touch $S/started.$PIRCA_LANE; sleep 300"],
    );
    shared.wait_for(&["started.1", "started.2"]);
    // The supervisor gets no chance to do anything. The kernel tells the lanes.
    signal(&child, "KILL");
    child.wait().unwrap();
    let started = Instant::now();
    loop {
        let listed = sandbox.ok(&["heads"]);
        if !listed.contains("running") && steps_of(&sandbox, "touch $S/started").len() == 2 {
            break;
        }
        assert!(
            started.elapsed() < PATIENCE,
            "the lanes are still running:\n{listed}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Their heads are what the race left behind, and each recorded its step.
    assert_eq!(heads(&sandbox), ["main", "main.1", "main.2"]);
    assert!(steps_of(&sandbox, "touch $S/started")
        .iter()
        .all(|(_, line)| line.contains("interrupted by signal 15")));

    // The next race on the head removes them, and has lanes of its own with the same names.
    let output = race(&sandbox, &[], &["echo again > again.txt"]);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(heads(&sandbox), ["main"]);
    assert_eq!(sandbox.ok(&["diff", "--summary"]), "A again.txt  6 B\n");
}

#[test]
fn a_lane_starts_where_the_shell_is_and_the_judge_where_the_line_started() {
    let sandbox = roomy("race-shell");
    sandbox.write("src/lib.rs", "pub fn f() {}\n");
    sandbox.ok(&["exec", "--root", ".", "cd src && export WHO=someone"]);
    // The line leaves the directory it started in. The judge looks for the line's file by
    // a relative path, so it passes only if it starts where the line did.
    let output = race(
        &sandbox,
        &[],
        &[
            "-n",
            "1",
            "--judge",
            "test \"$(cat made.txt)\" = someone",
            "echo $WHO > made.txt; cd /",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert_eq!(sandbox.ok(&["diff", "--summary"]), "A src/made.txt  8 B\n");
    // The shell goes on from where the winning line ended, as after any line.
    assert_eq!(sandbox.ok(&["exec", "pwd"]), "/\n");
}

#[test]
fn a_race_can_answer_with_one_json_object() {
    let sandbox = roomy("race-json");
    let output = race(
        &sandbox,
        &[],
        &["--json", "-n", "1", "--judge", "true", "echo x > x.txt"],
    );
    let (printed, said) = (text(&output.stdout), text(&output.stderr));
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert_eq!(printed.lines().count(), 1, "{printed}");
    assert!(
        printed.starts_with(
            "{\"winner\":1,\"step\":1,\"from\":0,\"stopped_by_signal\":null,\"wall_ms\":"
        ),
        "{printed}"
    );
    assert!(printed.contains("\"lanes\":[{\"lane\":1,\"verdict\":\"passed\",\"attempt\":{\"step\":1,\"exit\":{\"code\":0},\"status\":0,\"wrote\":1,\"deleted\":0,\"wall_ms\":"), "{printed}");
    assert!(printed.contains("\"judgment\":{\"step\":2,\"exit\":{\"code\":0},\"status\":0,\"wrote\":0,\"deleted\":0,\"wall_ms\":"), "{printed}");
    // Nothing but the workspace's opening is said beside it.
    assert_eq!(
        said,
        format!("pirca: opened a workspace on {}\n", sandbox.root.display())
    );
}

#[test]
fn a_race_that_cannot_start_says_why_and_leaves_no_workspace() {
    let sandbox = roomy("race-usage");
    assert!(sandbox
        .fails(&["race", "--root", "."], 2)
        .contains("nothing to run. Usage: pirca race [options] LINE"));
    assert!(sandbox
        .fails(&["race", "--root", ".", "-n", "0", "true"], 2)
        .contains("a race has from 1 to 256 lanes, and this one asks for 0"));
    assert!(sandbox
        .fails(&["race", "--root", ".", "--max-load", "low", "true"], 2)
        .contains("--max-load low: expected a load average"));
    assert!(sandbox
        .fails(&["race", "--root", ".", "--judge", " ", "true"], 2)
        .contains("the judge is an empty line, which would pass every lane."));
    assert!(
        sandbox.ok(&["ls"]).starts_with("no open workspaces"),
        "a race that is refused for what it asks opens nothing"
    );
    // With --json, an error is an object on standard output too.
    let refused = sandbox.pirca(&["race", "--root", ".", "--json", "-n", "0", "true"]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        text(&refused.stdout).starts_with(
            "{\"error\":{\"kind\":\"usage\",\"message\":\"a race has from 1 to 256 lanes"
        ),
        "{}",
        text(&refused.stdout)
    );
    let said = sandbox.fails(&["race", "--root", ".", "--head", "nowhere", "true"], 2);
    assert!(
        said.contains("there is no head named \"nowhere\"") && said.contains("closed again"),
        "{said}"
    );
    assert!(sandbox.ok(&["ls"]).starts_with("no open workspaces"));
    // A lane's head cannot be made by hand, so no head of a person is ever taken for one.
    sandbox.ok(&["exec", "--root", ".", "true"]);
    assert!(sandbox
        .fails(&["fork", "main.1"], 2)
        .contains("is not a valid head name"));
}

/// A state with many layers is mounted on a squash, one directory that stands for the
/// oldest of them. The lanes of a race all start from one state, so they all need the same
/// squash, at the same moment, and none of them may wait for another to end.
#[test]
fn the_lanes_of_a_race_run_together_on_one_squash() {
    let mut sandbox = roomy("race-squash");
    sandbox.env.push(("PIRCA_SQUASH", "2:1".to_string()));
    let shared = Shared::of(&sandbox);
    let mut opening = vec!["exec".to_string(), "--root".into(), ".".into()];
    opening.extend(shared.options());
    opening.push("echo 1 > one.txt".into());
    sandbox.ok(&opening.iter().map(String::as_str).collect::<Vec<_>>());
    for number in 2..=5 {
        sandbox.ok(&[
            "exec",
            &format!("echo {number} > file-{number}.txt; echo {number} >> one.txt"),
        ]);
    }
    let squashes = || {
        fs::read_dir(workspace_of(&sandbox).join("squash"))
            .map(|entries| entries.count())
            .unwrap_or(0)
    };
    assert_eq!(
        squashes(),
        1,
        "five layers behind the head, and a mount is given two"
    );

    // Each lane says it is there and passes once all four are. Lanes that ran one after
    // another would never see each other.
    let line = "cat one.txt > seen.txt; touch $S/here-$PIRCA_LANE; until [ $(ls $S | wc -l) = 4 ]; do sleep 0.05; done";
    let output = race(&sandbox, &[], &["-n", "4", line]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        text(&output.stdout),
        text(&output.stderr)
    );
    assert_eq!(
        sandbox.step_ok("cat seen.txt"),
        "1\n2\n3\n4\n5\n",
        "every lane saw all five layers"
    );
    assert!(
        squashes() <= 2,
        "the lanes shared a squash instead of building one each"
    );
    assert!(sandbox
        .ok(&["verify"])
        .contains("Everything is as the journal recorded it."));
}

/// The directory of the only workspace in the sandbox's store.
fn workspace_of(sandbox: &Sandbox) -> PathBuf {
    fs::read_dir(sandbox.store.join("ws"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
}

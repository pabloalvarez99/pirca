//! `pirca exec`: the shell an agent calls, one line at a time.

mod support;

use support::{text, Sandbox};

/// Runs `pirca exec --json` and returns the fields of the object it printed, as text.
/// The tests look for fields by their exact JSON text, so no parser is needed here.
fn exec_json(sandbox: &Sandbox, args: &[&str]) -> String {
    let mut full = vec!["exec", "--root", ".", "--json"];
    full.extend_from_slice(args);
    let output = sandbox.pirca(&full);
    let printed = text(&output.stdout);
    assert_eq!(printed.lines().count(), 1, "exactly one line of JSON: {printed}{}", text(&output.stderr));
    assert!(printed.starts_with('{') && printed.trim_end().ends_with('}'), "{printed}");
    printed
}

#[test]
fn a_line_runs_where_the_last_one_left_off() {
    let sandbox = Sandbox::new("exec");
    sandbox.write("src/lib.rs", "pub fn f() {}\n");
    let root = sandbox.root.display().to_string();

    let first = sandbox.pirca(&["exec", "--root", ".", "cd src && export GREETING='hello there' && pwd"]);
    assert_eq!(text(&first.stdout), format!("{root}/src\n"));
    assert!(text(&first.stderr).contains("step 1 exited 0"), "{}", text(&first.stderr));

    // The directory and the exported variable are still there in the next call.
    assert_eq!(sandbox.ok(&["exec", "echo \"$GREETING from $(pwd)\"; ls"]), format!("hello there from {root}/src\nlib.rs\n"));
    // Undo also takes the shell back to where it was.
    sandbox.ok(&["undo", "2"]);
    assert_eq!(sandbox.ok(&["exec", "echo \"[$GREETING]\"; pwd"]), format!("[]\n{root}\n"));
}

#[test]
fn several_arguments_are_a_command_and_reach_it_unchanged() {
    let sandbox = Sandbox::new("exec-args");
    let printed = sandbox.ok(&["exec", "--root", ".", "printf", "%s|", "two words", "it's", "$HOME", "a;b", ""]);
    assert_eq!(printed, "two words|it's|$HOME|a;b||");
    // One argument is a line for the shell, with everything a shell does.
    assert_eq!(sandbox.ok(&["exec", "echo one; echo two | tr a-z A-Z"]), "one\nTWO\n");
}

#[test]
fn json_carries_the_result_and_only_the_result() {
    let sandbox = Sandbox::new("exec-json");
    let result = exec_json(&sandbox, &["echo out; echo err >&2; echo data > made.txt; rm -f nothing; exit 4"]);
    for field in ["\"step\":1", "\"exit\":{\"code\":4}", "\"status\":4", "\"stdout\":\"out\\n\"", "\"stderr\":\"err\\n\"", "\"truncated\":false", "\"wrote\":1", "\"deleted\":0", "\"rolled_back\":false"] {
        assert!(result.contains(field), "{field} is missing from {result}");
    }
    assert!(result.contains(&format!("\"cwd\":\"{}\"", sandbox.root.display())), "{result}");

    // A command that fails is still a step that ran, so pirca itself exits with 0.
    assert_eq!(sandbox.pirca(&["exec", "--json", "exit 9"]).status.code(), Some(0));
    // Without --json the status is the command's, as with any shell.
    assert_eq!(sandbox.pirca(&["exec", "exit 9"]).status.code(), Some(9));

    // When pirca cannot run the line at all, the object says why and the status says so too.
    let refused = sandbox.pirca(&["exec", "--json", "--head", "nowhere", "true"]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(text(&refused.stdout).starts_with("{\"error\":{\"kind\":\"usage\",\"message\":\"there is no head named"), "{}", text(&refused.stdout));
}

#[test]
fn long_output_is_cut_in_the_middle_and_kept_whole_on_disk() {
    let sandbox = Sandbox::new("exec-long");
    let result = exec_json(&sandbox, &["--max-output", "400", "seq 1 5000"]);
    assert!(result.contains("\"truncated\":true"), "{result}");
    assert!(result.contains("\"stdout\":\"1\\n2\\n3\\n"), "the beginning is there: {result}");
    assert!(result.contains("4999\\n5000\\n\""), "the end is there: {result}");
    assert!(result.contains("not shown. `pirca output 1` prints all of it.]"), "{result}");
    assert!(result.len() < 1000, "the result stays small: {} bytes", result.len());

    let whole = sandbox.ok(&["output", "1"]);
    assert_eq!(whole.lines().count(), 5000);
    assert!(whole.ends_with("4999\n5000\n"));
    assert!(sandbox.fails(&["output", "7"], 2).contains("there is no step 7"));
    sandbox.pirca(&["run", "--", "true"]);
    assert!(sandbox.fails(&["output", "2"], 2).contains("so its output was not recorded"));
}

#[test]
fn a_line_that_outlives_its_time_limit_is_stopped_and_recorded() {
    let sandbox = Sandbox::new("exec-timeout");
    let result = exec_json(&sandbox, &["--timeout", "0.4", "echo before; echo half > half.txt; sleep 30; echo after"]);
    assert!(result.contains("\"exit\":{\"timed_out\":true}") && result.contains("\"status\":124"), "{result}");
    assert!(result.contains("\"stdout\":\"before\\n\""), "what it printed before the limit is kept: {result}");
    assert!(result.contains("\"stderr\":\"\""), "stopping a line prints nothing of pirca's own: {result}");
    // What it wrote before the limit is part of the step, and --atomic is how to refuse that.
    assert_eq!(sandbox.ok(&["exec", "cat half.txt"]), "half\n");
    sandbox.ok(&["undo", "2"]);
    let atomic = exec_json(&sandbox, &["--atomic", "--timeout", "0.4", "echo half > half.txt; sleep 30"]);
    assert!(atomic.contains("\"rolled_back\":true") && atomic.contains("\"wrote\":0"), "{atomic}");
    assert_eq!(sandbox.ok(&["exec", "ls"]), "");
}

#[test]
fn a_reader_that_leaves_stops_the_command() {
    let sandbox = Sandbox::new("exec-pipe");
    sandbox.ok(&["exec", "--root", ".", "true"]);
    let script = format!("PIRCA_STORE='{}' HOME='{}' '{}' exec yes | head -n 3; echo \"status=${{PIPESTATUS[0]}}\"", sandbox.store.display(), sandbox.home.display(), env!("CARGO_BIN_EXE_pirca"));
    let output = std::process::Command::new("bash").arg("-c").arg(&script).current_dir(&sandbox.root).output().unwrap();
    assert_eq!(text(&output.stdout), "y\ny\ny\nstatus=141\n", "{}", text(&output.stderr));
    assert!(text(&output.stderr).contains("interrupted by signal 13"), "{}", text(&output.stderr));
}

#[test]
fn a_line_whose_directory_is_gone_runs_in_the_root_and_says_so() {
    let sandbox = Sandbox::new("exec-gone");
    let root = sandbox.root.display().to_string();
    sandbox.ok(&["exec", "--root", ".", "mkdir temp && cd temp && rmdir ../temp"]);
    let next = sandbox.pirca(&["exec", "pwd"]);
    assert_eq!(text(&next.stdout), format!("{root}\n"));
    assert!(text(&next.stderr).contains(&format!("pirca: {root}/temp is gone, so this runs in {root}")), "{}", text(&next.stderr));
    // The line reported the root as its directory, so the next one starts there without a word.
    let after = sandbox.pirca(&["exec", "pwd"]);
    assert!(!text(&after.stderr).contains("is gone"), "{}", text(&after.stderr));
}

#[test]
fn output_that_is_not_text_does_not_break_the_json() {
    let sandbox = Sandbox::new("exec-binary");
    let result = exec_json(&sandbox, &[r"printf 'a\000b\377c\033[31m\n'; printf 'caf\303\251 \342\202\254\n' >&2"]);
    assert!(result.contains("\"stdout\":\"a\\u0000b\u{fffd}c\\u001b[31m\\n\""), "{result}");
    assert!(result.contains("\"stderr\":\"café €\\n\""), "{result}");
}

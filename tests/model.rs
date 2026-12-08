//! The property that makes pirca worth trusting, checked against the kernel itself.
//!
//! Random commands create, change, move and delete files in the jail, over several steps, with
//! undo and redo in between. The kernel's overlay decides what the jail shows at the end.
//! pirca works the same answer out on its own, from the layers, in order to commit. After the
//! commit the real directory must be exactly what the jail showed.

mod support;

use support::{text, Random, Sandbox};

/// Lists a directory tree in a form two trees can be compared by: the type and mode of every
/// path, the size and hash of every file, the target of every link. Times and the sizes of
/// directories are left out, because they differ between file systems.
const LISTING: &str = r#"find . -mindepth 1 \( -type f -printf 'f %m %s %p\n' \) -o \( -type l -printf 'l %p -> %l\n' \) -o -printf '%y %m %p\n' | LC_ALL=C sort
find . -type f -perm -u+r -exec sha256sum {} + | LC_ALL=C sort"#;

/// The same for what a patch can carry: files with their content and whether they are
/// executable, and links. No directories, because git does not track them.
const PATCH_LISTING: &str = r#"find . -name .git -prune -o \( -type f -perm -u+x -printf 'x %p\n' \) -o \( -type f -printf 'f %p\n' \) -o \( -type l -printf 'l %p -> %l\n' \) | LC_ALL=C sort
find . -name .git -prune -o -type f -exec sha256sum {} + | LC_ALL=C sort"#;

const DIRS: &[&str] = &["", "d/", "d/e/", "f/", "sp ace/"];
const NAMES: &[&str] = &["a", "b", "c", "ñu", "x y"];
const TEXTS: &[&str] = &["", "one\\ntwo\\nthree\\n", "one\\n2\\nthree\\n", "one\\ntwo\\nthree\\nfour\\nfive\\nsix\\nseven\\neight\\nnine\\nten\\n", "one\\ntwo\\nTHREE\\nfour\\nfive\\nsix\\nseven\\neight\\nnine\\n10\\n", "no newline at the end"];
const BINARY: &[&str] = &["\\000\\001\\002binary", "\\377\\376\\000"];

/// What the generator may use. A patch cannot carry everything a commit can.
#[derive(Clone, Copy)]
struct Limits {
    binary: bool,
    pipes: bool,
    odd_modes: bool,
}

fn quoted(path: &str) -> String {
    format!("'{path}'")
}

fn file(random: &mut Random) -> String {
    format!("{}{}", random.pick(DIRS), random.pick(NAMES))
}

fn dir(random: &mut Random) -> String {
    random.pick(&DIRS[1..]).trim_end_matches('/').to_string()
}

fn content(random: &mut Random, limits: Limits) -> &'static str {
    if limits.binary && random.chance(15) {
        random.pick(BINARY)
    } else {
        random.pick(TEXTS)
    }
}

/// One shell line that does something to the tree. Lines may fail, as real commands do.
fn operation(random: &mut Random, limits: Limits) -> String {
    let (a, b) = (file(random), file(random));
    let (qa, qb) = (quoted(&a), quoted(&b));
    let d = quoted(&dir(random));
    let parent = |path: &str| quoted(path.rsplit_once('/').map_or(".", |(parent, _)| parent));
    let text = content(random, limits);
    match random.below(if limits.pipes { 15 } else { 14 }) {
        0..=2 => format!("mkdir -p {}; printf '{text}' > {qa}", parent(&a)),
        3 => format!("printf '{text}' >> {qa}"),
        4 => format!("rm -f {qa}"),
        5 => format!("rm -rf {d}"),
        6 => format!("mkdir -p {d}"),
        7 => format!("rm -rf {qa}; mkdir -p {qa}; printf '{text}' > {qa}/inner"),
        8 => format!("rm -rf {d}; printf '{text}' > {d}"),
        9 => format!("mv -f {qa} {qb}"),
        10 => format!("ln -sfn {} {qa}", quoted(random.pick(&["a", "d", "../b", "/nowhere"]))),
        11 => {
            let modes: &[&str] = if limits.odd_modes { &["644", "600", "755", "444", "400", "700"] } else { &["644", "755"] };
            format!("chmod {} {qa}", random.pick(modes))
        }
        12 => format!("cp -r {d} {qa}"),
        13 => format!("[ -f {qa} ] && cat {qa} > {qa}.tmp && mv {qa}.tmp {qa}"),
        _ => format!("mkfifo {qa}"),
    }
}

/// Fills the real directory, runs random steps on it, and returns the jail's own listing of
/// the state the head ends on.
fn random_session(sandbox: &Sandbox, seed: u64, limits: Limits, listing: &str) -> String {
    let mut random = Random::new(seed);
    for _ in 0..random.below(8) {
        let path = file(&mut random);
        let text = random.pick(TEXTS).replace("\\n", "\n");
        if !sandbox.root.join(&path).is_dir() && path.rsplit_once('/').is_none_or(|(parent, _)| !sandbox.root.join(parent).is_file()) {
            sandbox.write(&path, &text);
        }
    }

    let mut steps = 0;
    for _ in 0..2 + random.below(5) {
        let script: Vec<String> = (0..1 + random.below(7)).map(|_| operation(&mut random, limits)).collect();
        let output = sandbox.step(&format!("{{ {}\n}} 2>/dev/null; true", script.join("\n")));
        assert!(output.status.success(), "seed {seed}: the step could not run\n{}", text(&output.stderr));
        steps += 1;
        if random.chance(25) {
            sandbox.ok(&["undo"]);
            if random.chance(40) {
                sandbox.ok(&["redo"]);
            }
        }
        if random.chance(10) {
            sandbox.ok(&["goto", &random.below(steps + 1).to_string()]);
        }
    }
    sandbox.step_ok(listing)
}

/// The seeds a test runs. `PIRCA_MODEL_SEEDS` says how many, counted from `first`.
/// `PIRCA_MODEL_SEED` names a single one, which is how a failure is run again.
fn seeds(first: u64) -> std::ops::Range<u64> {
    let number = |name: &str| std::env::var(name).ok().and_then(|text| text.parse::<u64>().ok());
    match number("PIRCA_MODEL_SEED") {
        Some(seed) => seed..seed + 1,
        None => first..first + number("PIRCA_MODEL_SEEDS").unwrap_or(12),
    }
}

#[test]
fn a_commit_leaves_the_real_directory_as_the_jail_showed_it() {
    let limits = Limits { binary: true, pipes: true, odd_modes: true };
    for seed in seeds(0) {
        let sandbox = Sandbox::new("model");
        let in_jail = random_session(&sandbox, seed, limits, LISTING);
        let summary = sandbox.ok(&["diff", "--summary"]);
        sandbox.ok(&["commit"]);
        let real = sandbox.outside(&sandbox.root, LISTING);
        assert_eq!(in_jail, real, "seed {seed}: the commit wrote something other than what the jail showed. The changes were:\n{summary}");
        assert!(sandbox.ok(&["ls"]).starts_with("no open workspaces"), "seed {seed}: the workspace is gone after the commit");
    }
}

#[test]
fn the_patch_applied_by_git_gives_what_the_jail_showed() {
    if std::process::Command::new("git").arg("--version").output().is_err() {
        eprintln!("skipped: git is not installed");
        return;
    }
    let limits = Limits { binary: false, pipes: false, odd_modes: false };
    for seed in seeds(100) {
        let sandbox = Sandbox::new("patch");
        let in_jail = random_session(&sandbox, seed, limits, PATCH_LISTING);
        let patch = sandbox.ok(&["diff"]);

        // The real directory is still as it was, so a copy of it is what the patch applies to.
        let copy = sandbox.beside("copy");
        sandbox.outside(&sandbox.root, &format!("cp -a . '{}'", copy.display()));
        std::fs::write(sandbox.beside("changes.patch"), &patch).unwrap();
        // A session can end where it began, for example after a `goto 0`, or change only
        // directories. The patch is then empty, and git calls an empty patch an error.
        if !patch.is_empty() {
            let applied = sandbox.outside(&copy, "git init -q . && git apply --whitespace=nowarn ../changes.patch 2>&1; echo status=$?");
            assert!(applied.ends_with("status=0\n"), "seed {seed}: git refused the patch: {applied}\n{patch}");
        }
        assert_eq!(in_jail, sandbox.outside(&copy, PATCH_LISTING), "seed {seed}: the patch does not describe the jail's state\n{patch}");
        sandbox.ok(&["discard"]);
    }
}

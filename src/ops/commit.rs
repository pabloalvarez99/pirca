//! Applying a state to the real directory, and ending the workspace.
//!
//! The order of events is what makes a commit safe to interrupt:
//!
//! 1. With every head locked, work out what differs, look for conflicts, read every file
//!    that is about to be written to check it against its manifest, and ask the kernel
//!    whether each directory that gets a change can be written to. Nothing is written yet.
//! 2. Record `committing` in the journal, and wait for the disk to have it.
//! 3. Write. Each file is copied beside its destination and renamed over it.
//! 4. Wait for the disk to have the real directory's file system, then record `committed`.
//! 5. Remove the workspace.
//!
//! If pirca dies during step 3 or 4, the journal says so, and running `commit` again repeats
//! the comparison, finds only what is still missing, and finishes. A commit is therefore not
//! atomic against a crash. It is resumable, and each file changes atomically.
//!
//! A commit can also be stopped in step 3 by something step 1 could not foresee, a disk that
//! fills up for one. Then it says what was left, and there are two ways on: `commit` again
//! once the cause is gone, or `discard --force`, which gives up the rest.

use super::diff::Counts;
use super::{require_layers, transact_alone};
use crate::crash;
use crate::error::{Context, Error, Kind, Result};
use crate::show;
use crate::store::journal::Event;
use crate::store::layer;
use crate::store::tree::Status;
use crate::store::view::{self, Change, Node, NodeKind, Origin, View};
use crate::store::Workspace;
use crate::sys;
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{symlink, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Report {
    /// The step that was committed.
    pub state: usize,
    pub counts: Counts,
    /// Sockets and devices, which cannot be recreated.
    pub skipped: Vec<PathBuf>,
    /// The other heads, and how many of their steps were not part of what was committed.
    pub dropped: Vec<(String, usize)>,
}

/// The changes that would overwrite or delete something in the real directory that changed at
/// or after the start of the step that replaced it. That step may never have seen the newer
/// version, so writing over it could lose it without a trace.
///
/// Both sides of the comparison come from the clock the kernel stamps files with. See
/// [`super::step::tick_after`].
pub fn conflicts(changes: &[Change]) -> Vec<&Change> {
    changes
        .iter()
        .filter(|change| match (&change.before, change.hidden_since_us) {
            // A directory's own stamp moves when a name is added to it or removed from it.
            // What was added or removed is a change of its own, and that one is judged.
            (
                Some(Node {
                    origin: Origin::Real { changed_us },
                    kind,
                    ..
                }),
                Some(hidden_since),
            ) => *kind != NodeKind::Dir && *changed_us >= hidden_since,
            _ => false,
        })
        .collect()
}

/// Applies the state `head` points at to the real directory and ends the workspace.
///
/// With `force`, conflicts are overwritten instead of refused.
pub fn commit(workspace: &Workspace, head: &str, force: bool) -> Result<Report> {
    // From here to the end, nothing else runs in the workspace.
    let (tree, (), _locks) = transact_alone(workspace, "commit", |tree| {
        match &tree.status {
        Status::Open => tree.head(head).map(|_| (Vec::new(), ())),
        Status::Committing(interrupted) if interrupted == head => Ok((Vec::new(), ())),
        Status::Committing(interrupted) => Err(Error::new(Kind::Refused, format!("a commit of head {interrupted:?} was interrupted. Finish it with `pirca commit --head {interrupted}`."))),
        Status::Committed | Status::Discarded => Err(Error::new(Kind::NoWorkspace, "this workspace has ended")),
    }
    })?;
    let state = tree.head(head)?;
    require_layers(workspace, &tree, state, None)?;
    let changes = view::changes(
        &View::base(&workspace.root),
        &View::at(workspace, &tree, state)?,
    )?;

    if !force {
        let conflicts = conflicts(&changes);
        if !conflicts.is_empty() {
            let mut message = format!(
                "{} in {} changed after the step that replaced {} had started:\n",
                show::count(conflicts.len() as u64, "path", "paths"),
                workspace.root.display(),
                if conflicts.len() == 1 { "it" } else { "them" }
            );
            for change in conflicts.iter().take(20) {
                message.push_str(&format!(
                    "  {} {}\n",
                    change.letter(),
                    change.path.display()
                ));
            }
            if conflicts.len() > 20 {
                message.push_str(&format!("  and {} more\n", conflicts.len() - 20));
            }
            message.push_str("Nothing was written. `pirca diff` shows what a commit would write, and `pirca commit --force` writes it over them.");
            return Err(Error::new(Kind::Conflict, message));
        }
    }
    verify(&changes, &workspace.root)?;
    let begun = tree.status != Status::Open;
    // Past this point a failure leaves the real directory partly written.
    let unfinished = |error: Error| {
        let ways = format!("The commit had begun, so part of it may be written to {}. `pirca commit` finishes it once the cause is gone. `pirca discard --force` gives up the rest and leaves what is written.", workspace.root.display());
        Error::new(error.kind, format!("{}\n{ways}", error.message))
    };
    writable(&changes, &workspace.root).map_err(|refused| {
        if begun {
            unfinished(refused)
        } else {
            refused
        }
    })?;
    if !begun {
        workspace.transact(|_| {
            Ok((
                vec![Event::Committing {
                    head: head.to_string(),
                }],
                (),
            ))
        })?;
    }

    crash::point("commit-started", 1);

    let temp_name = format!(
        ".pirca-{}.tmp",
        workspace
            .dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("commit")
    );
    let skipped = apply(&workspace.root, &changes, &temp_name).map_err(unfinished)?;
    File::open(&workspace.root)
        .and_then(|root| sys::sync_filesystem(&root))
        .context(|| format!("flushing {} to disk", workspace.root.display()))
        .map_err(unfinished)?;
    crash::point("commit-written", 1);

    workspace.transact(|tree| {
        Ok((
            vec![Event::Committed {
                state: tree.nodes[state].id,
            }],
            (),
        ))
    })?;
    crash::point("commit-recorded", 1);
    workspace.archive()?;

    let committed = tree.ancestry(state);
    let dropped = tree
        .heads
        .iter()
        .filter(|(name, _)| name.as_str() != head)
        .map(|(name, at)| {
            (
                name.clone(),
                tree.ancestry(*at)
                    .iter()
                    .filter(|number| !committed.contains(number))
                    .count(),
            )
        })
        .collect();
    Ok(Report {
        state,
        counts: Counts::of(&changes),
        skipped,
        dropped,
    })
}

/// Reads every file a commit is about to write and checks it against the hash its step
/// recorded. A layer that a crash tore stops the commit here, before anything is written.
fn verify(changes: &[Change], root: &Path) -> Result<()> {
    let mut buffer = vec![0u8; 1 << 20];
    for change in changes {
        let Some(
            after @ Node {
                kind:
                    NodeKind::File {
                        content: Some(expected),
                        ..
                    },
                ..
            },
        ) = &change.after
        else {
            continue;
        };
        let found = File::open(&after.location)
            .and_then(|file| layer::hash(file, &mut buffer))
            .context(|| format!("reading {}", after.location.display()))?;
        if found != *expected {
            return Err(Error::new(
                Kind::Corrupt,
                format!("{} is not what its step wrote: {} holds {} and its manifest says {}. Nothing was written to {}.", change.path.display(), after.location.display(), found.short(), expected.short(), root.display()),
            ));
        }
    }
    Ok(())
}

/// Asks the kernel whether the real directory lets every change be made, before the first
/// one is. A commit that finds out in the middle leaves the directory partly written.
fn writable(changes: &[Change], root: &Path) -> Result<()> {
    let refuse = |what: String| {
        Err(Error::new(
            Kind::Refused,
            format!("{what} Nothing was written, and the workspace is as it was."),
        ))
    };
    let mut asked = BTreeSet::new();
    for change in changes {
        let target = root.join(&change.path);
        // A name is added, replaced or removed in the directory that holds it. A directory
        // that is not there yet is made by an earlier change, and pirca can write to what
        // it makes.
        if let Some(parent) = target.parent() {
            if asked.insert(parent.to_path_buf())
                && fs::symlink_metadata(parent).is_ok_and(|meta| meta.is_dir())
            {
                if let Err(error) = sys::can_change_dir(parent) {
                    return refuse(format!(
                        "{} cannot be written to: {error}.",
                        parent.display()
                    ));
                }
            }
        }
        // A directory that stays gets the mode its step gave it, and only its owner sets one.
        if let (
            Some(Node {
                kind: NodeKind::Dir,
                ..
            }),
            Some(Node {
                kind: NodeKind::Dir,
                ..
            }),
        ) = (&change.before, &change.after)
        {
            if fs::symlink_metadata(&target)
                .is_ok_and(|meta| meta.is_dir() && meta.uid() != sys::uid())
            {
                return refuse(format!(
                    "the mode of {} cannot be set, because the directory belongs to another user.",
                    target.display()
                ));
            }
        }
    }
    Ok(())
}

/// Makes the real directory match the "after" side of every change. Doing it twice gives the
/// same result as doing it once.
fn apply(root: &Path, changes: &[Change], temp_name: &str) -> Result<Vec<PathBuf>> {
    let mut skipped = Vec::new();

    // First remove what has to go: what a change deletes, and what is of another kind than
    // what the change puts there. Deepest paths first, so that a directory is empty when its
    // turn comes.
    for change in changes.iter().rev() {
        let target = root.join(&change.path);
        let found = match fs::symlink_metadata(&target) {
            Ok(meta) => meta.file_type(),
            // Nothing is there, or the path lies under something that is not a directory yet.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                continue
            }
            Err(error) => return Err(error).context(|| format!("looking at {}", target.display())),
        };
        if change
            .after
            .as_ref()
            .is_some_and(|after| after.kind.is_of(found))
        {
            continue;
        }
        let removed = if found.is_dir() {
            fs::remove_dir(&target)
        } else {
            fs::remove_file(&target)
        };
        removed.context(|| format!("removing {}", target.display()))?;
        crash::point("commit-removed", 1);
    }

    // Then create and replace, parents before children.
    for (index, change) in changes.iter().enumerate() {
        crash::point("commit-write", index + 1);
        let Some(after) = &change.after else { continue };
        let target = root.join(&change.path);
        let temp = target.with_file_name(temp_name);
        let written = match &after.kind {
            NodeKind::Dir => match fs::create_dir(&target) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                made => made,
            },
            NodeKind::File { .. } => (|| {
                let mut source = File::open(&after.location)?;
                let mut copy = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&temp)?;
                io::copy(&mut source, &mut copy)?;
                drop(copy);
                fs::set_permissions(&temp, Permissions::from_mode(after.mode))?;
                // The file keeps the time its command gave it, so that build tools which
                // compare times see the same order outside the jail as inside.
                let meta = source.metadata()?;
                sys::set_mtime(&temp, meta.mtime(), meta.mtime_nsec())?;
                fs::rename(&temp, &target)
            })(),
            NodeKind::Symlink { target: points_to } => (|| {
                match fs::remove_file(&temp) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                    _ => {}
                }
                symlink(points_to, &temp)?;
                fs::rename(&temp, &target)
            })(),
            NodeKind::Pipe => match fs::symlink_metadata(&target) {
                Ok(_) => Ok(()),
                Err(_) => sys::make_pipe(&target, after.mode),
            },
            NodeKind::Other => {
                skipped.push(change.path.clone());
                Ok(())
            }
        };
        written.context(|| format!("writing {}", target.display()))?;
    }

    // Last, give directories their modes, once what they hold is in place.
    for change in changes.iter().rev() {
        if let Some(Node {
            kind: NodeKind::Dir,
            mode,
            ..
        }) = &change.after
        {
            let target = root.join(&change.path);
            fs::set_permissions(&target, Permissions::from_mode(*mode))
                .context(|| format!("setting the mode of {}", target.display()))?;
        }
    }
    Ok(skipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::step::{precise_clock_us, tick_after};
    use crate::store::view::tests::{opaque, whiteout, Fixture};
    use crate::testing::put;
    use std::os::unix::fs::symlink;

    /// Applies the fixture's changes to its real directory and checks that nothing differs
    /// afterwards, and that applying again changes nothing either.
    fn commit_and_check(fixture: &Fixture) {
        let changes = fixture.changes();
        assert!(!changes.is_empty(), "the fixture has something to commit");
        verify(&changes, &fixture.real()).unwrap();
        for round in 0..2 {
            apply(&fixture.real(), &changes, ".pirca-test.tmp").unwrap();
            assert_eq!(fixture.summary(), Vec::<String>::new(), "round {round}");
        }
    }

    #[test]
    fn a_commit_makes_the_real_directory_match_the_view() {
        let mut fixture = Fixture::new(&[
            ("keep.txt", "same"),
            ("edit.txt", "old"),
            ("gone.txt", "bye"),
            ("docs/a.md", "a"),
            ("docs/deep/b.md", "b"),
            ("out/stale.o", "old"),
            ("was-file", "f"),
            ("was-dir/inner/x", "i"),
        ]);
        symlink("docs", fixture.real().join("link")).unwrap();
        fixture.layer(100, |layer| {
            put(&layer.join("edit.txt"), "new");
            put(&layer.join("new/deep/file.txt"), "hi");
            whiteout(&layer.join("gone.txt"));
            whiteout(&layer.join("docs"));
            opaque(&layer.join("out"));
            put(&layer.join("out/fresh.o"), "new");
            opaque(&layer.join("was-file"));
            put(&layer.join("was-file/now.txt"), "n");
            put(&layer.join("was-dir"), "now a file");
            symlink("out", layer.join("link")).unwrap();
            symlink("../elsewhere", layer.join("dangling")).unwrap();
            sys::make_pipe(&layer.join("queue"), 0o600).unwrap();
        });
        commit_and_check(&fixture);
        let real = fixture.real();
        assert_eq!(fs::read_to_string(real.join("edit.txt")).unwrap(), "new");
        assert_eq!(fs::read_to_string(real.join("keep.txt")).unwrap(), "same");
        assert_eq!(
            fs::read_to_string(real.join("was-dir")).unwrap(),
            "now a file"
        );
        assert_eq!(fs::read_link(real.join("link")).unwrap(), Path::new("out"));
        assert!(
            !real.join("docs").exists()
                && !real.join("gone.txt").exists()
                && !real.join("out/stale.o").exists()
        );
        let leftovers: Vec<_> = fs::read_dir(&real)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".pirca-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "no temporary files stay behind: {leftovers:?}"
        );
    }

    #[test]
    fn modes_and_times_survive_a_commit() {
        // Modes that shut their owner out need the user namespace the binary works from, so
        // `tests/cli.rs` covers them.
        let mut fixture = Fixture::new(&[("run.sh", "#!/bin/sh\n"), ("notes.txt", "old")]);
        fixture.layer(100, |layer| {
            put(&layer.join("run.sh"), "#!/bin/sh\nexit 0\n");
            fs::set_permissions(layer.join("run.sh"), Permissions::from_mode(0o755)).unwrap();
            sys::set_mtime(&layer.join("run.sh"), 1_500_000_000, 123_000_000).unwrap();
            put(&layer.join("notes.txt"), "new");
            fs::set_permissions(layer.join("notes.txt"), Permissions::from_mode(0o444)).unwrap();
            put(&layer.join("private/key"), "k");
            fs::set_permissions(layer.join("private/key"), Permissions::from_mode(0o600)).unwrap();
            fs::set_permissions(layer.join("private"), Permissions::from_mode(0o700)).unwrap();
        });
        commit_and_check(&fixture);
        let real = fixture.real();
        let script = fs::metadata(real.join("run.sh")).unwrap();
        assert_eq!(
            (script.mode() & 0o7777, script.mtime(), script.mtime_nsec()),
            (0o755, 1_500_000_000, 123_000_000)
        );
        let mode = |path: &str| fs::metadata(real.join(path)).unwrap().mode() & 0o7777;
        assert_eq!(
            (mode("notes.txt"), mode("private"), mode("private/key")),
            (0o444, 0o700, 0o600)
        );
    }

    #[test]
    fn a_torn_layer_stops_the_commit_before_anything_is_written() {
        let mut fixture = Fixture::new(&[("a.txt", "real")]);
        fixture.layer(100, |layer| {
            put(&layer.join("a.txt"), "what the step wrote");
            put(&layer.join("b.txt"), "also new");
        });
        let changes = fixture.changes();
        fs::write(
            &changes[0].after.as_ref().unwrap().location,
            "what a crash left there",
        )
        .unwrap();
        let error = verify(&changes, &fixture.real()).unwrap_err();
        assert_eq!(error.kind, Kind::Corrupt);
        assert_eq!(
            fs::read_to_string(fixture.real().join("a.txt")).unwrap(),
            "real"
        );
        assert!(!fixture.real().join("b.txt").exists());
    }

    #[test]
    fn a_real_file_that_changed_before_the_step_started_is_no_conflict() {
        let mut fixture = Fixture::new(&[("a.txt", "real"), ("gone.txt", "real")]);
        // What a script does: write a file, then call pirca at once.
        put(
            &fixture.real().join("a.txt"),
            "edited a moment before the step",
        );
        let started = tick_after(precise_clock_us());
        fixture.layer(started, |layer| {
            put(&layer.join("a.txt"), "the step's version");
            whiteout(&layer.join("gone.txt"));
            put(&layer.join("new.txt"), "new");
        });
        assert!(conflicts(&fixture.changes()).is_empty());
    }

    #[test]
    fn a_real_file_that_changed_after_the_step_started_is_a_conflict() {
        let mut fixture = Fixture::new(&[
            ("edit.txt", "real"),
            ("gone.txt", "real"),
            ("quiet.txt", "real"),
            ("dir/inner.txt", "real"),
        ]);
        let started = tick_after(precise_clock_us());
        fixture.layer(started, |layer| {
            put(&layer.join("edit.txt"), "the step's version");
            put(&layer.join("quiet.txt"), "the step's version");
            put(&layer.join("new.txt"), "the step's file");
            whiteout(&layer.join("gone.txt"));
            whiteout(&layer.join("dir"));
        });
        // Someone else works in the real directory while the workspace is open.
        put(&fixture.real().join("edit.txt"), "someone else's edit");
        put(&fixture.real().join("gone.txt"), "someone else's edit");
        put(&fixture.real().join("new.txt"), "someone else's file");
        put(
            &fixture.real().join("dir/late.txt"),
            "added after the step deleted the directory",
        );
        put(
            &fixture.real().join("unrelated.txt"),
            "not touched by any step",
        );

        let changes = fixture.changes();
        let found: Vec<String> = conflicts(&changes)
            .iter()
            .map(|change| format!("{} {}", change.letter(), change.path.display()))
            .collect();
        assert_eq!(
            found,
            ["D dir/late.txt", "M edit.txt", "D gone.txt", "M new.txt"]
        );
    }
}

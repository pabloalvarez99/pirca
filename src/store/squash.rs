//! One layer that stands for many.
//!
//! A state is the real directory with one layer on it for every step that changed something.
//! The kernel takes a limited number of layers in one mount: about 440 with the names pirca
//! gives them, and 500 at the very most. A session of an agent can be longer than that.
//!
//! So when a state has more than [`MOST`] layers, the oldest are combined into one directory,
//! a squash, and the mount gets the squash in their place. The squash holds what [`View`]
//! works out from the manifests: for every path, the word of the newest layer that says
//! something about it. No file is copied. Each one is a second name, a hard link, for the
//! file in the layer it comes from.
//!
//! A squash is a cache. It is named by the state it stands for, and every head above that
//! state can use it. Only a mount reads it: `diff`, `commit` and `verify` go on reading the
//! layers. It can be removed whenever no command runs on it, and it is built again when one
//! needs it.
//!
//! Two locks keep that safe with no daemon. Whoever builds or removes a squash holds a lock
//! on the directory that holds them all, so one process at a time does either. A command
//! holds a shared lock on the squash it runs on for as long as it runs, and a squash that is
//! locked is not removed.

use super::journal::StateId;
use super::layer::{self, Item, Manifest, What};
use super::tree::Tree;
use super::view::{Merged, View};
use super::Workspace;
use crate::error::{Context, Result};
use crate::sys;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The most layers a mount is given, a squash counted as one.
const MOST: usize = 128;
/// How many of the newest layers a new squash leaves out. A head that goes back this many
/// steps or fewer still stands on the squash, and so does every lane of a race from there.
const APART: usize = 16;

/// The two limits in force. A debug build takes them from `PIRCA_SQUASH`, as `MOST` or
/// `MOST:APART`, so that a test can make every step build a squash.
fn limits() -> (usize, usize) {
    #[cfg(debug_assertions)]
    if let Ok(text) = std::env::var("PIRCA_SQUASH") {
        let (most, apart) = text.split_once(':').unwrap_or((&text, "0"));
        if let (Ok(most), Ok(apart)) = (most.parse::<usize>(), apart.parse::<usize>()) {
            if apart < most {
                return (most, apart);
            }
        }
        panic!("PIRCA_SQUASH={text} is not MOST or MOST:APART with APART below MOST");
    }
    (MOST, APART)
}

/// What a mount of a state puts between a step's own writes and the real directory.
pub struct Below {
    /// The names of the layers, newest first.
    pub layers: Vec<String>,
    /// What stands for every layer older than those, when the state has too many for one mount.
    pub squash: Option<Held>,
}

/// A squash that stays where it is for as long as this value lives.
pub struct Held {
    pub dir: PathBuf,
    _lock: File,
}

/// The name of the squash that stands for the layers of a state.
fn name_of(state: &StateId) -> String {
    state.to_string()[..16].to_string()
}

fn is_name(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The squashes that are on disk, by name.
fn built(dir: &Path) -> BTreeSet<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return BTreeSet::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_name(name))
        .collect()
}

/// Takes the shared lock on a squash, if it is there.
fn hold(dir: &Path) -> io::Result<Option<Held>> {
    let lock = match File::open(dir) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    sys::lock_file(&lock, false, true)?;
    // While this waited, the squash can have been removed, and built again under the same
    // name. The lock then is on a directory that nothing names any more.
    let named = match fs::metadata(dir) {
        Ok(named) => named.ino(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok((named == lock.metadata()?.ino()).then(|| Held {
        dir: dir.to_path_buf(),
        _lock: lock,
    }))
}

/// The lock of whoever builds or removes squashes in a workspace.
fn alone(dir: &Path) -> io::Result<File> {
    fs::create_dir_all(dir)?;
    let lock = File::open(dir)?;
    sys::lock_file(&lock, true, true)?;
    Ok(lock)
}

/// The layers and the squash to mount for `state`. Builds a squash when the state has more
/// layers than one mount is given and none that is on disk will do.
///
/// A squash is built from every layer behind it, so `whole` is asked first whether they are
/// all there. A squash that is on disk was built from them, and is taken as it is.
pub fn below(
    workspace: &Workspace,
    tree: &Tree,
    state: usize,
    whole: &dyn Fn() -> Result<()>,
) -> Result<Below> {
    let (most, apart) = limits();
    // The steps behind the state that changed something, newest first.
    let steps: Vec<(usize, &str)> = tree
        .ancestry(state)
        .into_iter()
        .filter_map(|number| {
            Some((
                number,
                tree.nodes[number]
                    .step
                    .as_ref()?
                    .layer
                    .as_ref()?
                    .id
                    .as_str(),
            ))
        })
        .collect();
    let newest = |count: usize| {
        steps[..count]
            .iter()
            .map(|(_, id)| id.to_string())
            .collect()
    };
    if steps.len() <= most {
        return Ok(Below {
            layers: newest(steps.len()),
            squash: None,
        });
    }
    let dir = workspace.squash_dir();
    // A squash at the step with `kept` newer layers leaves `kept` layers and itself to mount.
    let usable = || -> io::Result<Option<(usize, Held)>> {
        let built = built(&dir);
        for (kept, (number, _)) in steps.iter().enumerate().take(most) {
            let name = name_of(&tree.nodes[*number].id);
            if built.contains(&name) {
                if let Some(held) = hold(&dir.join(name))? {
                    return Ok(Some((kept, held)));
                }
            }
        }
        Ok(None)
    };
    let combining = || format!("combining the layers behind step {state}");
    let (kept, held) = match usable().context(combining)? {
        Some(found) => found,
        None => {
            let _alone = alone(&dir).context(combining)?;
            // Another process may have built one while this waited to be alone.
            match usable().context(combining)? {
                Some(found) => found,
                None => {
                    whole()?;
                    let built = build(workspace, tree, steps[apart].0, &dir);
                    (apart, built.context(combining)?)
                }
            }
        }
    };
    Ok(Below {
        layers: newest(kept),
        squash: Some(held),
    })
}

/// Builds the squash for the layers of `state`, and removes the ones no head stands on.
/// The caller is alone.
fn build(workspace: &Workspace, tree: &Tree, state: usize, dir: &Path) -> io::Result<Held> {
    let view = View::at(workspace, tree, state).map_err(|error| io::Error::other(error.message))?;
    let name = name_of(&tree.nodes[state].id);
    let staging = dir.join(format!("{name}.new"));
    // What a builder that died left.
    layer::remove_tree(&staging)?;
    fs::create_dir(&staging)?;
    write(&view.merged(), &staging)?;
    fs::rename(&staging, dir.join(&name))?;
    let held = hold(&dir.join(&name))?
        .ok_or_else(|| io::Error::other("the squash was removed as soon as it was built"))?;
    tidy(tree, dir);
    Ok(held)
}

/// Writes one layer out of many into the empty directory `into`.
fn write(merged: &[Merged], into: &Path) -> io::Result<()> {
    let mut directories = Vec::new();
    for item in merged {
        let (from, to) = (item.layer.join(&item.path), into.join(&item.path));
        match item.what {
            What::Dir { opaque } => {
                fs::create_dir(&to)?;
                directories.push((from, to, item.mode, *opaque));
            }
            // A second name for the layer's own file, link, pipe or mark of deletion.
            What::File { .. } | What::Symlink { .. } | What::Whiteout | What::Special => {
                fs::hard_link(&from, &to)?
            }
        }
    }
    // A directory gets its mode and its time once it is full. A name put into it changes
    // its time, and its mode can be one that lets nothing in.
    for (from, to, mode, opaque) in directories.into_iter().rev() {
        for name in sys::list_xattrs(&from)?
            .into_iter()
            .filter(|name| layer::is_users_own(name))
        {
            if let Some(value) = sys::get_xattr(&from, &name)? {
                sys::set_xattr(&to, &name, &value)?;
            }
        }
        if opaque {
            layer::set_opaque(&to)?;
        }
        fs::set_permissions(&to, fs::Permissions::from_mode(mode))?;
        let source = fs::metadata(&from)?;
        sys::set_mtime(&to, source.mtime(), source.mtime_nsec())?;
    }
    Ok(())
}

/// Removes every squash that no head stands on and no command runs on, and what a process
/// that died while building or removing one left. The caller is alone. This is housekeeping:
/// what cannot be removed now stays for the next time.
fn tidy(tree: &Tree, dir: &Path) {
    let built = built(dir);
    let wanted: BTreeSet<String> = tree
        .heads
        .values()
        .filter_map(|at| {
            tree.ancestry(*at)
                .into_iter()
                .map(|number| name_of(&tree.nodes[number].id))
                .find(|name| built.contains(name))
        })
        .collect();
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_name(&name) && !wanted.contains(&name) {
            remove(&entry.path());
        } else if !is_name(&name) {
            let _ = layer::remove_tree(&entry.path());
        }
    }
}

/// Removes a squash unless a command runs on it. The caller is alone.
fn remove(squash: &Path) -> bool {
    let Ok(lock) = File::open(squash) else {
        return false;
    };
    if !sys::lock_file(&lock, true, false).unwrap_or(false) {
        return false;
    }
    // Out of the way first, so that nobody finds half of one.
    let going = squash.with_extension("old");
    fs::rename(squash, &going).is_ok() && layer::remove_tree(&going).is_ok()
}

/// The manifest of the one layer that many make.
fn manifest_of(merged: Vec<Merged>) -> Manifest {
    Manifest {
        items: merged
            .into_iter()
            .map(|merged| Item {
                path: merged.path,
                mode: merged.mode,
                what: merged.what.clone(),
            })
            .collect(),
    }
}

/// What `verify` learns about one squash.
pub struct Checked {
    /// The step whose state the squash stands for.
    pub step: usize,
    /// `None` when the squash holds what its layers hold. Otherwise, the paths where it does
    /// not, as the manifest it should have and the one it has.
    pub differs: Option<(Manifest, Manifest)>,
    /// Whether a squash that differs was removed. One that a command runs on stays.
    pub removed: bool,
}

/// Reads every squash again and compares it with the layers it stands for. One that differs
/// is removed: it is a cache, and the next command that needs it builds it again.
pub fn check(workspace: &Workspace, tree: &Tree) -> Result<Vec<Checked>> {
    let dir = workspace.squash_dir();
    let mut checked = Vec::new();
    for name in built(&dir) {
        let Some(step) = tree.nodes.iter().position(|node| name_of(&node.id) == name) else {
            continue;
        };
        let Some(held) =
            hold(&dir.join(&name)).context(|| format!("locking the squash of step {step}"))?
        else {
            continue;
        };
        // A layer that is damaged is reported as such, and says nothing about the squash.
        let Ok(view) = View::at(workspace, tree, step) else {
            continue;
        };
        let expected = manifest_of(view.merged());
        let found = layer::scan(&held.dir)?;
        let differs = (found.digest() != expected.digest()).then_some((expected, found));
        let mut removed = false;
        if differs.is_some() {
            drop(held);
            removed = alone(&dir).is_ok_and(|_alone| remove(&dir.join(&name)));
        }
        checked.push(Checked {
            step,
            differs,
            removed,
        });
    }
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::view::tests::{opaque, whiteout, Fixture};
    use crate::testing::put;

    /// Writes the layers of the fixture as one layer and returns where.
    fn squashed(fixture: &Fixture) -> PathBuf {
        let into = fixture.dir.path().join("squash");
        fs::create_dir(&into).unwrap();
        write(&fixture.view.merged(), &into).unwrap();
        into
    }

    fn kind(path: &Path) -> layer::Kind {
        layer::list(path.parent().unwrap())
            .unwrap()
            .into_iter()
            .find(|entry| Some(entry.name.as_os_str()) == path.file_name())
            .unwrap()
            .kind
    }

    #[test]
    fn a_squash_holds_the_newest_word_about_every_path() {
        let mut fixture = Fixture::new(&[]);
        fixture.layer(100, |layer| {
            put(&layer.join("a.txt"), "old");
            put(&layer.join("d/kept.txt"), "kept");
            put(&layer.join("d/over.txt"), "old");
            put(&layer.join("gone.txt"), "x");
            put(&layer.join("was-dir/inner.txt"), "x");
            put(&layer.join("emptied/old.txt"), "x");
        });
        fixture.layer(200, |layer| {
            put(&layer.join("a.txt"), "new");
            put(&layer.join("d/over.txt"), "new");
            whiteout(&layer.join("gone.txt"));
            put(&layer.join("was-dir"), "now a file");
            opaque(&layer.join("emptied"));
            put(&layer.join("emptied/fresh.txt"), "fresh");
            std::os::unix::fs::symlink("a.txt", layer.join("link")).unwrap();
        });
        fixture.layer(300, |layer| {
            // A directory where the layer under it says the name is deleted.
            put(&layer.join("gone.txt/inside.txt"), "y");
            whiteout(&layer.join("d/kept.txt"));
        });
        let squash = squashed(&fixture);
        let read = |path: &str| fs::read_to_string(squash.join(path)).unwrap();
        assert_eq!(
            (
                read("a.txt"),
                read("d/over.txt"),
                read("was-dir"),
                read("emptied/fresh.txt")
            ),
            (
                "new".into(),
                "new".into(),
                "now a file".into(),
                "fresh".into()
            )
        );
        assert!(
            !squash.join("emptied/old.txt").exists(),
            "a directory that replaced another does not show what the other held"
        );
        assert_eq!(
            kind(&squash.join("emptied")),
            layer::Kind::Dir { opaque: true }
        );
        assert_eq!(
            kind(&squash.join("d")),
            layer::Kind::Dir { opaque: false },
            "a directory that merged still lets the real one show"
        );
        assert_eq!(
            kind(&squash.join("d/kept.txt")),
            layer::Kind::Whiteout,
            "a deletion stays, for the real directory may have the name"
        );
        assert_eq!(
            kind(&squash.join("gone.txt")),
            layer::Kind::Dir { opaque: true },
            "a directory over a deleted name shows nothing older"
        );
        assert_eq!(
            fs::read_link(squash.join("link")).unwrap(),
            Path::new("a.txt")
        );
        assert_eq!(
            layer::scan(&squash).unwrap(),
            manifest_of(fixture.view.merged())
        );
    }

    #[test]
    fn nothing_is_copied() {
        let mut fixture = Fixture::new(&[]);
        fixture.layer(100, |layer| {
            put(&layer.join("src/big.bin"), "the bytes of a large file")
        });
        let squash = squashed(&fixture);
        let (in_squash, in_layer) = (
            fs::metadata(squash.join("src/big.bin")).unwrap(),
            fs::metadata(fixture.dir.path().join("layer-0/src/big.bin")).unwrap(),
        );
        assert_eq!(
            (in_squash.ino(), in_squash.nlink()),
            (in_layer.ino(), 2),
            "the file in the squash is a second name for the one in the layer"
        );
    }

    #[test]
    fn a_directory_looks_as_its_newest_layer_left_it() {
        let mut fixture = Fixture::new(&[]);
        fixture.layer(100, |layer| {
            put(&layer.join("d/one.txt"), "1");
            fs::set_permissions(layer.join("d"), fs::Permissions::from_mode(0o700)).unwrap();
        });
        fixture.layer(200, |layer| {
            put(&layer.join("d/two.txt"), "2");
            fs::set_permissions(layer.join("d"), fs::Permissions::from_mode(0o750)).unwrap();
            sys::set_xattr(&layer.join("d"), "user.note", b"kept").unwrap();
            sys::set_mtime(&layer.join("d"), 1_600_000_000, 123_000_000).unwrap();
        });
        let squash = squashed(&fixture);
        let meta = fs::metadata(squash.join("d")).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o750);
        assert_eq!(
            (meta.mtime(), meta.mtime_nsec()),
            (1_600_000_000, 123_000_000)
        );
        assert_eq!(
            sys::get_xattr(&squash.join("d"), "user.note")
                .unwrap()
                .as_deref(),
            Some(&b"kept"[..])
        );
        assert!(squash.join("d/one.txt").exists() && squash.join("d/two.txt").exists());
    }

    #[test]
    fn names_tell_squashes_from_what_a_dead_process_left() {
        assert!(is_name("c705ca386f6cb7b5"));
        for other in [
            "c705ca386f6cb7b5.new",
            "c705ca386f6cb7b5.old",
            "c705",
            "c705ca386f6cb7bz",
        ] {
            assert!(!is_name(other), "{other}");
        }
    }
}

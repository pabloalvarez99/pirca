//! What a command would find in a directory, worked out without building the jail.
//!
//! Completion has to offer the files a command will see, and those are not the host's. The
//! root directory shows the state of the transaction, the home directory is the workspace's
//! own, and most of the machine is not there at all. This module reads the same mount table
//! that `policy` hands to the jail and answers one question from it: what is in this
//! directory of the jail.
//!
//! It is exact for the root directory, where it matters. Elsewhere it approximates in two
//! places, and the worst either can do is make completion offer a name that is not there or
//! miss one that is. A toolchain directory is listed as the real one, without what earlier
//! steps installed into it. A symbolic link in a system directory is followed on the host.

use crate::error::Result;
use crate::jail::Mount;
use crate::policy::{self, Dirs};
use crate::store::tree::Tree;
use crate::store::view::{Level, NodeKind, View};
use crate::store::Workspace;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

/// One entry of a directory of the jail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub name: String,
    pub is_dir: bool,
    /// A file that can be run as a command.
    pub runnable: bool,
}

/// The view of the machine that the commands of one state get.
pub struct Inside {
    root: PathBuf,
    view: View,
    mounts: Vec<Mount>,
}

/// Where a path of the jail leads.
enum Place<'a> {
    /// A directory of the transaction, with its path in the jail.
    Level(Level<'a>, PathBuf),
    /// A path of the host that the jail shows as it is.
    Host(PathBuf),
    /// The devices every jail has.
    Devices,
    /// A directory with nothing in it but what is mounted below it.
    Bare,
    /// Nothing, or something that is not a directory.
    Nothing,
}

/// How many symbolic links one lookup follows before it gives up, as the kernel does.
const HOPS: usize = 16;

const DEVICES: &[&str] = &["full", "null", "ptmx", "random", "tty", "urandom", "zero"];

/// Resolves `.` and `..` by the text of the path, which is how a shell's `cd` reads them.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// Where a mount puts something, for the mounts that create the place they are put at.
fn creates(mount: &Mount) -> Option<&Path> {
    match mount {
        Mount::Proc => Some(Path::new("/proc")),
        Mount::Sys => Some(Path::new("/sys")),
        Mount::Dev { .. } => Some(Path::new("/dev")),
        // Hiding a path does not make it exist.
        Mount::Mask { .. } => None,
        placed => placed.target(),
    }
}

impl Inside {
    /// The jail as the commands that `head` runs at `state` see it.
    pub fn at(workspace: &Workspace, tree: &Tree, head: &str, state: usize) -> Result<Inside> {
        let (layers, home, tmp) = (
            workspace.layers_dir(),
            workspace.home_dir(),
            workspace.tmp_dir(head)?,
        );
        // Only the table is wanted, so nothing is created for the views that would be written to.
        let spec = policy::spec(
            &tree.opened.policy,
            &Dirs {
                root: &workspace.root,
                layers: &layers,
                squash: None,
                home: &home,
                tmp: &tmp,
            },
            &[],
            &mut |_| Ok(PathBuf::new()),
        )?;
        Ok(Inside {
            root: workspace.root.clone(),
            view: View::at(workspace, tree, state)?,
            mounts: spec.mounts,
        })
    }

    /// Follows `path`, which is normalized, to what the jail has there. The last mount in the
    /// table that covers a path decides what is at it, as in the jail.
    fn place(&self, path: &Path, hops: usize) -> Place<'_> {
        if hops > HOPS {
            return Place::Nothing;
        }
        // With no mount at or above it, a path exists only as the parent of a mount.
        let mut place = if self
            .mounts
            .iter()
            .filter_map(creates)
            .any(|target| target.starts_with(path))
        {
            Place::Bare
        } else {
            Place::Nothing
        };
        for mount in &self.mounts {
            let target = match mount {
                Mount::Mask { target } => target.as_path(),
                other => creates(other).expect("every other mount creates its target"),
            };
            let Ok(below) = path.strip_prefix(target) else {
                continue;
            };
            let at_target = below.as_os_str().is_empty();
            place = match mount {
                Mount::Bind { source, .. } => Place::Host(source.join(below)),
                Mount::Overlay { target, .. } if *target == self.root => {
                    self.transaction(below, hops)
                }
                Mount::Overlay { base, .. } => Place::Host(base.join(below)),
                Mount::Symlink { target, points_to } => {
                    let parent = target.parent().unwrap_or(Path::new("/"));
                    self.place(&normalize(&parent.join(points_to).join(below)), hops + 1)
                }
                Mount::Dev { .. } if at_target => Place::Devices,
                Mount::Proc | Mount::Sys | Mount::Tmpfs { .. } if at_target => Place::Bare,
                _ => Place::Nothing,
            };
        }
        place
    }

    /// Follows a path of the transaction, given relative to the root.
    fn transaction(&self, below: &Path, hops: usize) -> Place<'_> {
        let mut level = self.view.top();
        let mut walked = self.root.clone();
        let mut parts = below.components();
        while let Some(part) = parts.next() {
            let name = part.as_os_str();
            match level.node(name).ok().flatten().map(|node| node.kind) {
                Some(NodeKind::Dir) => {
                    level = level.enter(name);
                    walked.push(name);
                }
                // A link leads somewhere else in the jail, maybe outside the transaction.
                Some(NodeKind::Symlink { target }) => {
                    let rest: PathBuf = parts.collect();
                    return self.place(&normalize(&walked.join(target).join(rest)), hops + 1);
                }
                _ => return Place::Nothing,
            }
        }
        Place::Level(level, walked)
    }

    /// True when `path` is a directory in the jail.
    pub fn is_dir(&self, path: &Path) -> bool {
        match self.place(&normalize(path), 0) {
            Place::Level(..) | Place::Devices | Place::Bare => true,
            Place::Host(host) => host.is_dir(),
            Place::Nothing => false,
        }
    }

    /// The entries of a directory of the jail, by name. Empty when there is no such directory
    /// or it cannot be read.
    pub fn list(&self, dir: &Path) -> Vec<Listed> {
        let dir = normalize(dir);
        let mut found = BTreeMap::new();
        let mut add = |name: &OsStr, is_dir: bool, runnable: bool| {
            let name = name.to_string_lossy().into_owned();
            found.entry(name.clone()).or_insert(Listed {
                name,
                is_dir,
                runnable,
            });
        };
        // What is mounted below a directory shows in it, whatever the directory itself holds.
        for target in self.mounts.iter().filter_map(creates) {
            let Ok(below) = target.strip_prefix(&dir) else {
                continue;
            };
            let mut parts = below.components();
            let Some(Component::Normal(name)) = parts.next() else {
                continue;
            };
            // A mount two levels down still needs its parent, which is then a directory.
            add(name, parts.next().is_some() || self.is_dir(target), false);
        }
        match self.place(&dir, 0) {
            Place::Level(level, walked) => {
                for (name, node) in level.list().unwrap_or_default() {
                    match &node.kind {
                        NodeKind::Dir => add(&name, true, false),
                        NodeKind::Symlink { target } => {
                            add(&name, self.is_dir(&walked.join(target)), false)
                        }
                        NodeKind::File { .. } => add(&name, false, node.mode & 0o111 != 0),
                        _ => add(&name, false, false),
                    }
                }
            }
            Place::Host(host) => {
                for entry in fs::read_dir(&host).into_iter().flatten().flatten() {
                    // Following a link says what the name leads to, which is what matters here.
                    let Ok(meta) = fs::metadata(entry.path()).or_else(|_| entry.metadata()) else {
                        continue;
                    };
                    add(
                        &entry.file_name(),
                        meta.is_dir(),
                        meta.is_file() && meta.permissions().mode() & 0o111 != 0,
                    );
                }
            }
            Place::Devices => DEVICES
                .iter()
                .for_each(|name| add(OsStr::new(name), false, false)),
            Place::Bare | Place::Nothing => {}
        }
        found.into_values().collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::store::view::tests::{whiteout, Fixture};
    use crate::testing::{put, TempDir};
    use std::os::unix::fs::symlink;

    fn names(listed: &[Listed]) -> Vec<String> {
        listed
            .iter()
            .map(|entry| {
                format!(
                    "{}{}",
                    entry.name,
                    if entry.is_dir {
                        "/"
                    } else if entry.runnable {
                        "*"
                    } else {
                        ""
                    }
                )
            })
            .collect()
    }

    /// A jail whose root is the fixture's real directory, with a private home, a system
    /// directory, a link at the top level and a hidden file.
    pub(crate) fn jail(fixture: Fixture) -> (Inside, TempDir) {
        let outside = fixture.dir.path().to_path_buf();
        put(&outside.join("home/.profile"), "");
        put(&outside.join("system/bin/tool"), "#!/bin/sh\n");
        fs::set_permissions(
            outside.join("system/bin/tool"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        put(&outside.join("system/share/doc.txt"), "");
        let root = fixture.real();
        let mounts = vec![
            Mount::Bind {
                source: outside.join("system"),
                target: "/usr".into(),
                writable: false,
            },
            Mount::Symlink {
                target: "/bin".into(),
                points_to: "usr/bin".into(),
            },
            Mount::Proc,
            Mount::Dev { shm_mb: 1 },
            Mount::Tmpfs {
                target: "/run".into(),
                size_mb: 1,
                mode: 0o755,
            },
            Mount::Bind {
                source: outside.join("home"),
                target: "/home/me".into(),
                writable: true,
            },
            Mount::Overlay {
                target: "/home/me/project".into(),
                base: root.clone(),
                lower_dir: PathBuf::new(),
                lower_names: Vec::new(),
                squash: None,
                scratch: PathBuf::new(),
            },
            Mount::Mask {
                target: "/home/me/project/secrets".into(),
            },
        ];
        // The jail shows the root at another path than the host has it, to tell the two apart.
        (
            Inside {
                root: "/home/me/project".into(),
                view: fixture.view,
                mounts,
            },
            fixture.dir,
        )
    }

    #[test]
    fn the_root_shows_the_transaction_and_not_the_real_directory() {
        let mut fixture = Fixture::new(&[
            ("kept.txt", "k"),
            ("gone.txt", "g"),
            ("src/old.rs", ""),
            ("secrets/key", "s"),
        ]);
        fixture.layer(1, |layer| {
            put(&layer.join("new.txt"), "n");
            put(&layer.join("src/new.rs"), "");
            put(&layer.join("run.sh"), "#!/bin/sh\n");
            fs::set_permissions(layer.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
            whiteout(&layer.join("gone.txt"));
        });
        let (inside, _kept) = jail(fixture);
        assert_eq!(
            names(&inside.list(Path::new("/home/me/project"))),
            ["kept.txt", "new.txt", "run.sh*", "secrets/", "src/"]
        );
        assert_eq!(
            names(&inside.list(Path::new("/home/me/project/src"))),
            ["new.rs", "old.rs"]
        );
        assert_eq!(
            names(&inside.list(Path::new("/home/me/project/src/../src/."))),
            ["new.rs", "old.rs"]
        );
        assert!(
            inside
                .list(Path::new("/home/me/project/secrets"))
                .is_empty(),
            "a masked directory is empty"
        );
        assert!(inside
            .list(Path::new("/home/me/project/kept.txt"))
            .is_empty());
        assert!(inside
            .list(Path::new("/home/me/project/nowhere"))
            .is_empty());
        assert!(inside.is_dir(Path::new("/home/me/project/src")));
        assert!(!inside.is_dir(Path::new("/home/me/project/gone.txt")));
        assert!(!inside.is_dir(Path::new("/home/me/project/new.txt")));
    }

    #[test]
    fn outside_the_root_only_what_is_mounted_exists() {
        let (inside, _kept) = jail(Fixture::new(&[("a.txt", "a")]));
        assert_eq!(
            names(&inside.list(Path::new("/"))),
            ["bin/", "dev/", "home/", "proc/", "run/", "usr/"]
        );
        assert_eq!(names(&inside.list(Path::new("/home"))), ["me/"]);
        assert_eq!(
            names(&inside.list(Path::new("/home/me"))),
            [".profile", "project/"]
        );
        assert_eq!(names(&inside.list(Path::new("/usr"))), ["bin/", "share/"]);
        assert_eq!(
            names(&inside.list(Path::new("/bin"))),
            ["tool*"],
            "a link at the top level leads into the system directory"
        );
        assert_eq!(names(&inside.list(Path::new("/dev"))), DEVICES);
        assert!(inside.list(Path::new("/run")).is_empty());
        assert!(
            inside.list(Path::new("/etc")).is_empty(),
            "the host has it, the jail does not"
        );
        assert!(
            inside.is_dir(Path::new("/"))
                && inside.is_dir(Path::new("/home"))
                && inside.is_dir(Path::new("/run"))
                && inside.is_dir(Path::new("/bin"))
        );
        assert!(!inside.is_dir(Path::new("/etc")));
    }

    #[test]
    fn links_inside_the_transaction_are_followed_in_the_jail() {
        let mut fixture = Fixture::new(&[("data/one.csv", "1")]);
        fixture.layer(1, |layer| {
            symlink("data", layer.join("latest")).unwrap();
            symlink("/usr/share", layer.join("docs")).unwrap();
            symlink("loop", layer.join("loop")).unwrap();
            symlink("/etc", layer.join("host-etc")).unwrap();
        });
        let (inside, _kept) = jail(fixture);
        assert_eq!(
            names(&inside.list(Path::new("/home/me/project"))),
            ["data/", "docs/", "host-etc", "latest/", "loop"]
        );
        assert_eq!(
            names(&inside.list(Path::new("/home/me/project/latest"))),
            ["one.csv"]
        );
        assert_eq!(
            names(&inside.list(Path::new("/home/me/project/docs"))),
            ["doc.txt"]
        );
        assert!(inside.list(Path::new("/home/me/project/loop")).is_empty());
        assert!(inside
            .list(Path::new("/home/me/project/host-etc"))
            .is_empty());
    }

    #[test]
    fn dots_are_read_as_a_shell_reads_them() {
        assert_eq!(normalize(Path::new("/a/b/../c/./d/")), Path::new("/a/c/d"));
        assert_eq!(normalize(Path::new("/../..")), Path::new("/"));
    }
}

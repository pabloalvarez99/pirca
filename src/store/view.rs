//! What the files look like at a state, worked out without mounting anything.
//!
//! The kernel answers "what is at this path" by looking through the layers from the newest
//! down to the real directory. A [`View`] gives the same answers in user space, from the
//! manifests. It also knows two things the kernel does not tell: which file on disk holds each
//! path's bytes, and since which step a path stopped showing the real directory. `diff` and
//! `commit` are built on it.
//!
//! The rules, for one path:
//!
//! - The newest layer that says something about the path decides what it is.
//! - A whiteout means the path does not exist.
//! - A directory merges with the same directory in older layers and in the real directory,
//!   unless it is opaque or something older says the path is not a directory.
//! - Nothing exists below a path that is not a directory.

use super::layer::{self, Manifest, What};
use super::tree::Tree;
use super::Workspace;
use crate::error::{Context, Error, Kind, Result};
use crate::hash::Digest;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeKind {
    /// `content` is known for a file that comes from a layer. For a file of the real directory
    /// it is `None`, and [`Node::content`] reads it.
    File {
        size: u64,
        content: Option<Digest>,
    },
    Dir,
    Symlink {
        target: PathBuf,
    },
    /// A named pipe.
    Pipe,
    /// A socket or a device.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The real directory. `changed_us` is when the kernel last recorded a change to the file,
    /// in microseconds since the epoch.
    Real { changed_us: u64 },
    /// A layer of the workspace.
    Layer,
}

/// What a state has at one path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub kind: NodeKind,
    /// Permission bits only.
    pub mode: u32,
    /// The file on disk that holds it.
    pub location: PathBuf,
    pub origin: Origin,
}

impl Node {
    fn from_disk(location: PathBuf, in_layer: bool) -> io::Result<Option<Node>> {
        let meta = match fs::symlink_metadata(&location) {
            Ok(meta) => meta,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None)
            }
            Err(error) => return Err(error),
        };
        let file_type = meta.file_type();
        let kind = if file_type.is_dir() {
            NodeKind::Dir
        } else if file_type.is_file() {
            NodeKind::File {
                size: meta.len(),
                content: None,
            }
        } else if file_type.is_symlink() {
            NodeKind::Symlink {
                target: fs::read_link(&location)?,
            }
        } else if file_type.is_fifo() {
            NodeKind::Pipe
        } else {
            NodeKind::Other
        };
        let origin = if in_layer {
            Origin::Layer
        } else {
            Origin::Real {
                changed_us: meta.ctime().max(0) as u64 * 1_000_000
                    + meta.ctime_nsec().max(0) as u64 / 1000,
            }
        };
        Ok(Some(Node {
            kind,
            mode: meta.mode() & 0o7777,
            location,
            origin,
        }))
    }

    pub fn is_dir(&self) -> bool {
        self.kind == NodeKind::Dir
    }

    /// The hash of a file's content, read from disk when the manifest did not give it.
    /// `None` for anything that is not a file.
    pub fn content(&self) -> io::Result<Option<Digest>> {
        match &self.kind {
            NodeKind::File {
                content: Some(content),
                ..
            } => Ok(Some(*content)),
            NodeKind::File { content: None, .. } => {
                layer::hash(File::open(&self.location)?, &mut vec![0u8; 1 << 16]).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// Whether two nodes are the same thing to someone who looks at the directory.
    pub fn same_as(&self, other: &Node) -> io::Result<bool> {
        // The mode of a symbolic link is not something a user can set.
        if self.mode != other.mode && !matches!(self.kind, NodeKind::Symlink { .. }) {
            return Ok(false);
        }
        match (&self.kind, &other.kind) {
            (NodeKind::File { size: a, .. }, NodeKind::File { size: b, .. }) if a != b => Ok(false),
            (NodeKind::File { .. }, NodeKind::File { .. }) if self.location == other.location => {
                Ok(true)
            }
            (NodeKind::File { .. }, NodeKind::File { .. }) => {
                match (self.content(), other.content()) {
                    (Ok(a), Ok(b)) => Ok(a == b),
                    // A real file that its owner may not read cannot be shown to be the same.
                    (Err(error), _) | (_, Err(error))
                        if error.kind() == io::ErrorKind::PermissionDenied =>
                    {
                        Ok(false)
                    }
                    (Err(error), _) | (_, Err(error)) => Err(error),
                }
            }
            (a, b) => Ok(a == b),
        }
    }
}

impl NodeKind {
    /// Whether a file of the type `found` on disk is this kind of thing.
    pub fn is_of(&self, found: fs::FileType) -> bool {
        match self {
            NodeKind::File { .. } => found.is_file(),
            NodeKind::Dir => found.is_dir(),
            NodeKind::Symlink { .. } => found.is_symlink(),
            NodeKind::Pipe => found.is_fifo(),
            NodeKind::Other => {
                found.is_socket() || found.is_char_device() || found.is_block_device()
            }
        }
    }
}

/// What the layers of a chain say about one path, once they are combined.
#[derive(Clone, Debug)]
struct Decided {
    /// A directory is marked opaque here when it hides the real directory, whichever layer or
    /// rule made it so.
    what: What,
    mode: u32,
    /// The index in [`View::layers`] of the layer that holds it.
    layer: usize,
    /// When the oldest step that hid the real directory at this path started. Only meaningful
    /// when [`Decided::hides_real`] is true.
    since_us: u64,
    children: BTreeMap<OsString, Decided>,
}

impl Decided {
    fn hides_real(&self) -> bool {
        !matches!(self.what, What::Dir { opaque: false })
    }

    /// The oldest start among the steps that hid the real directory here or anywhere below.
    fn oldest(&self) -> u64 {
        let own = if self.hides_real() {
            self.since_us
        } else {
            u64::MAX
        };
        self.children
            .values()
            .map(Decided::oldest)
            .fold(own, u64::min)
    }
}

/// What a path is once a newer layer's word is put on top of what older layers decided.
fn combine(
    older: Option<Decided>,
    what: &What,
    mode: u32,
    layer: usize,
    started_us: u64,
) -> Decided {
    match (what, older) {
        // A directory that is not opaque shows what was at the path before it. If that was a
        // directory, the two merge, and whether the real directory shows through stays as it was.
        (What::Dir { opaque: false }, Some(older)) if matches!(older.what, What::Dir { .. }) => {
            Decided {
                mode,
                layer,
                ..older
            }
        }
        (What::Dir { opaque: false }, None) => Decided {
            what: What::Dir { opaque: false },
            mode,
            layer,
            since_us: u64::MAX,
            children: BTreeMap::new(),
        },
        // Anything else replaces what was there: the older layers' word and the real directory.
        (what, older) => Decided {
            what: if matches!(what, What::Dir { .. }) {
                What::Dir { opaque: true }
            } else {
                what.clone()
            },
            mode,
            layer,
            since_us: older.map_or(started_us, |older| older.oldest().min(started_us)),
            children: BTreeMap::new(),
        },
    }
}

/// One path of [`View::merged`].
#[derive(Clone, Debug)]
pub struct Merged<'a> {
    /// Relative to the root.
    pub path: PathBuf,
    /// A directory is opaque here when nothing older may show through it, whether a layer
    /// marked it so or a layer under it had something else at the path.
    pub what: &'a What,
    pub mode: u32,
    /// The directory of the layer that holds the path. For a directory that several layers
    /// have, it is the newest of them, the one whose mode and times a mount shows.
    pub layer: &'a Path,
}

/// A state of a directory: the real directory and the layers on top of it.
pub struct View {
    root: PathBuf,
    /// The directory of each layer, oldest first.
    layers: Vec<PathBuf>,
    top: BTreeMap<OsString, Decided>,
}

impl View {
    /// The real directory with no layers on it.
    pub fn base(root: &Path) -> View {
        View {
            root: root.to_path_buf(),
            layers: Vec::new(),
            top: BTreeMap::new(),
        }
    }

    /// The state `state` of a workspace. Reads the manifest of every layer below it, and
    /// checks each one against the digest in the journal.
    pub fn at(workspace: &Workspace, tree: &Tree, state: usize) -> Result<View> {
        let mut view = View::base(&workspace.root);
        // Oldest first, so that each layer lands on what the older ones decided.
        for number in tree.ancestry(state).into_iter().rev() {
            let Some(step) = &tree.nodes[number].step else {
                continue;
            };
            let Some(layer) = &step.layer else { continue };
            let manifest = workspace.manifest(layer)?;
            view.add(workspace.layer_dir(&layer.id), &manifest, step.started_us)
                .ok_or_else(|| {
                    Error::new(
                        Kind::Corrupt,
                        format!(
                            "the manifest of layer {} lists a path before its directory",
                            layer.id
                        ),
                    )
                })?;
        }
        Ok(view)
    }

    /// Puts a newer layer on top of what the view holds. `started_us` is when the step that
    /// made the layer started. `None` when the manifest is not in the order a manifest has.
    fn add(&mut self, dir: PathBuf, manifest: &Manifest, started_us: u64) -> Option<()> {
        let index = self.layers.len();
        self.layers.push(dir);
        // A manifest lists a directory before its contents, so the parent of every item is
        // already in place when the item arrives.
        for item in &manifest.items {
            let mut siblings = &mut self.top;
            let mut parts = item.path.components().peekable();
            while let Some(part) = parts.next() {
                let Component::Normal(name) = part else {
                    return None;
                };
                if parts.peek().is_some() {
                    siblings = &mut siblings.get_mut(name)?.children;
                    continue;
                }
                let older = siblings.remove(name);
                siblings.insert(
                    name.to_os_string(),
                    combine(older, &item.what, item.mode, index, started_us),
                );
            }
        }
        Some(())
    }

    /// The layers of the view as one layer: for every path that any of them mentions, what
    /// the newest of those says, and the layer that holds it. Over any real directory, that
    /// one layer shows what all of them show together.
    ///
    /// The paths come in the order a manifest has, a directory before what it contains.
    pub fn merged(&self) -> Vec<Merged<'_>> {
        fn walk<'a>(
            view: &'a View,
            decided: &'a BTreeMap<OsString, Decided>,
            under: &Path,
            into: &mut Vec<Merged<'a>>,
        ) {
            for (name, decided) in decided {
                let path = under.join(name);
                into.push(Merged {
                    path: path.clone(),
                    what: &decided.what,
                    mode: decided.mode,
                    layer: &view.layers[decided.layer],
                });
                walk(view, &decided.children, &path, into);
            }
        }
        let mut merged = Vec::new();
        walk(self, &self.top, Path::new(""), &mut merged);
        merged
    }

    /// The top directory of the view.
    pub fn top(&self) -> Level<'_> {
        Level {
            view: self,
            path: PathBuf::new(),
            decided: Some(&self.top),
            shows_real: true,
            hidden_since_us: None,
        }
    }
}

/// One directory of a view: where it is, what the layers decided inside it, and whether the
/// real directory's entries show through.
#[derive(Clone)]
pub struct Level<'a> {
    view: &'a View,
    /// Relative to the root.
    path: PathBuf,
    decided: Option<&'a BTreeMap<OsString, Decided>>,
    /// A name the layers say nothing about is the real directory's.
    shows_real: bool,
    /// When `shows_real` is false, the start of the oldest step that made it so.
    hidden_since_us: Option<u64>,
}

impl<'a> Level<'a> {
    fn decided(&self, name: &OsStr) -> Option<&'a Decided> {
        self.decided.and_then(|decided| decided.get(name))
    }

    /// True when this level is the real directory with nothing decided on it.
    fn is_real_untouched(&self) -> bool {
        self.shows_real && self.decided.is_none_or(BTreeMap::is_empty)
    }

    /// The names that can differ between this level and `other`, which is the same directory
    /// in another view of the same real directory.
    ///
    /// A name that neither side's layers mention is the real directory's own on both sides,
    /// so it differs only if exactly one side hides the real directory here.
    fn names(&self, other: &Level) -> io::Result<BTreeSet<OsString>> {
        let mut names = BTreeSet::new();
        for level in [self, other] {
            names.extend(
                level
                    .decided
                    .into_iter()
                    .flat_map(|decided| decided.keys().cloned()),
            );
        }
        if self.shows_real != other.shows_real {
            match fs::read_dir(self.view.root.join(&self.path)) {
                Ok(entries) => {
                    for entry in entries {
                        names.insert(entry?.file_name());
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(names)
    }

    /// What this level has under `name`.
    pub fn node(&self, name: &OsStr) -> io::Result<Option<Node>> {
        let Some(decided) = self.decided(name) else {
            return if self.shows_real {
                Node::from_disk(self.view.root.join(&self.path).join(name), false)
            } else {
                Ok(None)
            };
        };
        let location = self.view.layers[decided.layer].join(&self.path).join(name);
        let kind = match &decided.what {
            What::Whiteout => return Ok(None),
            What::File { size, content } => NodeKind::File {
                size: *size,
                content: Some(*content),
            },
            What::Dir { .. } => NodeKind::Dir,
            What::Symlink { target } => NodeKind::Symlink {
                target: target.clone(),
            },
            // The manifest does not say which kind of special file it is. The layer does.
            What::Special => return Node::from_disk(location, true),
        };
        Ok(Some(Node {
            kind,
            mode: decided.mode,
            location,
            origin: Origin::Layer,
        }))
    }

    /// Everything this level shows, by name.
    pub fn list(&self) -> io::Result<Vec<(OsString, Node)>> {
        let mut names: BTreeSet<OsString> = self
            .decided
            .into_iter()
            .flat_map(|decided| decided.keys().cloned())
            .collect();
        if self.shows_real {
            match fs::read_dir(self.view.root.join(&self.path)) {
                Ok(entries) => {
                    for entry in entries {
                        names.insert(entry?.file_name());
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        let mut listed = Vec::new();
        for name in names {
            if let Some(node) = self.node(&name)? {
                listed.push((name, node));
            }
        }
        Ok(listed)
    }

    /// The level of the directory `name` inside this one.
    pub fn enter(&self, name: &OsStr) -> Level<'a> {
        let decided = self.decided(name);
        let hides = decided.is_some_and(Decided::hides_real);
        Level {
            view: self.view,
            path: self.path.join(name),
            decided: decided.map(|decided| &decided.children),
            shows_real: self.shows_real && !hides,
            hidden_since_us: self.hidden_since(name),
        }
    }

    /// A level under `name` in which nothing exists, to compare a directory with its absence.
    fn nothing_under(&self, name: &OsStr) -> Level<'a> {
        Level {
            view: self.view,
            path: self.path.join(name),
            decided: None,
            shows_real: false,
            hidden_since_us: self.hidden_since(name),
        }
    }

    /// When the oldest step that hid the real directory at `name` started. `None` when the
    /// real directory still shows through there.
    fn hidden_since(&self, name: &OsStr) -> Option<u64> {
        let own = self
            .decided(name)
            .filter(|decided| decided.hides_real())
            .map(|decided| decided.since_us);
        match (self.hidden_since_us, own) {
            (Some(above), Some(own)) => Some(above.min(own)),
            (above, own) => above.or(own),
        }
    }
}

/// One path that differs between two views of the same directory.
#[derive(Clone, Debug)]
pub struct Change {
    /// Relative to the root.
    pub path: PathBuf,
    pub before: Option<Node>,
    pub after: Option<Node>,
    /// When the oldest step that hid the real directory at this path, on the "after" side,
    /// started. `None` when that side still shows the real directory there.
    pub hidden_since_us: Option<u64>,
}

impl Change {
    /// `A` added, `D` deleted, `M` content or mode changed, `T` became another kind of thing.
    pub fn letter(&self) -> char {
        match (&self.before, &self.after) {
            (None, _) => 'A',
            (_, None) => 'D',
            (Some(before), Some(after))
                if std::mem::discriminant(&before.kind) != std::mem::discriminant(&after.kind) =>
            {
                'T'
            }
            _ => 'M',
        }
    }
}

/// Every path that differs between two views, sorted so that a directory comes before what it
/// contains. Both views must be of the same real directory.
pub fn changes(before: &View, after: &View) -> Result<Vec<Change>> {
    let mut found = Vec::new();
    compare(&before.top(), &after.top(), &mut found)
        .context(|| format!("comparing two states of {}", after.root.display()))?;
    Ok(found)
}

fn compare(before: &Level, after: &Level, found: &mut Vec<Change>) -> io::Result<()> {
    for name in before.names(after)? {
        let (old, new) = (before.node(&name)?, after.node(&name)?);
        let differs = match (&old, &new) {
            (None, None) => false,
            (Some(old), Some(new)) => !old.same_as(new)?,
            _ => true,
        };
        let (old_is_dir, new_is_dir) = (
            old.as_ref().is_some_and(Node::is_dir),
            new.as_ref().is_some_and(Node::is_dir),
        );
        if differs {
            found.push(Change {
                path: after.path.join(&name),
                before: old,
                after: new,
                hidden_since_us: after.hidden_since(&name),
            });
        }
        // What is inside a directory that exists on one side only differs as well.
        let (inside_before, inside_after) = match (old_is_dir, new_is_dir) {
            (false, false) => continue,
            (true, true) => (before.enter(&name), after.enter(&name)),
            (true, false) => (before.enter(&name), after.nothing_under(&name)),
            (false, true) => (before.nothing_under(&name), after.enter(&name)),
        };
        if !(inside_before.is_real_untouched() && inside_after.is_real_untouched()) {
            compare(&inside_before, &inside_after, found)?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testing::{put, TempDir};

    /// A real directory and layers built by hand, for tests that need no jail.
    pub(crate) struct Fixture {
        pub dir: TempDir,
        pub view: View,
    }

    impl Fixture {
        pub fn new(real: &[(&str, &str)]) -> Fixture {
            let dir = TempDir::new("view");
            fs::create_dir(dir.path().join("real")).unwrap();
            for (path, content) in real {
                put(&dir.path().join("real").join(path), content);
            }
            let view = View::base(&dir.path().join("real"));
            Fixture { dir, view }
        }

        pub fn real(&self) -> PathBuf {
            self.dir.path().join("real")
        }

        /// Adds a layer whose step started at `started_us`. `build` fills the layer's directory.
        pub fn layer(&mut self, started_us: u64, build: impl FnOnce(&Path)) {
            let layer = self
                .dir
                .path()
                .join(format!("layer-{}", self.view.layers.len()));
            fs::create_dir(&layer).unwrap();
            build(&layer);
            let manifest = layer::scan(&layer).unwrap();
            self.view.add(layer, &manifest, started_us).unwrap();
        }

        pub fn changes(&self) -> Vec<Change> {
            changes(&View::base(&self.real()), &self.view).unwrap()
        }

        /// The changes as `letter path` lines.
        pub fn summary(&self) -> Vec<String> {
            self.changes()
                .iter()
                .map(|change| format!("{} {}", change.letter(), change.path.display()))
                .collect()
        }
    }

    pub(crate) fn whiteout(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        layer::write_whiteout(path).unwrap();
    }

    pub(crate) fn opaque(path: &Path) {
        fs::create_dir_all(path).unwrap();
        layer::set_opaque(path).unwrap();
    }

    #[test]
    fn a_view_with_no_layers_has_no_changes() {
        let fixture = Fixture::new(&[("a.txt", "a"), ("src/main.rs", "fn main() {}")]);
        assert!(fixture.summary().is_empty());
    }

    #[test]
    fn added_modified_and_deleted_paths() {
        let mut fixture = Fixture::new(&[
            ("keep.txt", "same"),
            ("edit.txt", "old"),
            ("gone.txt", "bye"),
            ("src/main.rs", "fn main() {}"),
        ]);
        fixture.layer(100, |layer| {
            put(&layer.join("edit.txt"), "new");
            put(&layer.join("new.txt"), "hi");
            put(&layer.join("src/lib.rs"), "pub fn f() {}");
            whiteout(&layer.join("gone.txt"));
        });
        assert_eq!(
            fixture.summary(),
            ["M edit.txt", "D gone.txt", "A new.txt", "A src/lib.rs"]
        );
    }

    #[test]
    fn a_file_rewritten_with_the_same_content_is_not_a_change() {
        let mut fixture = Fixture::new(&[("a.txt", "same"), ("b.txt", "same length")]);
        fixture.layer(100, |layer| {
            put(&layer.join("a.txt"), "same");
            put(&layer.join("b.txt"), "SAME LENGTH");
        });
        assert_eq!(fixture.summary(), ["M b.txt"]);
    }

    #[test]
    fn a_mode_change_alone_is_a_change() {
        use std::os::unix::fs::PermissionsExt;
        let mut fixture = Fixture::new(&[("run.sh", "#!/bin/sh\n")]);
        fixture.layer(100, |layer| {
            put(&layer.join("run.sh"), "#!/bin/sh\n");
            fs::set_permissions(layer.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        });
        let changes = fixture.changes();
        assert_eq!(changes.len(), 1);
        assert_eq!(
            (changes[0].letter(), changes[0].after.as_ref().unwrap().mode),
            ('M', 0o755)
        );
    }

    #[test]
    fn deleting_a_directory_deletes_what_is_in_it() {
        let mut fixture = Fixture::new(&[
            ("docs/a.md", "a"),
            ("docs/deep/b.md", "b"),
            ("src/x.rs", "x"),
        ]);
        fixture.layer(100, |layer| whiteout(&layer.join("docs")));
        assert_eq!(
            fixture.summary(),
            ["D docs", "D docs/a.md", "D docs/deep", "D docs/deep/b.md"]
        );
    }

    #[test]
    fn an_opaque_directory_hides_the_real_one() {
        let mut fixture = Fixture::new(&[
            ("out/stale.o", "old"),
            ("out/same.o", "same"),
            ("out/sub/deep.o", "deep"),
        ]);
        fixture.layer(100, |layer| {
            opaque(&layer.join("out"));
            put(&layer.join("out/same.o"), "same");
            put(&layer.join("out/fresh.o"), "new");
        });
        assert_eq!(
            fixture.summary(),
            [
                "A out/fresh.o",
                "D out/stale.o",
                "D out/sub",
                "D out/sub/deep.o"
            ]
        );
    }

    #[test]
    fn a_file_can_become_a_directory_and_a_directory_a_file() {
        let mut fixture = Fixture::new(&[("was-file", "f"), ("was-dir/inner.txt", "i")]);
        fixture.layer(100, |layer| {
            opaque(&layer.join("was-file"));
            put(&layer.join("was-file/now.txt"), "n");
            put(&layer.join("was-dir"), "now a file");
        });
        assert_eq!(
            fixture.summary(),
            [
                "T was-dir",
                "D was-dir/inner.txt",
                "T was-file",
                "A was-file/now.txt"
            ]
        );
    }

    #[test]
    fn newer_layers_decide_over_older_ones() {
        let mut fixture = Fixture::new(&[
            ("a.txt", "real"),
            ("b.txt", "real"),
            ("d/x", "x"),
            ("d/y", "y"),
        ]);
        fixture.layer(100, |layer| {
            put(&layer.join("a.txt"), "first");
            put(&layer.join("temp.txt"), "short-lived");
            whiteout(&layer.join("b.txt"));
            whiteout(&layer.join("d"));
        });
        fixture.layer(200, |layer| {
            put(&layer.join("a.txt"), "second");
            whiteout(&layer.join("temp.txt"));
            put(&layer.join("b.txt"), "real");
            // The kernel marks a directory made over a deleted one as opaque. A view must give
            // the same answer even if it did not.
            put(&layer.join("d/z"), "z");
        });
        assert_eq!(fixture.summary(), ["M a.txt", "D d/x", "D d/y", "A d/z"]);
        let a = &fixture.changes()[0];
        assert_eq!(
            a.after.as_ref().unwrap().content().unwrap(),
            Some(Digest::of(b"second"))
        );
    }

    #[test]
    fn directories_merge_across_layers() {
        let mut fixture = Fixture::new(&[("src/a.rs", "a"), ("src/b.rs", "b")]);
        fixture.layer(100, |layer| put(&layer.join("src/c.rs"), "c"));
        fixture.layer(200, |layer| {
            put(&layer.join("src/d.rs"), "d");
            whiteout(&layer.join("src/a.rs"));
        });
        assert_eq!(
            fixture.summary(),
            ["D src/a.rs", "A src/c.rs", "A src/d.rs"]
        );
    }

    #[test]
    fn symbolic_links_are_compared_by_where_they_point() {
        use std::os::unix::fs::symlink;
        let mut fixture = Fixture::new(&[("v1/out", "1"), ("v2/out", "2")]);
        symlink("v1", fixture.real().join("latest")).unwrap();
        symlink("v1", fixture.real().join("stable")).unwrap();
        fixture.layer(100, |layer| {
            symlink("v2", layer.join("latest")).unwrap();
            symlink("v1", layer.join("stable")).unwrap();
        });
        assert_eq!(fixture.summary(), ["M latest"]);
    }

    #[test]
    fn a_path_is_hidden_since_the_oldest_step_that_took_it_over() {
        let mut fixture = Fixture::new(&[
            ("a.txt", "real"),
            ("b.txt", "real"),
            ("d/x", "x"),
            ("e/keep", "k"),
            ("e/edit", "e"),
        ]);
        fixture.layer(100, |layer| {
            put(&layer.join("a.txt"), "first");
            whiteout(&layer.join("d"));
            put(&layer.join("e/edit"), "edited");
        });
        fixture.layer(200, |layer| {
            put(&layer.join("a.txt"), "second");
            put(&layer.join("b.txt"), "second");
            put(&layer.join("d/x"), "back");
            whiteout(&layer.join("e"));
        });
        let since: Vec<(String, Option<u64>)> = fixture
            .changes()
            .iter()
            .map(|change| (change.path.display().to_string(), change.hidden_since_us))
            .collect();
        assert_eq!(
            since,
            [
                ("a.txt".to_string(), Some(100)),
                ("b.txt".to_string(), Some(200)),
                // `d` is a directory on both sides, so only what is inside it differs.
                ("d/x".to_string(), Some(100)),
                // Deleting `e` in the second step also drops the first step's edit inside it.
                // The whole directory counts as hidden since the first of the two.
                ("e".to_string(), Some(100)),
                ("e/edit".to_string(), Some(100)),
                ("e/keep".to_string(), Some(100)),
            ]
        );
    }

    #[test]
    fn a_manifest_out_of_order_is_refused() {
        let fixture = Fixture::new(&[]);
        let mut view = View::base(&fixture.real());
        let orphan = Manifest {
            items: vec![layer::Item {
                path: "missing/child".into(),
                mode: 0o644,
                what: What::Whiteout,
            }],
        };
        assert!(view
            .add(fixture.dir.path().join("nowhere"), &orphan, 1)
            .is_none());
    }
}

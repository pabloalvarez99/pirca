//! Where workspaces live on disk, and the locks that let several pirca processes share one.
//!
//! ```text
//! <store>/ws/<key>/            one open workspace; <key> is derived from the root's path
//!     journal                  the only source of truth, see `journal`
//!     layers/<id>/             sealed layers, never modified
//!     manifests/<id>           what each layer holds, with a hash per file, see `layer`
//!     squash/<state>/          every layer of a state as one, built when a state has too
//!                              many layers for one mount, see `squash`
//!     heads/<name>/root/       where the next step on that head writes: `upper` and `work`
//!     heads/<name>/tool-<i>/   the same pair for each toolchain directory, kept between steps
//!     heads/<name>/tmp/        the /tmp that commands on that head see
//!     heads/<name>.lock        held while a step runs on that head
//!     home/                    the private home directory commands see
//!     out/                     captured output
//! <store>/closed/              journals of workspaces that were committed or discarded
//! ```
//!
//! Two locks exist. The journal lock is held for the instant it takes to read the journal,
//! decide, and append. A head lock is held for as long as a command runs on that head.

pub mod journal;
pub mod layer;
pub mod squash;
pub mod tree;
pub mod view;

use crate::error::{Context, Error, Kind, Result};
use crate::hash::Digest;
use crate::json::Json;
use crate::sys;
use journal::{Event, LayerRef, Opened};
use layer::Manifest;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tree::Tree;

thread_local! {
    /// What this process last read of each journal, by workspace directory. pirca has one
    /// thread, so this is one table. See [`Workspace::load`].
    static READ: RefCell<HashMap<PathBuf, (Tree, journal::End)>> = RefCell::new(HashMap::new());
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// A short random name made of lowercase letters and digits.
pub fn random_name(length: usize) -> Result<String> {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut bytes = vec![0u8; length];
    File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut bytes))
        .context(|| "reading /dev/urandom".into())?;
    Ok(bytes
        .iter()
        .map(|byte| ALPHABET[*byte as usize % ALPHABET.len()] as char)
        .collect())
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// The store named by `PIRCA_STORE`, or the conventional place for per-user state.
    pub fn locate() -> Result<Store> {
        let var = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let dir = var("PIRCA_STORE")
            .or_else(|| var("XDG_STATE_HOME").map(|state| state.join("pirca")))
            .or_else(|| var("HOME").map(|home| home.join(".local/state/pirca")))
            .ok_or_else(|| {
                Error::new(
                    Kind::Usage,
                    "cannot find a place for pirca's state: set PIRCA_STORE or HOME",
                )
            })?;
        fs::create_dir_all(&dir).context(|| format!("creating {}", dir.display()))?;
        let dir = dir
            .canonicalize()
            .context(|| format!("resolving {}", dir.display()))?;
        Ok(Store { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn workspace_dir(&self, root: &Path) -> PathBuf {
        let key = Digest::of(root.as_os_str().as_bytes()).to_string();
        self.dir.join("ws").join(&key[..16])
    }

    /// The open workspace whose root is `dir` or the nearest directory above it.
    pub fn find(&self, dir: &Path) -> Result<Option<Workspace>> {
        Ok(self.find_loaded(dir)?.map(|(workspace, _)| workspace))
    }

    /// The same, with the journal as it was read to find the workspace. Reading a journal
    /// costs time in proportion to its length, so a caller that needs it takes it from here.
    pub fn find_loaded(&self, dir: &Path) -> Result<Option<(Workspace, Tree)>> {
        for root in dir.ancestors() {
            let candidate = Workspace {
                dir: self.workspace_dir(root),
                root: root.to_path_buf(),
                closed: self.dir.join("closed"),
            };
            if !candidate.dir.join("journal").exists() {
                continue;
            }
            let tree = candidate.load()?;
            if Path::new(&tree.opened.root) != root {
                continue;
            }
            match tree.status {
                tree::Status::Open | tree::Status::Committing(_) => {
                    return Ok(Some((candidate, tree)))
                }
                // The process that ended this workspace died before it could tidy up.
                tree::Status::Committed | tree::Status::Discarded => candidate.archive()?,
            }
        }
        Ok(None)
    }

    /// Creates the workspace for `root`. Fails when one is already open there.
    pub fn create(&self, root: &Path, opened: Opened) -> Result<Workspace> {
        if self.dir.starts_with(root) {
            return Err(Error::new(
                Kind::Refused,
                format!("pirca keeps its state in {}, which is inside {}. A layer cannot live inside the directory it overlays. Set PIRCA_STORE to a directory elsewhere.", self.dir.display(), root.display()),
            ));
        }
        let dir = self.workspace_dir(root);
        let parent = dir.parent().expect("workspace directories have a parent");
        fs::create_dir_all(parent).context(|| format!("creating {}", parent.display()))?;
        // A directory without a journal is what is left of a workspace whose removal was cut short.
        if dir.exists() && !dir.join("journal").exists() {
            layer::remove_tree(&dir).context(|| format!("removing {}", dir.display()))?;
        }
        // Build the workspace aside and move it into place, so that a workspace directory either
        // does not exist or is complete.
        let staging = parent.join(format!(".new-{}", random_name(10)?));
        for sub in ["layers", "manifests", "heads", "home", "out"] {
            fs::create_dir_all(staging.join(sub))
                .context(|| format!("creating {}", staging.display()))?;
        }
        let (line, _) = journal::encode(0, now_ms(), journal::NO_PREVIOUS, &Event::Opened(opened));
        let mut file = File::create(staging.join("journal"))?;
        file.write_all(format!("{line}\n").as_bytes())?;
        file.sync_data()?;
        if let Err(error) = fs::rename(&staging, &dir) {
            layer::remove_tree(&staging).ok();
            return Err(Error::new(
                Kind::Busy,
                format!(
                    "a workspace for {} already exists ({error})",
                    root.display()
                ),
            ));
        }
        Ok(Workspace {
            dir,
            root: root.to_path_buf(),
            closed: self.dir.join("closed"),
        })
    }

    /// Every open workspace in the store.
    pub fn list(&self) -> Result<Vec<Workspace>> {
        let mut found = Vec::new();
        let Ok(items) = fs::read_dir(self.dir.join("ws")) else {
            return Ok(found);
        };
        for item in items {
            let dir = item?.path();
            if !dir.join("journal").exists() {
                continue;
            }
            let mut workspace = Workspace {
                dir,
                root: PathBuf::new(),
                closed: self.dir.join("closed"),
            };
            workspace.root = PathBuf::from(workspace.load()?.opened.root);
            found.push(workspace);
        }
        found.sort_by(|a, b| a.root.cmp(&b.root));
        Ok(found)
    }
}

#[derive(Clone)]
pub struct Workspace {
    pub dir: PathBuf,
    /// The real directory this workspace is a transaction on.
    pub root: PathBuf,
    closed: PathBuf,
}

impl Workspace {
    fn journal(&self, exclusive: bool) -> Result<File> {
        let path = self.dir.join("journal");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .context(|| format!("opening {}", path.display()))?;
        sys::lock_file(&file, exclusive, true).context(|| "locking the journal".into())?;
        Ok(file)
    }

    /// Reads and validates the journal.
    ///
    /// One command reads it several times: to find the workspace, again once it holds the
    /// head, and again to append. Reading a journal takes time in proportion to its length,
    /// and a journal only grows. So a process keeps what it read, and the next time it reads
    /// what was appended since. `records` reads all of it again.
    pub fn load(&self) -> Result<Tree> {
        let mut file = self.journal(false)?;
        Ok(self.read(&mut file)?.0)
    }

    /// The tree of the journal behind `file`, which is locked, and where that journal ends.
    fn read(&self, file: &mut File) -> Result<(Tree, journal::End)> {
        let known = READ.with(|read| read.borrow().get(&self.dir).cloned());
        let appended = match known {
            Some((mut tree, end)) => match journal::read_after(file, &end)? {
                Some(more) => {
                    for record in &more.records {
                        tree.apply(record)?;
                    }
                    Some((tree, more.end))
                }
                None => None,
            },
            None => None,
        };
        let read = match appended {
            Some(read) => read,
            None => {
                let contents = journal::read(file)?;
                (Tree::fold(&contents.records)?, contents.end)
            }
        };
        READ.with(|known| known.borrow_mut().insert(self.dir.clone(), read.clone()));
        Ok(read)
    }

    /// Every record of the journal, read again from the file, with the chain of hashes
    /// checked from the first one.
    pub fn records(&self) -> Result<Vec<journal::Record>> {
        let mut file = self.journal(false)?;
        Ok(journal::read(&mut file)?.records)
    }

    /// Reads the journal, lets `decide` choose what to append given the current tree, and
    /// appends it, all under the journal lock. Returns the tree as it is after the append.
    ///
    /// This is the only way the journal grows, so every decision is made against the state it
    /// will be appended to.
    pub fn transact<T>(
        &self,
        decide: impl FnOnce(&Tree) -> Result<(Vec<Event>, T)>,
    ) -> Result<(Tree, T)> {
        let mut file = self.journal(true)?;
        let (mut tree, end) = self.read(&mut file)?;
        let (events, value) = decide(&tree)?;
        if events.is_empty() {
            return Ok((tree, value));
        }
        // The tree takes the new records in before they are written, so a record that does
        // not follow from the ones before it is an error here and never a line of the journal.
        let records = journal::follow(&end, now_ms(), &events);
        for record in &records {
            tree.apply(record)?;
        }
        let end = journal::append(&mut file, &end, &records)?;
        READ.with(|known| {
            known
                .borrow_mut()
                .insert(self.dir.clone(), (tree.clone(), end))
        });
        Ok((tree, value))
    }

    pub fn layers_dir(&self) -> PathBuf {
        self.dir.join("layers")
    }

    pub fn layer_dir(&self, id: &str) -> PathBuf {
        self.dir.join("layers").join(id)
    }

    pub fn squash_dir(&self) -> PathBuf {
        self.dir.join("squash")
    }

    pub fn home_dir(&self) -> PathBuf {
        self.dir.join("home")
    }

    /// The `/tmp` of the commands on a head, created if it is not there. Each head has its
    /// own, because two heads can run commands at the same time, and commands put files
    /// with fixed names there.
    pub fn tmp_dir(&self, head: &str) -> Result<PathBuf> {
        let dir = self.head_dir(head).join("tmp");
        fs::create_dir_all(&dir).context(|| format!("creating {}", dir.display()))?;
        Ok(dir)
    }

    pub fn out_dir(&self) -> PathBuf {
        self.dir.join("out")
    }

    pub fn head_dir(&self, head: &str) -> PathBuf {
        self.dir.join("heads").join(head)
    }

    /// Takes the lock that says "a command is running on this head". `doing` is shown to
    /// whoever finds the head busy.
    pub fn lock_head(&self, head: &str, doing: &str) -> Result<HeadLock> {
        check_head_path(head)?;
        let path = self.dir.join("heads").join(format!("{head}.lock"));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .context(|| format!("opening {}", path.display()))?;
        if !sys::lock_file(&file, true, false).context(|| "locking the head".into())? {
            let mut holder = String::new();
            file.read_to_string(&mut holder).ok();
            let holder = Json::parse(&holder).ok();
            let describe = |key: &str| {
                holder
                    .as_ref()
                    .and_then(|holder| holder.get(key))
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "?".into())
            };
            return Err(Error::new(Kind::Busy, format!("head {head:?} is busy: process {} is running {}. Wait for it, or use another head with --head.", describe("pid"), describe("doing"))));
        }
        let note = Json::object([
            ("pid", Json::from(std::process::id() as u64)),
            ("since", now_ms().into()),
            ("doing", doing.into()),
        ]);
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(note.to_string().as_bytes())?;
        Ok(HeadLock { _file: file })
    }

    /// What is running on a head right now, if anything: the note its lock holder left.
    pub fn head_activity(&self, head: &str) -> Option<Json> {
        let path = self.dir.join("heads").join(format!("{head}.lock"));
        let mut file = OpenOptions::new().read(true).write(true).open(path).ok()?;
        if sys::lock_file(&file, true, false).ok()? {
            return None;
        }
        let mut note = String::new();
        file.read_to_string(&mut note).ok()?;
        Json::parse(&note).ok()
    }

    /// Prepares the pair of directories an overlay writes into, `upper` and `work`, under the
    /// given name for this head, and returns their parent. `work` is always emptied. `upper` is
    /// emptied unless `keep` is set, which is how a view keeps its writes from step to step.
    pub fn scratch(&self, head: &str, name: &str, keep: bool) -> Result<PathBuf> {
        let scratch = self.head_dir(head).join(name);
        for (sub, keep) in [("upper", keep), ("work", false)] {
            let dir = scratch.join(sub);
            if !keep {
                layer::remove_tree(&dir).context(|| format!("clearing {}", dir.display()))?;
            }
            fs::create_dir_all(&dir).context(|| format!("creating {}", dir.display()))?;
        }
        Ok(scratch)
    }

    /// Removes what the kernel leaves in the work directories of a head once its mounts are
    /// gone: a directory with no permission bits that nothing can reuse. Without this, a plain
    /// `rm -r` of the store would fail on it.
    pub fn tidy(&self, head: &str) {
        let Ok(views) = fs::read_dir(self.head_dir(head)) else {
            return;
        };
        for view in views.flatten() {
            layer::remove_tree(&view.path().join("work")).ok();
        }
    }

    /// Stores a sealed upper directory as a layer, with its manifest beside the layers, and
    /// returns what the journal records about it.
    pub fn adopt_layer(&self, upper: &Path, manifest: &Manifest) -> Result<LayerRef> {
        let id = loop {
            let id = random_name(8)?;
            if !self.layer_dir(&id).exists() {
                break id;
            }
        };
        let text = manifest.encode();
        let path = self.manifest_path(&id);
        fs::write(&path, &text).context(|| format!("writing {}", path.display()))?;
        fs::rename(upper, self.layer_dir(&id)).context(|| format!("storing layer {id}"))?;
        let totals = manifest.totals();
        Ok(LayerRef {
            id,
            digest: Digest::of(text.as_bytes()),
            written: totals.written,
            deleted: totals.deleted,
            bytes: totals.bytes,
        })
    }

    fn manifest_path(&self, id: &str) -> PathBuf {
        self.dir.join("manifests").join(id)
    }

    /// The manifest of a layer, checked against the digest the journal recorded.
    ///
    /// The stored manifest is a cache of what the layer holds. If it is missing or damaged,
    /// the layer itself is read again. If that does not match the journal either, the layer
    /// is not the one the step produced, and the error says so.
    pub fn manifest(&self, layer: &LayerRef) -> Result<Manifest> {
        let path = self.manifest_path(&layer.id);
        if let Ok(text) = fs::read_to_string(&path) {
            if Digest::of(text.as_bytes()) == layer.digest {
                return Manifest::decode(&text).map_err(|why| {
                    Error::new(Kind::Corrupt, format!("layer {}: {why}", layer.id))
                });
            }
        }
        let scanned = layer::scan(&self.layer_dir(&layer.id))?;
        let text = scanned.encode();
        let found = Digest::of(text.as_bytes());
        if found != layer.digest {
            return Err(layer::mismatch(&layer.id, layer.digest, found));
        }
        fs::write(&path, &text).context(|| format!("writing {}", path.display()))?;
        Ok(scanned)
    }

    /// The manifest kept beside the layers, when it is the one the journal recorded. Unlike
    /// [`Workspace::manifest`], this never reads the layer itself.
    pub fn kept_manifest(&self, layer: &LayerRef) -> Option<Manifest> {
        let text = fs::read_to_string(self.manifest_path(&layer.id)).ok()?;
        (Digest::of(text.as_bytes()) == layer.digest).then(|| Manifest::decode(&text).ok())?
    }

    /// Ends the workspace on disk: the journal is kept under `closed`, everything else goes.
    pub fn archive(&self) -> Result<()> {
        fs::create_dir_all(&self.closed)
            .context(|| format!("creating {}", self.closed.display()))?;
        let name = self
            .dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("workspace");
        let kept = self.closed.join(format!("{name}-{}.journal", now_ms()));
        fs::rename(self.dir.join("journal"), &kept)
            .context(|| format!("archiving the journal to {}", kept.display()))?;
        layer::remove_tree(&self.dir).context(|| format!("removing {}", self.dir.display()))
    }
}

/// Held while a command runs on a head. Dropping it, or the process dying, releases the head.
pub struct HeadLock {
    _file: File,
}

/// Head names become directory names and appear in mount options, so they are kept plain.
/// Whether a head's name can be part of a path under `heads`. This admits the names a person
/// may give and the names of lanes, which hold a dot so that no person's head can be one.
fn check_head_path(name: &str) -> Result<()> {
    let plain = !name.is_empty()
        && name.len() <= 48
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'.'
        })
        && !name.starts_with(['-', '.']);
    if plain {
        Ok(())
    } else {
        Err(Error::new(
            Kind::Usage,
            format!("{name:?} is not the name of a head"),
        ))
    }
}

/// Whether a person may give a head this name.
pub fn check_head_name(name: &str) -> Result<()> {
    let plain = !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !name.starts_with('-');
    if plain {
        Ok(())
    } else {
        Err(Error::new(Kind::Usage, format!("{name:?} is not a valid head name. Use up to 32 lowercase letters, digits and dashes.")))
    }
}

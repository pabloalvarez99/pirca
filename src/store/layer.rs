//! The on-disk form of a layer, and its manifest.
//!
//! A layer is the upper directory overlayfs filled while one command ran. The kernel encodes two
//! things in it that are not ordinary files:
//!
//! - A deleted name is a character device with device number 0:0, a "whiteout".
//! - A directory that replaced an older one, rather than merging with it, carries the extended
//!   attribute `user.overlay.opaque` with the value `y`.
//!
//! No other module knows this encoding. Everything else works with [`Entry`] and [`Manifest`].
//!
//! A manifest lists every path of a layer with its kind, its permission bits and the hash of
//! its content. The hash of the manifest is the layer's digest, and the journal records it.
//! So the journal vouches for the manifest, and the manifest vouches for each file. pirca never
//! asks the disk to flush a layer. If a crash tears one, the hashes say which file is wrong.

use crate::error::{Context, Error, Kind as ErrorKind, Result};
use crate::hash::{Digest, Hasher};
use crate::sys;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::io::{self, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

const OPAQUE: &str = "user.overlay.opaque";
/// The kernel also leaves bookkeeping attributes under this prefix. They describe one mount,
/// not the change, so they are removed when a layer is sealed.
const OVERLAY_PREFIX: &str = "user.overlay.";

// ───────────────────────────── reading a layer ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    /// An opaque directory hides everything older layers had under the same path.
    Dir {
        opaque: bool,
    },
    Symlink,
    /// The name is deleted.
    Whiteout,
    /// A named pipe, socket or device.
    Special,
}

/// One name in one directory of a layer, as the file system reports it.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: OsString,
    pub kind: Kind,
    /// Permission bits only.
    pub mode: u32,
    pub size: u64,
    pub inode: u64,
    pub links: u64,
}

impl Entry {
    fn read(path: &Path, name: OsString, meta: &Metadata) -> io::Result<Entry> {
        let file_type = meta.file_type();
        let kind = if file_type.is_dir() {
            Kind::Dir {
                opaque: sys::get_xattr(path, OPAQUE)?.is_some_and(|value| value == b"y"),
            }
        } else if file_type.is_file() {
            Kind::File
        } else if file_type.is_symlink() {
            Kind::Symlink
        } else if file_type.is_char_device() && meta.rdev() == 0 {
            Kind::Whiteout
        } else {
            Kind::Special
        };
        Ok(Entry {
            name,
            kind,
            mode: meta.mode() & 0o7777,
            size: meta.len(),
            inode: meta.ino(),
            links: meta.nlink(),
        })
    }
}

/// The entries of one directory of a layer, sorted by name.
pub fn list(dir: &Path) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(dir)? {
        let item = item?;
        entries.push(Entry::read(
            &item.path(),
            item.file_name(),
            &item.metadata()?,
        )?);
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

/// Whether an extended attribute is one that a command can have set on a file of its own:
/// one of the user's, and not the kernel's bookkeeping for a mount.
pub fn is_users_own(name: &str) -> bool {
    (name.starts_with("user.") && !name.starts_with(OVERLAY_PREFIX))
        || name.starts_with("system.posix_acl_")
}

/// Marks `path` in a layer as deleted.
#[cfg(test)]
pub fn write_whiteout(path: &Path) -> io::Result<()> {
    sys::make_whiteout(path)
}

/// Marks the directory `path` in a layer as replacing, not merging with, older layers.
pub fn set_opaque(path: &Path) -> io::Result<()> {
    sys::set_xattr(path, OPAQUE, b"y")
}

/// Removes a file or a directory tree. Nothing there is not an error.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// The SHA-256 of everything `source` yields. `buffer` is working space of any size.
pub fn hash(mut source: impl Read, buffer: &mut [u8]) -> io::Result<Digest> {
    let mut hasher = Hasher::new();
    loop {
        match source.read(buffer)? {
            0 => return Ok(hasher.finish()),
            n => hasher.update(&buffer[..n]),
        }
    }
}

// ───────────────────────────── the manifest ─────────────────────────────

/// What a layer says about one path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum What {
    File { size: u64, content: Digest },
    Dir { opaque: bool },
    Symlink { target: PathBuf },
    Whiteout,
    Special,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Relative to the root of the layer.
    pub path: PathBuf,
    /// Permission bits only.
    pub mode: u32,
    pub what: What,
}

/// Every path of a layer. A directory comes before what it contains, and the names inside a
/// directory are sorted by their bytes, so one layer has exactly one manifest.
/// How one path of a manifest compares with the same path of another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Difference {
    /// The other manifest does not have the path.
    Missing,
    /// Only the other manifest has it.
    Added,
    /// Both have it, as another kind of thing or with other content.
    Other,
    Mode {
        here: u32,
        there: u32,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    pub items: Vec<Item>,
}

/// The totals the journal keeps about a layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// Files, symbolic links and special files.
    pub written: u64,
    /// Names the layer deletes.
    pub deleted: u64,
    /// Bytes of file content.
    pub bytes: u64,
}

impl Manifest {
    /// One line per path, fields separated by tabs:
    ///
    /// ```text
    /// f  644  src/main.rs  1024  9f86d0…   a file, its size and the hash of its content
    /// d  755  src                          a directory
    /// o  755  build                        a directory that replaces the older one
    /// l  777  latest       v2/out          a symbolic link and where it points
    /// w  0    notes.txt                    the path is deleted
    /// s  644  queue                        a pipe, socket or device
    /// ```
    pub fn encode(&self) -> String {
        let mut text = String::new();
        for item in &self.items {
            let tag = match item.what {
                What::File { .. } => 'f',
                What::Dir { opaque: false } => 'd',
                What::Dir { opaque: true } => 'o',
                What::Symlink { .. } => 'l',
                What::Whiteout => 'w',
                What::Special => 's',
            };
            text.push(tag);
            text.push_str(&format!("\t{:o}\t", item.mode));
            escape(item.path.as_os_str().as_bytes(), &mut text);
            match &item.what {
                What::File { size, content } => text.push_str(&format!("\t{size}\t{content}")),
                What::Symlink { target } => {
                    text.push('\t');
                    escape(target.as_os_str().as_bytes(), &mut text);
                }
                _ => {}
            }
            text.push('\n');
        }
        text
    }

    pub fn decode(text: &str) -> std::result::Result<Manifest, String> {
        let mut items = Vec::new();
        for (number, line) in text.lines().enumerate() {
            let bad = |what: &str| format!("manifest line {}: {what}", number + 1);
            let mut fields = line.split('\t');
            let tag = fields.next().unwrap_or_default();
            let mode = fields
                .next()
                .and_then(|mode| u32::from_str_radix(mode, 8).ok())
                .ok_or_else(|| bad("no mode"))?;
            let path = PathBuf::from(OsString::from_vec(
                fields
                    .next()
                    .and_then(unescape)
                    .ok_or_else(|| bad("no path"))?,
            ));
            let what = match tag {
                "f" => {
                    let size = fields
                        .next()
                        .and_then(|size| size.parse().ok())
                        .ok_or_else(|| bad("no size"))?;
                    let content = fields
                        .next()
                        .and_then(Digest::from_hex)
                        .ok_or_else(|| bad("no content hash"))?;
                    What::File { size, content }
                }
                "d" => What::Dir { opaque: false },
                "o" => What::Dir { opaque: true },
                "l" => What::Symlink {
                    target: PathBuf::from(OsString::from_vec(
                        fields
                            .next()
                            .and_then(unescape)
                            .ok_or_else(|| bad("no link target"))?,
                    )),
                },
                "w" => What::Whiteout,
                "s" => What::Special,
                _ => return Err(bad("unknown kind")),
            };
            if fields.next().is_some() {
                return Err(bad("too many fields"));
            }
            items.push(Item { path, mode, what });
        }
        Ok(Manifest { items })
    }

    /// The layer's digest: the hash of its encoded manifest.
    pub fn digest(&self) -> Digest {
        Digest::of(self.encode().as_bytes())
    }

    /// The paths where `other` is not this manifest, in the order of their names.
    pub fn differences(&self, other: &Manifest) -> Vec<(PathBuf, Difference)> {
        fn by_path(manifest: &Manifest) -> std::collections::BTreeMap<&Path, &Item> {
            manifest
                .items
                .iter()
                .map(|item| (item.path.as_path(), item))
                .collect()
        }
        let (mine, theirs) = (by_path(self), by_path(other));
        let mut found = Vec::new();
        for (path, item) in &mine {
            match theirs.get(path) {
                None => found.push((path.to_path_buf(), Difference::Missing)),
                Some(their) if their.what != item.what => {
                    found.push((path.to_path_buf(), Difference::Other))
                }
                Some(their) if their.mode != item.mode => found.push((
                    path.to_path_buf(),
                    Difference::Mode {
                        here: item.mode,
                        there: their.mode,
                    },
                )),
                Some(_) => {}
            }
        }
        found.extend(
            theirs
                .keys()
                .filter(|path| !mine.contains_key(*path))
                .map(|path| (path.to_path_buf(), Difference::Added)),
        );
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    }

    pub fn totals(&self) -> Totals {
        let mut totals = Totals::default();
        for item in &self.items {
            match item.what {
                What::File { size, .. } => {
                    totals.written += 1;
                    totals.bytes += size;
                }
                What::Symlink { .. } | What::Special => totals.written += 1,
                What::Whiteout => totals.deleted += 1,
                // A directory in a layer is often only the way to a file that changed.
                What::Dir { .. } => {}
            }
        }
        totals
    }
}

/// Writes a path so that a line holds exactly one entry and stays readable: valid UTF-8 is kept,
/// and a backslash, a control character or a byte that is not UTF-8 becomes `\xHH`.
fn escape(bytes: &[u8], out: &mut String) {
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            if ch == '\\' || ch.is_control() {
                let mut utf8 = [0u8; 4];
                for byte in ch.encode_utf8(&mut utf8).bytes() {
                    out.push_str(&format!("\\x{byte:02x}"));
                }
            } else {
                out.push(ch);
            }
        }
        for byte in chunk.invalid() {
            out.push_str(&format!("\\x{byte:02x}"));
        }
    }
}

fn unescape(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        if first != b'\\' {
            bytes.push(first);
            rest = tail;
            continue;
        }
        let hex = tail.strip_prefix(b"x")?.get(..2)?;
        bytes.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
        rest = &tail[3..];
    }
    Some(bytes)
}

// ───────────────────────────── sealing ─────────────────────────────

/// Turns the upper directory a command left into a layer, and returns its manifest.
///
/// Sealing removes the kernel's per-mount bookkeeping and hashes what remains. Times and owners
/// are left out, so two runs that write the same bytes produce the same manifest.
///
/// Returns `None` when the command changed nothing.
pub fn seal(upper: &Path) -> Result<Option<Manifest>> {
    let manifest = walk(upper, true)?;
    Ok((!manifest.items.is_empty()).then_some(manifest))
}

/// Reads a sealed layer again and returns the manifest of what is on disk now.
pub fn scan(layer: &Path) -> Result<Manifest> {
    walk(layer, false)
}

fn walk(root: &Path, strip: bool) -> Result<Manifest> {
    let mut walker = Walker {
        manifest: Manifest::default(),
        buffer: vec![0u8; 1 << 20],
        hashed: HashMap::new(),
        strip,
    };
    let outcome = (|| {
        if strip {
            strip_bookkeeping(root, false)?;
        }
        walker.directory(root, Path::new(""))
    })();
    outcome.context(|| format!("reading the layer at {}", root.display()))?;
    Ok(walker.manifest)
}

struct Walker {
    manifest: Manifest,
    buffer: Vec<u8>,
    /// Content hashes by inode, for files with more than one name. Build tools hard-link their
    /// outputs, and each one is read once.
    hashed: HashMap<u64, Digest>,
    strip: bool,
}

impl Walker {
    fn directory(&mut self, dir: &Path, relative: &Path) -> io::Result<()> {
        for entry in list(dir)? {
            let path = dir.join(&entry.name);
            let relative = relative.join(&entry.name);
            let what = match entry.kind {
                Kind::File => {
                    if self.strip {
                        strip_bookkeeping(&path, false)?;
                    }
                    let content = match self.hashed.get(&entry.inode) {
                        Some(content) if entry.links > 1 => *content,
                        _ => {
                            let content = hash(fs::File::open(&path)?, &mut self.buffer)?;
                            if entry.links > 1 {
                                self.hashed.insert(entry.inode, content);
                            }
                            content
                        }
                    };
                    What::File {
                        size: entry.size,
                        content,
                    }
                }
                Kind::Dir { opaque } => What::Dir { opaque },
                Kind::Symlink => What::Symlink {
                    target: fs::read_link(&path)?,
                },
                Kind::Whiteout => What::Whiteout,
                Kind::Special => What::Special,
            };
            let is_dir = matches!(what, What::Dir { .. });
            self.manifest.items.push(Item {
                path: relative.clone(),
                mode: entry.mode,
                what,
            });
            if is_dir {
                if self.strip {
                    strip_bookkeeping(&path, true)?;
                }
                self.directory(&path, &relative)?;
            }
        }
        Ok(())
    }
}

/// Removes the attributes overlayfs left on `path`, except the opaque marker on a directory.
fn strip_bookkeeping(path: &Path, keep_opaque: bool) -> io::Result<()> {
    let stale = sys::list_xattrs(path)?
        .into_iter()
        .filter(|name| name.starts_with(OVERLAY_PREFIX) && !(keep_opaque && name == OPAQUE));
    stale
        .into_iter()
        .try_for_each(|name| sys::remove_xattr(path, &name))
}

/// Says that a layer on disk is not the one the journal recorded.
pub fn mismatch(id: &str, expected: Digest, found: Digest) -> Error {
    Error::new(ErrorKind::Corrupt, format!("layer {id} is not what the journal recorded: its manifest hashes to {} and the journal says {}. A crash can tear a layer, because pirca does not flush them to disk.", found.short(), expected.short()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(bytes: &[u8]) -> PathBuf {
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }

    #[test]
    fn a_manifest_survives_a_round_trip_with_awkward_names() {
        let manifest = Manifest {
            items: vec![
                Item {
                    path: "src".into(),
                    mode: 0o755,
                    what: What::Dir { opaque: false },
                },
                Item {
                    path: "src/main.rs".into(),
                    mode: 0o644,
                    what: What::File {
                        size: 12,
                        content: Digest::of(b"fn main() {}"),
                    },
                },
                Item {
                    path: "build".into(),
                    mode: 0o700,
                    what: What::Dir { opaque: true },
                },
                Item {
                    path: "año nuevo.txt".into(),
                    mode: 0o600,
                    what: What::File {
                        size: 0,
                        content: Digest::of(b""),
                    },
                },
                Item {
                    path: name(b"tab\there\nand a newline"),
                    mode: 0o644,
                    what: What::Whiteout,
                },
                Item {
                    path: name(b"not-utf8-\xff\xfe"),
                    mode: 0o644,
                    what: What::Special,
                },
                Item {
                    path: name(b"back\\slash"),
                    mode: 0o777,
                    what: What::Symlink {
                        target: name(b"../elsewhere\t\xc3"),
                    },
                },
            ],
        };
        let text = manifest.encode();
        assert_eq!(
            text.lines().count(),
            manifest.items.len(),
            "one line per path, whatever the names contain"
        );
        assert!(
            text.contains("año nuevo.txt"),
            "readable names stay readable"
        );
        assert_eq!(Manifest::decode(&text).unwrap(), manifest);
        assert_eq!(
            manifest.totals(),
            Totals {
                written: 4,
                deleted: 1,
                bytes: 12
            }
        );
    }

    #[test]
    fn the_digest_changes_with_any_field() {
        let item = |mode, content: &[u8]| Item {
            path: "a".into(),
            mode,
            what: What::File {
                size: content.len() as u64,
                content: Digest::of(content),
            },
        };
        let base = Manifest {
            items: vec![item(0o644, b"x")],
        }
        .digest();
        assert_ne!(
            base,
            Manifest {
                items: vec![item(0o755, b"x")]
            }
            .digest()
        );
        assert_ne!(
            base,
            Manifest {
                items: vec![item(0o644, b"y")]
            }
            .digest()
        );
        assert_ne!(
            base,
            Manifest {
                items: vec![Item {
                    path: "a".into(),
                    mode: 0o644,
                    what: What::Whiteout
                }]
            }
            .digest()
        );
    }

    #[test]
    fn malformed_manifests_are_refused() {
        for text in [
            "x\t644\ta\n",
            "f\t644\ta\n",
            "f\t644\ta\t1\tnot-a-hash\n",
            "d\t9z\ta\n",
            "d\t755\n",
            "d\t755\ta\textra\n",
            "d\t755\tbad\\escape\n",
            "d\t755\tcut\\x4\n",
        ] {
            assert!(
                Manifest::decode(text).is_err(),
                "{text:?} should be refused"
            );
        }
    }
}

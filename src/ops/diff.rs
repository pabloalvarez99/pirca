//! What differs between two states, and how it is shown.

use crate::error::{Context, Result};
use crate::show;
use crate::store::tree::Tree;
use crate::store::view::{self, Change, Node, NodeKind, View};
use crate::store::Workspace;
use crate::textdiff;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Which two states to compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Span {
    /// The real directory against a state: everything a commit of that state would change.
    Since(usize),
    /// A state against its parent: what one step changed.
    Step(usize),
}

/// The paths that differ over a span. `under` keeps only the paths inside those directories,
/// given relative to the workspace root. An empty list keeps everything.
pub fn changes(
    workspace: &Workspace,
    tree: &Tree,
    span: Span,
    under: &[PathBuf],
) -> Result<Vec<Change>> {
    let (before, after) = match span {
        Span::Since(state) => (
            View::base(&workspace.root),
            View::at(workspace, tree, state)?,
        ),
        Span::Step(state) => (
            View::at(workspace, tree, tree.nodes[state].parent.unwrap_or(0))?,
            View::at(workspace, tree, state)?,
        ),
    };
    let mut found = view::changes(&before, &after)?;
    if !under.is_empty() {
        found.retain(|change| under.iter().any(|prefix| change.path.starts_with(prefix)));
    }
    Ok(found)
}

/// Counts for a one-line summary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub added: usize,
    pub modified: usize,
    pub deleted: usize,
}

impl Counts {
    pub fn of(changes: &[Change]) -> Counts {
        let mut counts = Counts::default();
        for change in changes {
            match change.letter() {
                'A' => counts.added += 1,
                'D' => counts.deleted += 1,
                _ => counts.modified += 1,
            }
        }
        counts
    }

    pub fn total(&self) -> usize {
        self.added + self.modified + self.deleted
    }

    /// `3 paths (1 added, 2 modified)`, or `nothing`.
    pub fn describe(&self) -> String {
        if self.total() == 0 {
            return "nothing".to_string();
        }
        let parts: Vec<String> = [
            (self.added, "added"),
            (self.modified, "modified"),
            (self.deleted, "deleted"),
        ]
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, word)| format!("{count} {word}"))
        .collect();
        format!(
            "{} ({})",
            show::count(self.total() as u64, "path", "paths"),
            parts.join(", ")
        )
    }
}

/// How text is decorated for a terminal. With `color` off every method returns its input.
#[derive(Clone, Copy)]
pub struct Paint {
    pub color: bool,
}

impl Paint {
    fn wrap(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    /// A line of a diff, colored by its first byte.
    fn line(&self, sign: u8, text: &str) -> String {
        match sign {
            b'+' => self.wrap("32", text),
            b'-' => self.wrap("31", text),
            b'@' => self.wrap("36", text),
            _ => text.to_string(),
        }
    }

    fn letter(&self, letter: char) -> String {
        let code = match letter {
            'A' => "32",
            'D' => "31",
            _ => "33",
        };
        self.wrap(code, &letter.to_string())
    }
}

/// A path as `git` writes it in a patch: quoted only when it has to be.
pub fn quoted(prefix: &str, path: &Path) -> String {
    let bytes = path.as_os_str().as_bytes();
    let plain = bytes
        .iter()
        .all(|byte| *byte >= 0x20 && *byte != b'"' && *byte != b'\\' && *byte != 0x7f);
    if plain {
        return format!("{prefix}{}", String::from_utf8_lossy(bytes));
    }
    let mut out = format!("\"{prefix}");
    for byte in bytes {
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(*byte as char),
            _ => out.push_str(&format!("\\{byte:03o}")),
        }
    }
    out.push('"');
    out
}

/// One line per changed path: its letter, the path, and how much it changed.
pub fn summary(changes: &[Change], paint: Paint) -> String {
    let mut out = String::new();
    for change in changes {
        let detail = match (&change.before, &change.after) {
            (
                _,
                Some(Node {
                    kind: NodeKind::Dir,
                    ..
                }),
            )
            | (
                Some(Node {
                    kind: NodeKind::Dir,
                    ..
                }),
                None,
            ) => "directory".to_string(),
            (
                _,
                Some(Node {
                    kind: NodeKind::File { size, .. },
                    ..
                }),
            ) => show::bytes(*size),
            (
                Some(Node {
                    kind: NodeKind::File { size, .. },
                    ..
                }),
                None,
            ) => show::bytes(*size),
            (
                _,
                Some(Node {
                    kind: NodeKind::Symlink { target },
                    ..
                }),
            ) => format!("-> {}", target.display()),
            _ => String::new(),
        };
        // A bit that makes a program run as the file's owner or group is said in words, on a
        // new file too. Whoever reads this before a commit must not miss it.
        let special = |mode: u32| match mode & 0o6000 {
            0 => "",
            0o4000 => " (setuid)",
            0o2000 => " (setgid)",
            _ => " (setuid, setgid)",
        };
        let mode = match (&change.before, &change.after) {
            (Some(before), Some(after)) if before.mode != after.mode && change.letter() == 'M' => {
                format!(
                    "  mode {:o} -> {:o}{}",
                    before.mode,
                    after.mode,
                    special(after.mode)
                )
            }
            (_, Some(after)) if after.mode & 0o6000 != 0 => {
                format!("  mode {:o}{}", after.mode, special(after.mode))
            }
            _ => String::new(),
        };
        out.push_str(&format!(
            "{} {}  {}{}\n",
            paint.letter(change.letter()),
            quoted("", &change.path),
            detail,
            mode
        ));
    }
    out
}

/// Files larger than this are not compared line by line.
const TEXT_LIMIT: u64 = 4 << 20;

/// What a patch can say about one side of a change: the mode `git` would record, and the bytes.
struct Side {
    git_mode: u32,
    /// `None` when the content is too large or not text.
    text: Option<Vec<u8>>,
}

fn side(node: &Option<Node>) -> Result<Option<Side>> {
    let Some(node) = node else { return Ok(None) };
    Ok(match &node.kind {
        NodeKind::File { size, .. } => {
            let text = if *size <= TEXT_LIMIT {
                Some(
                    fs::read(&node.location)
                        .context(|| format!("reading {}", node.location.display()))?,
                )
                .filter(|bytes| textdiff::is_text(bytes))
            } else {
                None
            };
            Some(Side {
                git_mode: if node.mode & 0o111 != 0 {
                    0o100755
                } else {
                    0o100644
                },
                text,
            })
        }
        // To git a symbolic link is a small file whose content is where it points.
        NodeKind::Symlink { target } => Some(Side {
            git_mode: 0o120000,
            text: Some(target.as_os_str().as_bytes().to_vec()),
        }),
        // Patches do not describe directories, pipes, sockets or devices.
        NodeKind::Dir | NodeKind::Pipe | NodeKind::Other => None,
    })
}

/// The bytes of one side for a line comparison. A side that does not exist is an empty text.
/// `None` when the side is not text.
fn text_of(side: Option<&Side>) -> Option<&[u8]> {
    match side {
        None => Some(&[]),
        Some(side) => side.text.as_deref(),
    }
}

/// The changes as one patch in git's format. `git apply` accepts it when every changed file
/// is text. Directories and special files are left out, as git leaves them out.
pub fn patch(changes: &[Change], paint: Paint) -> Result<String> {
    let mut out = String::new();
    for change in changes {
        let (before, after) = (side(&change.before)?, side(&change.after)?);
        if before.is_none() && after.is_none() {
            continue;
        }
        let (old_name, new_name) = (quoted("a/", &change.path), quoted("b/", &change.path));
        let bold = |text: String| paint.wrap("1", &text);
        // A file that turns into a link, or the reverse, is a deletion and then an addition.
        let pairs: Vec<(Option<&Side>, Option<&Side>)> = match (&before, &after) {
            (Some(old), Some(new)) if (old.git_mode == 0o120000) != (new.git_mode == 0o120000) => {
                vec![(Some(old), None), (None, Some(new))]
            }
            _ => vec![(before.as_ref(), after.as_ref())],
        };
        for (old, new) in pairs {
            out.push_str(&bold(format!("diff --git {old_name} {new_name}")));
            out.push('\n');
            match (old, new) {
                (None, Some(new)) => out.push_str(&format!("new file mode {:o}\n", new.git_mode)),
                (Some(old), None) => {
                    out.push_str(&format!("deleted file mode {:o}\n", old.git_mode))
                }
                (Some(old), Some(new)) if old.git_mode != new.git_mode => out.push_str(&format!(
                    "old mode {:o}\nnew mode {:o}\n",
                    old.git_mode, new.git_mode
                )),
                _ => {}
            }
            let (Some(old_text), Some(new_text)) = (text_of(old), text_of(new)) else {
                out.push_str(&format!(
                    "Binary files {} and {} differ\n",
                    if old.is_some() {
                        &old_name
                    } else {
                        "/dev/null"
                    },
                    if new.is_some() {
                        &new_name
                    } else {
                        "/dev/null"
                    }
                ));
                continue;
            };
            let body =
                textdiff::unified(old_text, new_text, 3, &|sign, line| paint.line(sign, line));
            if body.is_empty() {
                continue;
            }
            out.push_str(&bold(format!(
                "--- {}",
                if old.is_some() {
                    &old_name
                } else {
                    "/dev/null"
                }
            )));
            out.push('\n');
            out.push_str(&bold(format!(
                "+++ {}",
                if new.is_some() {
                    &new_name
                } else {
                    "/dev/null"
                }
            )));
            out.push('\n');
            out.push_str(&body);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_quoted_only_when_git_would() {
        assert_eq!(
            quoted("a/", Path::new("src/año nuevo.rs")),
            "a/src/año nuevo.rs"
        );
        assert_eq!(quoted("b/", Path::new("tab\there")), "\"b/tab\\there\"");
        assert_eq!(
            quoted("a/", Path::new("quote\"and\\slash")),
            "\"a/quote\\\"and\\\\slash\""
        );
        assert_eq!(quoted("a/", Path::new("bell\x07")), "\"a/bell\\007\"");
    }

    #[test]
    fn counts_read_as_a_sentence() {
        assert_eq!(Counts::default().describe(), "nothing");
        assert_eq!(
            Counts {
                added: 1,
                modified: 0,
                deleted: 0
            }
            .describe(),
            "1 path (1 added)"
        );
        assert_eq!(
            Counts {
                added: 1,
                modified: 2,
                deleted: 3
            }
            .describe(),
            "6 paths (1 added, 2 modified, 3 deleted)"
        );
    }
}

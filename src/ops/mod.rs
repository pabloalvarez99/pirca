//! The verbs. Each function here completes one operation on a workspace: it takes the locks it
//! needs, reads the journal, does its work and appends what happened. Callers never sequence
//! those parts themselves. The command line, the shell and the MCP server all call these.

pub mod admit;
pub mod capture;
pub mod commit;
pub mod diff;
pub mod nav;
pub mod race;
pub mod replay;
pub mod step;
pub mod verify;

use crate::error::{Context, Error, Kind, Result};
use crate::policy;
use crate::store::journal::{Event, Opened};
use crate::store::tree::{Status, Tree};
use crate::store::view::{self, View};
use crate::store::{HeadLock, Store, Workspace};
use crate::sys;
use std::fs;
use std::path::{Path, PathBuf};

/// The directory a new workspace covers when none is named: the enclosing git repository, so
/// that a command run in a subdirectory can still touch the whole project, or else `dir` itself.
pub fn default_root(dir: &Path) -> PathBuf {
    dir.ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
        .unwrap_or(dir)
        .to_path_buf()
}

/// Opens a new workspace on `root` with the policy the request describes.
pub fn open(store: &Store, root: &Path, request: &policy::Request) -> Result<Workspace> {
    let root = root
        .canonicalize()
        .context(|| format!("resolving {}", root.display()))?;
    if !root.is_dir() {
        return Err(Error::new(
            Kind::Usage,
            format!("{} is not a directory", root.display()),
        ));
    }
    for other in store.list()? {
        if other.root.starts_with(&root) || root.starts_with(&other.root) {
            return Err(Error::new(Kind::Refused, format!("a workspace is already open on {}, and workspaces cannot be nested. Commit or discard it first.", other.root.display())));
        }
    }
    let (policy, env) = policy::resolve(&root, request)?;
    let home = PathBuf::from(&policy.home);
    let root_text = root
        .to_str()
        .ok_or_else(|| {
            Error::new(
                Kind::Refused,
                format!("{} is not valid UTF-8", root.display()),
            )
        })?
        .to_string();
    let workspace = store.create(
        &root,
        Opened {
            root: root_text,
            policy,
            env,
            version: env!("CARGO_PKG_VERSION").to_string(),
        },
    )?;
    if let Some(identity) = policy::git_identity(&home) {
        fs::write(workspace.home_dir().join(".gitconfig"), identity)
            .context(|| "writing the private git identity".into())?;
    }
    Ok(workspace)
}

/// The workspace covering `dir`, opened as the request says if there is none yet.
///
/// When one is already open, its policy stands. A request that asks for something it does
/// not give is refused instead of being silently ignored.
pub fn find_or_open(
    store: &Store,
    dir: &Path,
    root: Option<&Path>,
    request: &policy::Request,
) -> Result<(Workspace, bool)> {
    let dir = dir
        .canonicalize()
        .context(|| format!("resolving {}", dir.display()))?;
    let start = match root {
        Some(root) => root
            .canonicalize()
            .context(|| format!("resolving {}", root.display()))?,
        None => dir.clone(),
    };
    if let Some((workspace, tree)) = store.find_loaded(&start)? {
        if root.is_some() && workspace.root != start {
            return Err(Error::new(Kind::Refused, format!("a workspace is already open on {}, and workspaces cannot be nested. Commit or discard it first.", workspace.root.display())));
        }
        let opened = tree.opened;
        if !policy::covers(&opened.policy, &opened.env, &workspace.root, request)? {
            return Err(Error::new(
                Kind::Refused,
                format!("a workspace is already open on {} and its policy was fixed when it opened. See it with `pirca policy`. Commit or discard it to open one with other settings.", workspace.root.display()),
            ));
        }
        return Ok((workspace, false));
    }
    let root = root.map_or_else(|| default_root(&dir), Path::to_path_buf);
    Ok((open(store, &root, request)?, true))
}

/// The open workspace covering `dir`, for verbs that only make sense when one exists.
pub fn require(store: &Store, dir: &Path) -> Result<Workspace> {
    let dir = dir
        .canonicalize()
        .context(|| format!("resolving {}", dir.display()))?;
    store.find(&dir)?.ok_or_else(|| Error::new(Kind::NoWorkspace, format!("no workspace is open on {} or any directory above it. `pirca run` or `pirca shell` opens one.", dir.display())))
}

/// Refuses to continue on a workspace whose commit was interrupted.
pub fn require_open(tree: &Tree) -> Result<()> {
    match &tree.status {
        Status::Open => Ok(()),
        Status::Committing(head) => Err(Error::new(
            Kind::Refused,
            format!(
                "a commit of head {head:?} was interrupted. Run `pirca commit` again to finish it."
            ),
        )),
        Status::Committed | Status::Discarded => {
            Err(Error::new(Kind::NoWorkspace, "this workspace has ended"))
        }
    }
}

/// Runs `decide` under the journal lock once this process holds every head, so that no command
/// is running in the workspace and none can start. Returns the locks, which the caller keeps
/// for as long as that must stay true.
pub(crate) fn transact_alone<T>(
    workspace: &Workspace,
    why: &str,
    mut decide: impl FnMut(&Tree) -> Result<(Vec<Event>, T)>,
) -> Result<(Tree, T, Vec<HeadLock>)> {
    let mut held: Vec<(String, HeadLock)> = Vec::new();
    loop {
        for name in workspace.load()?.heads.keys() {
            if !held.iter().any(|(mine, _)| mine == name) {
                held.push((name.clone(), workspace.lock_head(name, why)?));
            }
        }
        // A head can be created between reading the journal and locking. The decision is made
        // only when the heads seen under the journal lock are exactly the ones held.
        let (tree, value) = workspace.transact(|tree| {
            if tree
                .heads
                .keys()
                .all(|name| held.iter().any(|(mine, _)| mine == name))
            {
                decide(tree).map(|(events, value)| (events, Some(value)))
            } else {
                Ok((Vec::new(), None))
            }
        })?;
        if let Some(value) = value {
            return Ok((
                tree,
                value,
                held.into_iter().map(|(_, lock)| lock).collect(),
            ));
        }
    }
}

/// Tells whoever opened a workspace that it is open, and what they would rather hear now
/// than at the end: that nothing done in it can be committed.
pub fn announce(workspace: &Workspace) {
    let root = workspace.root.display();
    eprintln!("pirca: opened a workspace on {root}");
    if let Err(error) = sys::can_change_dir(&workspace.root) {
        eprintln!("pirca: {root} cannot be written to ({error}), so a commit there will be refused. Steps, `pirca diff` and `pirca status` work all the same.");
    }
}

/// What a discard dropped.
pub struct Discarded {
    pub steps: usize,
    /// When a commit had begun and was given up: its head, and how many of its paths were
    /// not written yet, if that could still be told.
    pub given_up: Option<(String, Option<usize>)>,
}

/// Ends the workspace and drops every change.
///
/// A commit that has begun and not finished leaves the real directory partly written, and
/// then a discard is refused, because `commit` can still finish the job. With `force` the
/// rest of that commit is given up, and what it wrote stays.
pub fn discard(workspace: &Workspace, force: bool) -> Result<Discarded> {
    let (tree, begun, _locks) = transact_alone(workspace, "discard", |tree| {
        let begun = match &tree.status {
            Status::Committing(head) if force => Some(head.clone()),
            Status::Committing(head) => {
                return Err(Error::new(
                    Kind::Refused,
                    format!("a commit of head {head:?} was interrupted, and part of it may be written to {}. `pirca commit` finishes it. `pirca discard --force` gives up the rest and leaves what is written.", workspace.root.display()),
                ))
            }
            _ => {
                require_open(tree)?;
                None
            }
        };
        Ok((vec![Event::Discarded], begun))
    })?;
    // What still differs from the real directory is what the commit had not written.
    let given_up = begun.map(|head| {
        let left = tree
            .head(&head)
            .and_then(|state| {
                view::changes(
                    &View::base(&workspace.root),
                    &View::at(workspace, &tree, state)?,
                )
            })
            .ok()
            .map(|changes| changes.len());
        (head, left)
    });
    workspace.archive()?;
    Ok(Discarded {
        steps: tree.nodes.len() - 1,
        given_up,
    })
}

/// Ends a workspace that has no step, and says whether it did. A caller that opened a
/// workspace for a command which then could not run uses this, so that no empty workspace
/// is left for someone to find and wonder about. A workspace that has a step by now, or
/// that someone is running a command in, stays.
pub fn drop_unused(workspace: &Workspace) -> bool {
    let dropped = transact_alone(workspace, "discard", |tree| {
        require_open(tree)?;
        match tree.nodes.len() {
            1 => Ok((vec![Event::Discarded], ())),
            _ => Err(Error::new(Kind::Refused, "the workspace has steps")),
        }
    });
    dropped.is_ok() && workspace.archive().is_ok()
}

/// Checks that the layers of a state are still on disk. pirca does not flush layers, so a
/// crash can lose one. The error names the last step that is whole, where work can go on.
///
/// `newest` limits the check to that many of the newest layers. A step mounts no more than
/// those when a squash stands for the older ones, and a crash loses the newest layers first.
/// Without the limit every command would look at one directory for each step behind it.
pub fn require_layers(
    workspace: &Workspace,
    tree: &Tree,
    state: usize,
    newest: Option<usize>,
) -> Result<()> {
    let layered: Vec<(usize, &str)> = tree
        .ancestry(state)
        .into_iter()
        .filter_map(|number| {
            let layer = tree.nodes[number].step.as_ref()?.layer.as_ref()?;
            Some((number, layer.id.as_str()))
        })
        .take(newest.unwrap_or(usize::MAX))
        .collect();
    let lost = layered
        .iter()
        .rev()
        .find(|(_, id)| !workspace.layer_dir(id).is_dir())
        .map(|(number, _)| *number);
    let Some(lost) = lost else { return Ok(()) };
    let whole = tree.nodes[lost].parent.unwrap_or(0);
    Err(Error::new(
        Kind::Corrupt,
        format!("the layer of step {lost} is gone. A crash can do that, because pirca does not flush layers to disk. Step {whole} is the last one that is whole: `pirca goto {whole}` continues from there."),
    ))
}

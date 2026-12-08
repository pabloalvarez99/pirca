//! Moving heads around the tree of states: undo, redo, goto, fork and drop.
//!
//! None of these touch a layer. They append one record that says where a head now points.

use super::require_open;
use crate::error::{Error, Kind, Result};
use crate::store::journal::Event;
use crate::store::tree::{Tree, MAIN};
use crate::store::{check_head_name, Workspace};

/// Where a head was and where it is now, as step numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Moved {
    pub from: usize,
    pub to: usize,
}

fn move_head(
    workspace: &Workspace,
    head: &str,
    why: &str,
    pick: impl FnOnce(&Tree, usize) -> Result<usize>,
) -> Result<Moved> {
    let _lock = workspace.lock_head(head, why)?;
    let (_, moved) = workspace.transact(|tree| {
        require_open(tree)?;
        let from = tree.head(head)?;
        let to = pick(tree, from)?;
        let events = if to == from {
            Vec::new()
        } else {
            vec![Event::Moved {
                head: head.to_string(),
                to: tree.nodes[to].id,
            }]
        };
        Ok((events, Moved { from, to }))
    })?;
    Ok(moved)
}

/// Moves the head back `steps` states. The states it leaves stay in the tree.
pub fn undo(workspace: &Workspace, head: &str, steps: usize) -> Result<Moved> {
    move_head(workspace, head, "undo", |tree, from| {
        let path = tree.ancestry(from);
        path.get(steps).copied().ok_or_else(|| {
            Error::new(
                Kind::Usage,
                format!(
                    "cannot undo {steps} steps: the head is {} steps from the start",
                    path.len() - 1
                ),
            )
        })
    })
}

/// Moves the head forward `steps` states, along the way it last came back. It goes to no
/// state that the head has not been on.
pub fn redo(workspace: &Workspace, head: &str, steps: usize) -> Result<Moved> {
    move_head(workspace, head, "redo", |tree, from| {
        let mut at = from;
        for done in 0..steps {
            at = tree.next(head, at).ok_or_else(|| {
                let why = match done {
                    0 => format!("there is nothing to redo at step {from}. `redo` brings back steps that `undo` or `goto` went back from, and `goto` goes to any step."),
                    _ => format!("cannot redo {steps} steps: only {done} can be brought back at step {from}"),
                };
                Error::new(Kind::Usage, why)
            })?;
        }
        Ok(at)
    })
}

/// Points the head at any state, by step number.
pub fn goto(workspace: &Workspace, head: &str, number: usize) -> Result<Moved> {
    move_head(workspace, head, "goto", |tree, _| {
        if number < tree.nodes.len() {
            Ok(number)
        } else {
            Err(Error::new(
                Kind::Usage,
                format!(
                    "there is no step {number}. The last one is {}.",
                    tree.nodes.len() - 1
                ),
            ))
        }
    })
}

/// Creates a head named `name` at step `at`, or where `from` points. Returns the step number.
pub fn fork(workspace: &Workspace, name: &str, from: &str, at: Option<usize>) -> Result<usize> {
    check_head_name(name)?;
    let (_, at) = workspace.transact(|tree| {
        require_open(tree)?;
        if tree.heads.contains_key(name) {
            return Err(Error::new(
                Kind::Usage,
                format!("a head named {name:?} already exists"),
            ));
        }
        let at = match at {
            Some(number) if number < tree.nodes.len() => number,
            Some(number) => {
                return Err(Error::new(
                    Kind::Usage,
                    format!("there is no step {number}"),
                ))
            }
            None => tree.head(from)?,
        };
        Ok((
            vec![Event::Forked {
                head: name.to_string(),
                at: tree.nodes[at].id,
            }],
            at,
        ))
    })?;
    Ok(at)
}

/// Removes a head. The states it visited stay in the tree.
pub fn drop_head(workspace: &Workspace, name: &str) -> Result<()> {
    if name == MAIN {
        return Err(Error::new(Kind::Usage, "the main head cannot be dropped"));
    }
    let _lock = workspace.lock_head(name, "drop")?;
    workspace.transact(|tree| {
        require_open(tree)?;
        tree.head(name)?;
        Ok((
            vec![Event::Dropped {
                head: name.to_string(),
            }],
            (),
        ))
    })?;
    crate::store::layer::remove_tree(&workspace.head_dir(name))?;
    Ok(())
}

//! The state of a workspace, rebuilt from its journal.
//!
//! States form a tree. The root is the directory as it was when the workspace opened. Every
//! other state is its parent plus the layer one command left. A head is a name for a state.
//! Undo, redo, forks and races only move heads; they never change a state.
//!
//! The fold is where the journal is validated. Code that holds a [`Tree`] can trust it.

use super::journal::{Event, Opened, Program, Record, ShellState, StateId, Step};
use crate::error::{Error, Kind, Result};
use crate::hash::Digest;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

/// The head every workspace starts with.
pub const MAIN: &str = "main";

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Open,
    /// A commit of this head started and did not finish.
    Committing(String),
    Committed,
    Discarded,
}

#[derive(Clone, Debug)]
pub struct Node {
    pub id: StateId,
    /// The index of the parent state. `None` for the root.
    pub parent: Option<usize>,
    /// The command that produced this state. `None` for the root.
    pub step: Option<Step>,
    pub at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct Tree {
    pub opened: Opened,
    pub status: Status,
    /// States in the order they were created. A state's index is its step number. A state
    /// never changes, so the copies of a tree share them.
    pub nodes: Vec<Rc<Node>>,
    index: HashMap<StateId, usize>,
    /// Head name to the step number it points at.
    pub heads: BTreeMap<String, usize>,
    /// For each head, the way it last came back: the state it was on, by the state behind
    /// it that it went to. `redo` follows this way forward again.
    trail: HashMap<String, HashMap<usize, usize>>,
}

fn corrupt(seq: u64, what: impl std::fmt::Display) -> Error {
    Error::new(Kind::Corrupt, format!("journal record {seq}: {what}"))
}

impl Tree {
    pub fn fold(records: &[Record]) -> Result<Tree> {
        let mut records = records.iter();
        let first = records
            .next()
            .ok_or_else(|| Error::new(Kind::Corrupt, "the journal is empty"))?;
        let Event::Opened(opened) = &first.event else {
            return Err(corrupt(0, "the first record is not `opened`"));
        };
        let mut tree = Tree {
            opened: opened.clone(),
            status: Status::Open,
            nodes: vec![Rc::new(Node {
                id: first.hash,
                parent: None,
                step: None,
                at_ms: first.at_ms,
            })],
            index: HashMap::from([(first.hash, 0)]),
            heads: BTreeMap::from([(MAIN.to_string(), 0)]),
            trail: HashMap::new(),
        };
        for record in records {
            tree.apply(record)?;
        }
        Ok(tree)
    }

    /// Takes in the record that follows the ones the tree was folded from.
    pub(super) fn apply(&mut self, record: &Record) -> Result<()> {
        let seq = record.seq;
        if matches!(self.status, Status::Committed | Status::Discarded) {
            return Err(corrupt(seq, "a record follows the end of the workspace"));
        }
        match &record.event {
            Event::Opened(_) => return Err(corrupt(seq, "a second `opened`")),
            Event::Stepped(step) => {
                let parent = self
                    .find(&step.parent)
                    .ok_or_else(|| corrupt(seq, "the step's parent state does not exist"))?;
                let head = self
                    .heads
                    .get_mut(&step.head)
                    .ok_or_else(|| corrupt(seq, format!("head {:?} does not exist", step.head)))?;
                if *head != parent {
                    return Err(corrupt(
                        seq,
                        format!("head {:?} was not at the step's parent", step.head),
                    ));
                }
                *head = self.nodes.len();
                self.index.insert(record.hash, self.nodes.len());
                self.nodes.push(Rc::new(Node {
                    id: record.hash,
                    parent: Some(parent),
                    step: Some(step.clone()),
                    at_ms: record.at_ms,
                }));
            }
            Event::Moved { head, to } => {
                let to = self
                    .find(to)
                    .ok_or_else(|| corrupt(seq, "the target state does not exist"))?;
                let from = self
                    .heads
                    .insert(head.clone(), to)
                    .ok_or_else(|| corrupt(seq, format!("head {head:?} does not exist")))?;
                // When the head went back, each state on the way remembers the one after it.
                let way = self.ancestry(from);
                if let Some(depth) = way.iter().position(|state| *state == to) {
                    let trail = self.trail.entry(head.clone()).or_default();
                    for pair in way[..=depth].windows(2) {
                        trail.insert(pair[1], pair[0]);
                    }
                }
            }
            Event::Forked { head, at } => {
                let at = self
                    .find(at)
                    .ok_or_else(|| corrupt(seq, "the fork's state does not exist"))?;
                if self.heads.insert(head.clone(), at).is_some() {
                    return Err(corrupt(seq, format!("head {head:?} already exists")));
                }
            }
            Event::Dropped { head } => {
                if head == MAIN || self.heads.remove(head).is_none() {
                    return Err(corrupt(seq, format!("head {head:?} cannot be dropped")));
                }
                self.trail.remove(head);
            }
            Event::Committing { head } => {
                if !self.heads.contains_key(head) {
                    return Err(corrupt(seq, format!("head {head:?} does not exist")));
                }
                self.status = Status::Committing(head.clone());
            }
            Event::Committed { state } => {
                self.find(state)
                    .ok_or_else(|| corrupt(seq, "the committed state does not exist"))?;
                self.status = Status::Committed;
            }
            Event::Discarded => self.status = Status::Discarded,
        }
        Ok(())
    }

    pub fn find(&self, id: &Digest) -> Option<usize> {
        self.index.get(id).copied()
    }

    /// The step number a head points at.
    pub fn head(&self, name: &str) -> Result<usize> {
        self.heads.get(name).copied().ok_or_else(|| {
            let known: Vec<&str> = self.heads.keys().map(String::as_str).collect();
            Error::new(
                Kind::Usage,
                format!(
                    "there is no head named {name:?}. Heads: {}",
                    known.join(", ")
                ),
            )
        })
    }

    /// The step numbers from `node` back to the root, newest first.
    pub fn ancestry(&self, node: usize) -> Vec<usize> {
        let mut path = vec![node];
        while let Some(parent) =
            self.nodes[*path.last().expect("the path starts with one node")].parent
        {
            path.push(parent);
        }
        path
    }

    /// The directory and environment a shell line starts with at this state: what the nearest
    /// earlier shell line left behind, or the root directory and the workspace's environment.
    pub fn shell(&self, node: usize) -> ShellState {
        self.ancestry(node)
            .into_iter()
            .find_map(|index| self.nodes[index].step.as_ref()?.shell.clone())
            .unwrap_or_else(|| ShellState {
                cwd: self.opened.root.clone(),
                env: self.opened.env.clone(),
            })
    }

    /// True when a shell line ran on the way to this state. Until one has, the shell has no
    /// directory of its own.
    pub fn has_shell_line(&self, node: usize) -> bool {
        self.ancestry(node).into_iter().any(|index| {
            matches!(
                self.nodes[index].step.as_ref().map(|step| &step.program),
                Some(Program::Shell(_))
            )
        })
    }

    /// The state that follows `node` for a head that moves forward: the one the head last
    /// came back from. A state can have several that follow it, and after a race most of
    /// them are states the head never was on: the lanes that lost, and the judge's steps.
    pub fn next(&self, head: &str, node: usize) -> Option<usize> {
        self.trail.get(head)?.get(&node).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::super::journal::{encode, Keep, LayerRef, Program, NO_PREVIOUS};
    use super::*;
    use crate::jail::{Exit, Network, Usage};
    use crate::policy::Policy;

    /// Builds a journal in memory, the way the real one grows.
    struct Log(Vec<Record>);

    impl Log {
        fn new() -> Log {
            let policy = Policy {
                network: Network::Isolated,
                home: "/home/u".into(),
                shadowed: vec![],
                read_only: vec![],
                shared: vec![],
                masked: vec![],
            };
            let mut log = Log(Vec::new());
            log.push(Event::Opened(Opened {
                root: "/r".into(),
                policy,
                env: vec![("PATH".into(), "/bin".into())],
                version: "t".into(),
            }));
            log
        }

        fn push(&mut self, event: Event) -> StateId {
            let prev = self.0.last().map_or(NO_PREVIOUS, |record| record.hash);
            let seq = self.0.len() as u64;
            let (_, hash) = encode(seq, seq, prev, &event);
            self.0.push(Record {
                seq,
                at_ms: seq,
                prev,
                event,
                hash,
            });
            hash
        }

        fn step(
            &mut self,
            head: &str,
            parent: StateId,
            layer: Option<&str>,
            shell_cwd: Option<&str>,
        ) -> StateId {
            self.push(Event::Stepped(Step {
                head: head.into(),
                parent,
                program: Program::Shell("x".into()),
                cwd: "/r".into(),
                env: vec![],
                keep: Keep::Always,
                started_us: self.0.len() as u64,
                exit: Exit::Code(0),
                usage: Usage::default(),
                layer: layer.map(|id| LayerRef {
                    id: id.into(),
                    digest: Digest::of(id.as_bytes()),
                    written: 1,
                    deleted: 0,
                    bytes: 0,
                }),
                shell: shell_cwd.map(|cwd| ShellState {
                    cwd: cwd.into(),
                    env: vec![],
                }),
                output: None,
            }))
        }

        fn tree(&self) -> Tree {
            Tree::fold(&self.0).unwrap()
        }

        fn root(&self) -> StateId {
            self.0[0].hash
        }
    }

    /// The layers that make up a state, newest first.
    fn chain_ids(tree: &Tree, node: usize) -> Vec<&str> {
        tree.ancestry(node)
            .into_iter()
            .filter_map(|index| tree.nodes[index].step.as_ref()?.layer.as_ref())
            .map(|layer| layer.id.as_str())
            .collect()
    }

    fn children(tree: &Tree, node: usize) -> Vec<usize> {
        (0..tree.nodes.len())
            .filter(|index| tree.nodes[*index].parent == Some(node))
            .collect()
    }

    #[test]
    fn steps_extend_the_chain_newest_first() {
        let mut log = Log::new();
        let a = log.step(MAIN, log.root(), Some("a"), None);
        let b = log.step(MAIN, a, None, None);
        log.step(MAIN, b, Some("c"), None);
        let tree = log.tree();
        assert_eq!(tree.head(MAIN).unwrap(), 3);
        assert_eq!(chain_ids(&tree, 3), ["c", "a"]);
        assert_eq!(tree.ancestry(3), [3, 2, 1, 0]);
    }

    #[test]
    fn undo_then_a_new_step_makes_a_branch_and_keeps_the_old_one() {
        let mut log = Log::new();
        let a = log.step(MAIN, log.root(), Some("a"), None);
        log.step(MAIN, a, Some("b"), None);
        log.push(Event::Moved {
            head: MAIN.into(),
            to: a,
        });
        log.step(MAIN, a, Some("c"), None);
        let tree = log.tree();
        assert_eq!(chain_ids(&tree, tree.head(MAIN).unwrap()), ["c", "a"]);
        assert_eq!(children(&tree, 1), [2, 3]);
        assert_eq!(
            chain_ids(&tree, 2),
            ["b", "a"],
            "the undone state is still there"
        );
    }

    #[test]
    fn a_head_goes_forward_the_way_it_came_back() {
        let mut log = Log::new();
        let a = log.step(MAIN, log.root(), Some("a"), None);
        // Three states follow `a`, as after a race of three lanes. The head is on the second.
        log.push(Event::Forked {
            head: "lane".into(),
            at: a,
        });
        log.step("lane", a, Some("one"), None);
        let won = log.step(MAIN, a, Some("two"), None);
        let after = log.step(MAIN, won, Some("more"), None);
        log.push(Event::Moved {
            head: "lane".into(),
            to: a,
        });
        log.step("lane", a, Some("three"), None);
        assert_eq!(children(&log.tree(), 1), [2, 3, 5]);
        // The head has not come back from any of them, so none follows for it.
        assert_eq!(log.tree().next(MAIN, 1), None);

        // The head goes back two states, and forward again the same way.
        log.push(Event::Moved {
            head: MAIN.into(),
            to: a,
        });
        let tree = log.tree();
        assert_eq!(
            (tree.next(MAIN, 1), tree.next(MAIN, 3), tree.next(MAIN, 4)),
            (Some(3), Some(4), None)
        );
        // The other head has its own way. It came back from `one`.
        assert_eq!(tree.next("lane", 1), Some(2));

        // A move that is not a way back changes nothing, and a later way back replaces the earlier.
        log.push(Event::Moved {
            head: MAIN.into(),
            to: after,
        });
        assert_eq!(log.tree().next(MAIN, 1), Some(3));
        log.push(Event::Moved {
            head: MAIN.into(),
            to: log.0[3].hash,
        });
        log.push(Event::Moved {
            head: MAIN.into(),
            to: a,
        });
        assert_eq!(log.tree().next(MAIN, 1), Some(2));
    }

    #[test]
    fn heads_move_independently() {
        let mut log = Log::new();
        let a = log.step(MAIN, log.root(), Some("a"), None);
        log.push(Event::Forked {
            head: "lane".into(),
            at: a,
        });
        log.step("lane", a, Some("l"), None);
        log.step(MAIN, a, Some("m"), None);
        let tree = log.tree();
        assert_eq!(chain_ids(&tree, tree.head("lane").unwrap()), ["l", "a"]);
        assert_eq!(chain_ids(&tree, tree.head(MAIN).unwrap()), ["m", "a"]);
        assert!(tree.ancestry(tree.head("lane").unwrap()).contains(&1));
        assert!(!tree
            .ancestry(tree.head("lane").unwrap())
            .contains(&tree.head(MAIN).unwrap()));
    }

    #[test]
    fn the_shell_state_is_the_nearest_one_recorded_and_undo_restores_it() {
        let mut log = Log::new();
        let a = log.step(MAIN, log.root(), None, Some("/r/src"));
        let b = log.step(MAIN, a, None, None);
        log.step(MAIN, b, None, Some("/r/tests"));
        let tree = log.tree();
        assert_eq!(tree.shell(0).cwd, "/r");
        assert_eq!(
            tree.shell(0).env,
            [("PATH".to_string(), "/bin".to_string())]
        );
        assert_eq!(tree.shell(2).cwd, "/r/src");
        assert_eq!(tree.shell(3).cwd, "/r/tests");
    }

    #[test]
    fn records_that_contradict_the_tree_are_refused() {
        type Build = Box<dyn Fn(&mut Log)>;
        let cases: Vec<(&str, Build)> = vec![
            (
                "unknown parent",
                Box::new(|log| {
                    log.step(MAIN, Digest::of(b"nope"), None, None);
                }),
            ),
            (
                "unknown head",
                Box::new(|log| {
                    log.step("ghost", log.root(), None, None);
                }),
            ),
            (
                "head elsewhere",
                Box::new(|log| {
                    let a = log.step(MAIN, log.root(), None, None);
                    log.step(MAIN, a, None, None);
                    log.step(MAIN, a, None, None);
                }),
            ),
            (
                "move to unknown state",
                Box::new(|log| {
                    log.push(Event::Moved {
                        head: MAIN.into(),
                        to: Digest::of(b"nope"),
                    });
                }),
            ),
            (
                "fork twice",
                Box::new(|log| {
                    log.push(Event::Forked {
                        head: "x".into(),
                        at: log.root(),
                    });
                    log.push(Event::Forked {
                        head: "x".into(),
                        at: log.root(),
                    });
                }),
            ),
            (
                "drop main",
                Box::new(|log| {
                    log.push(Event::Dropped { head: MAIN.into() });
                }),
            ),
            (
                "record after the end",
                Box::new(|log| {
                    log.push(Event::Discarded);
                    log.step(MAIN, log.root(), None, None);
                }),
            ),
        ];
        for (name, build) in cases {
            let mut log = Log::new();
            build(&mut log);
            let error = Tree::fold(&log.0)
                .err()
                .unwrap_or_else(|| panic!("{name} should be refused"));
            assert_eq!(error.kind, Kind::Corrupt, "{name}");
        }
    }

    #[test]
    fn an_interrupted_commit_is_visible_and_a_finished_one_closes_the_workspace() {
        let mut log = Log::new();
        let a = log.step(MAIN, log.root(), Some("a"), None);
        log.push(Event::Committing { head: MAIN.into() });
        assert_eq!(log.tree().status, Status::Committing(MAIN.into()));
        log.push(Event::Committed { state: a });
        assert_eq!(log.tree().status, Status::Committed);
    }
}

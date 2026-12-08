//! Checking that what is on disk is what the journal recorded.
//!
//! The journal is a chain of hashes, and reading it checks the chain. Each step in it names
//! its layer by the hash of everything the layer held. `verify` reads every layer again and
//! compares. What a step printed is not hashed, so only its presence and its size are checked.

use super::capture::{self, Channel};
use crate::error::Result;
use crate::hash::Digest;
use crate::store::journal::LayerRef;
use crate::store::layer::{self, Item, Manifest};
use crate::store::tree::Tree;
use crate::store::Workspace;
use std::collections::BTreeMap;
use std::path::Path;

/// The most paths that are named for one damaged layer.
const PATHS_SHOWN: usize = 5;

/// Something on disk that is not what the journal recorded.
#[derive(Debug)]
pub struct Damage {
    pub step: usize,
    pub what: String,
    /// The paths in a layer that are not what its step wrote, when they can be told.
    pub paths: Vec<String>,
}

#[derive(Debug)]
pub struct Report {
    pub records: usize,
    /// The hash of the last record. Every record holds the hash of the one before it, so
    /// this one value stands for the whole journal. A journal that lost its last lines still
    /// reads as a journal, and only this value shows the loss.
    pub seal: Digest,
    /// How many layers and outputs the journal names.
    pub layers: usize,
    pub outputs: usize,
    pub damaged_layers: Vec<Damage>,
    pub damaged_outputs: Vec<Damage>,
}

impl Report {
    pub fn is_whole(&self) -> bool {
        self.damaged_layers.is_empty() && self.damaged_outputs.is_empty()
    }

    /// The oldest step behind `state`, or `state` itself, whose layer is damaged.
    pub fn first_damaged_behind(&self, tree: &Tree, state: usize) -> Option<usize> {
        tree.ancestry(state).into_iter().rev().find(|number| self.damaged_layers.iter().any(|damage| damage.step == *number))
    }
}

/// Reads the whole workspace again and compares it with its journal.
pub fn verify(workspace: &Workspace) -> Result<(Tree, Report)> {
    let records = workspace.records()?;
    let tree = Tree::fold(&records)?;
    let seal = records.last().map(|record| record.hash).unwrap_or(crate::store::journal::NO_PREVIOUS);
    let mut report = Report { records: records.len(), seal, layers: 0, outputs: 0, damaged_layers: Vec::new(), damaged_outputs: Vec::new() };
    for (number, node) in tree.nodes.iter().enumerate() {
        let Some(step) = &node.step else { continue };
        if let Some(recorded) = &step.layer {
            report.layers += 1;
            report.damaged_layers.extend(layer_damage(workspace, number, recorded));
        }
        if let Some(output) = &step.output {
            report.outputs += 1;
            for (channel, total) in [(Channel::Stdout, output.stdout_bytes), (Channel::Stderr, output.stderr_bytes)] {
                let what = match capture::recorded(&workspace.out_dir(), &output.id, channel, total) {
                    Ok(stream) if stream.is_whole() => continue,
                    Ok(stream) => format!("its {} holds {} bytes, and the step stored {}", channel.name(), stream.stored, stream.expected()),
                    Err(_) => format!("its {} is gone", channel.name()),
                };
                report.damaged_outputs.push(Damage { step: number, what, paths: Vec::new() });
            }
        }
    }
    Ok((tree, report))
}

fn layer_damage(workspace: &Workspace, step: usize, recorded: &LayerRef) -> Option<Damage> {
    let dir = workspace.layer_dir(&recorded.id);
    if !dir.is_dir() {
        return Some(Damage { step, what: format!("layer {} is gone", recorded.id), paths: Vec::new() });
    }
    let found = match layer::scan(&dir) {
        Ok(found) => found,
        Err(error) => return Some(Damage { step, what: format!("layer {} cannot be read: {error}", recorded.id), paths: Vec::new() }),
    };
    let digest = found.digest();
    if digest == recorded.digest {
        return None;
    }
    let what = format!("layer {} hashes to {}, and the journal says {}", recorded.id, digest.short(), recorded.digest.short());
    let paths = workspace.kept_manifest(recorded).map(|kept| differences(&kept, &found)).unwrap_or_default();
    Some(Damage { step, what, paths })
}

/// The paths where a layer on disk is not the layer its manifest describes, a few of them.
fn differences(recorded: &Manifest, found: &Manifest) -> Vec<String> {
    fn by_path(manifest: &Manifest) -> BTreeMap<&Path, &Item> {
        manifest.items.iter().map(|item| (item.path.as_path(), item)).collect()
    }
    let (recorded, found) = (by_path(recorded), by_path(found));
    let mut said = Vec::new();
    let mut more = 0;
    let mut say = |text: String| {
        if said.len() < PATHS_SHOWN {
            said.push(text);
        } else {
            more += 1;
        }
    };
    for (path, was) in &recorded {
        match found.get(path) {
            None => say(format!("{} is gone", path.display())),
            Some(is) if is.what != was.what => say(format!("{} is not what the step wrote", path.display())),
            Some(is) if is.mode != was.mode => say(format!("{} has mode {:o}, and the step left {:o}", path.display(), is.mode, was.mode)),
            Some(_) => {}
        }
    }
    for path in found.keys().filter(|path| !recorded.contains_key(*path)) {
        say(format!("{} was not there", path.display()));
    }
    if more > 0 {
        said.push(format!("and {more} more"));
    }
    said
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::layer::What;

    fn file(path: &str, mode: u32, content: &[u8]) -> Item {
        Item { path: path.into(), mode, what: What::File { size: content.len() as u64, content: Digest::of(content) } }
    }

    #[test]
    fn the_paths_that_differ_are_named_with_what_happened_to_them() {
        let recorded = Manifest { items: vec![file("changed", 0o644, b"a"), file("gone", 0o644, b"b"), file("mode", 0o644, b"c"), file("same", 0o644, b"d")] };
        let found = Manifest { items: vec![file("added", 0o644, b"x"), file("changed", 0o644, b"other"), file("mode", 0o600, b"c"), file("same", 0o644, b"d")] };
        assert_eq!(differences(&recorded, &found), ["changed is not what the step wrote", "gone is gone", "mode has mode 600, and the step left 644", "added was not there"]);
        assert!(differences(&recorded, &recorded).is_empty());
    }

    #[test]
    fn a_layer_that_differs_in_many_paths_names_a_few() {
        let recorded = Manifest { items: (0..20).map(|number| file(&format!("f{number:02}"), 0o644, b"a")).collect() };
        let said = differences(&recorded, &Manifest::default());
        assert_eq!(said.len(), PATHS_SHOWN + 1);
        assert_eq!(said.last().unwrap(), "and 15 more");
    }
}

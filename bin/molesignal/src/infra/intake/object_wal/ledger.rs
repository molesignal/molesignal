// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Which WAL objects of a writer epoch are still needed, and by which datasets.
//!
//! One object holds the records of every dataset whose writes shared its group commit. A flush
//! releases its dataset's hold on the objects up to the sequence it covers; an object goes once
//! no dataset holds it any more.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use domain::storage::PhysicalDatasetId;
use object_store::path::Path;

struct Held {
    path: Path,
    holders: usize,
}

#[derive(Default)]
pub(super) struct Ledger {
    objects: BTreeMap<u64, Held>,
    by_dataset: HashMap<PhysicalDatasetId, BTreeSet<u64>>,
    /// Objects no dataset holds whose deletion failed; handed out again by the next release.
    undeleted: Vec<(u64, Path)>,
}

impl Ledger {
    /// Records an object written, or perhaps written, with records of `datasets`.
    pub fn remember<'a>(
        &mut self,
        sequence: u64,
        path: Path,
        datasets: impl IntoIterator<Item = &'a PhysicalDatasetId>,
    ) {
        let mut holders = 0;

        for dataset in datasets {
            let held = self.by_dataset.entry(dataset.clone()).or_default();

            if held.insert(sequence) {
                holders += 1;
            }
        }

        self.objects.insert(sequence, Held { path, holders });
    }

    /// Ends `dataset`'s hold on the objects up to and including `sequence`. Returns the objects
    /// to delete: those nothing holds any more, and those whose deletion failed before.
    pub fn release(&mut self, dataset: &PhysicalDatasetId, sequence: u64) -> Vec<(u64, Path)> {
        let mut doomed = std::mem::take(&mut self.undeleted);

        let Some(held) = self.by_dataset.get_mut(dataset) else {
            return doomed;
        };

        let kept = held.split_off(&sequence.saturating_add(1));
        let released = std::mem::replace(held, kept);

        if held.is_empty() {
            self.by_dataset.remove(dataset);
        }

        for sequence in released {
            let Some(object) = self.objects.get_mut(&sequence) else {
                continue;
            };

            object.holders = object.holders.saturating_sub(1);

            if object.holders == 0
                && let Some(object) = self.objects.remove(&sequence)
            {
                doomed.push((sequence, object.path));
            }
        }

        doomed
    }

    /// Keeps objects whose deletion failed, for the next release to try again.
    pub fn undeleted(&mut self, failed: Vec<(u64, Path)>) {
        self.undeleted.extend(failed);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.objects.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(name: &str) -> PhysicalDatasetId {
        PhysicalDatasetId::from_string(name)
    }

    fn sequences(objects: &[(u64, Path)]) -> Vec<u64> {
        let mut sequences: Vec<u64> = objects.iter().map(|(sequence, _)| *sequence).collect();
        sequences.sort_unstable();
        sequences
    }

    #[test]
    fn an_object_goes_once_every_dataset_in_it_has_flushed_past_it() {
        let (a, b) = (id("a"), id("b"));
        let mut ledger = Ledger::default();
        ledger.remember(1, Path::from("1"), [&a, &b]);
        ledger.remember(2, Path::from("2"), [&a]);
        ledger.remember(3, Path::from("3"), [&b]);

        assert_eq!(sequences(&ledger.release(&a, 2)), vec![2]);
        assert_eq!(ledger.len(), 2, "b still holds 1 and 3");

        assert_eq!(sequences(&ledger.release(&b, 1)), vec![1]);
        assert!(ledger.release(&b, 1).is_empty(), "released once");
        assert_eq!(sequences(&ledger.release(&b, u64::MAX)), vec![3]);
        assert_eq!(ledger.len(), 0);
    }

    #[test]
    fn a_failed_deletion_comes_back_with_the_next_release() {
        let (a, b) = (id("a"), id("b"));
        let mut ledger = Ledger::default();
        ledger.remember(1, Path::from("1"), [&a]);

        let doomed = ledger.release(&a, 1);
        ledger.undeleted(doomed);

        assert_eq!(sequences(&ledger.release(&b, 5)), vec![1]);
        assert!(ledger.release(&b, 5).is_empty());
    }
}

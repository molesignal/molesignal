// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! When the samples of a file's series were taken. One scrape or export gives a sample to every
//! series of a target at the same time, so the series of a target have the same list of times,
//! and a file holds few different lists. They are kept in the index: a query then knows which
//! rows of a series are in its window and does not read the time column.

use std::{collections::HashMap, ops::Range, sync::Arc};

use serde::{Deserialize, Serialize};

/// The rows of a file per time the lists hold, at least, for them to be kept. Series that share
/// no times would make them as large as the time column.
const MIN_ROWS_PER_TIME: usize = 8;

/// Times the lists may hold before their number is held against the rows seen so far: the first
/// series of a file have had no chance to share theirs.
const TIMES_BEFORE_JUDGED: usize = 64 * 1024;

/// The times of every series, each different list kept once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SeriesTimes {
    /// Newest first, as the rows are.
    #[serde(with = "gaps")]
    lists: Vec<Arc<[i64]>>,
    /// The place of each series' list.
    ids: Vec<u32>,
}

impl SeriesTimes {
    /// Whether each of the series has as many times, in order, as `rows` says it has rows.
    pub(super) fn consistent(&self, rows: &[u32]) -> bool {
        self.ids.len() == rows.len()
            && self.ids.iter().zip(rows).all(|(id, rows)| {
                self.lists
                    .get(*id as usize)
                    .is_some_and(|times| times.len() == *rows as usize)
            })
            && self
                .lists
                .iter()
                .all(|times| times.is_sorted_by(|newer, older| newer >= older))
    }

    pub(super) fn of(&self, series: usize) -> &[i64] {
        &self.lists[self.ids[series] as usize]
    }

    /// Which rows of each series, counted from its first, are later than `start` and not later
    /// than `end`.
    pub(super) fn within(&self, start: i64, end: i64) -> RowsWithin<'_> {
        let rows = self
            .lists
            .iter()
            .map(|times| {
                let newest = times.partition_point(|time| *time > end);
                let oldest = times.partition_point(|time| *time > start);
                newest as u64..oldest.max(newest) as u64
            })
            .collect();

        RowsWithin {
            rows,
            ids: &self.ids,
        }
    }

    /// Bytes the times hold in memory.
    pub(super) fn weight(&self) -> usize {
        let lists = self.lists.iter().map(|times| times.len() * 8 + 32);
        lists.sum::<usize>() + self.ids.len() * 4
    }
}

/// The rows of each series in a window of time.
pub struct RowsWithin<'a> {
    /// By the place of the list of times.
    rows: Vec<Range<u64>>,
    ids: &'a [u32],
}

impl RowsWithin<'_> {
    pub fn of(&self, series: usize) -> Range<u64> {
        self.rows[self.ids[series] as usize].clone()
    }
}

/// Gathers the times of the series as they are met.
#[derive(Default)]
pub(super) struct SeriesTimesBuilder {
    /// Those of the series being added.
    current: Vec<i64>,
    lists: Vec<Arc<[i64]>>,
    known: HashMap<Arc<[i64]>, u32>,
    ids: Vec<u32>,
    /// Times in `lists`.
    listed: usize,
    /// Rows of the series closed.
    rows: usize,
    given_up: bool,
}

impl SeriesTimesBuilder {
    /// More rows of the series being added, newest first.
    pub(super) fn add(&mut self, times: &[i64]) {
        if !self.given_up {
            self.current.extend_from_slice(times);
        }
    }

    /// The rows of the series being added have all been given.
    pub(super) fn close(&mut self) {
        if self.given_up || self.current.is_empty() {
            return;
        }

        self.rows += self.current.len();

        let last = self
            .ids
            .last()
            .copied()
            .filter(|last| *self.lists[*last as usize] == *self.current);

        let id = match last.or_else(|| self.known.get(self.current.as_slice()).copied()) {
            Some(id) => id,
            None => {
                let id = self.lists.len() as u32;
                let times = Arc::<[i64]>::from(self.current.as_slice());

                self.listed += times.len();
                self.lists.push(times.clone());
                self.known.insert(times, id);
                id
            }
        };

        self.ids.push(id);
        self.current.clear();

        if self.listed > TIMES_BEFORE_JUDGED && !self.worth_keeping() {
            *self = Self {
                given_up: true,
                ..Self::default()
            };
        }
    }

    pub(super) fn finish(mut self) -> Option<SeriesTimes> {
        self.close();

        (!self.given_up && self.worth_keeping()).then_some(SeriesTimes {
            lists: self.lists,
            ids: self.ids,
        })
    }

    fn worth_keeping(&self) -> bool {
        self.listed * MIN_ROWS_PER_TIME <= self.rows
    }
}

/// Lists of times are written as their first time and the gaps after it: samples come at a steady
/// pace, so the gaps are nearly all the same.
mod gaps {
    use serde::{Deserializer, Serializer};

    use super::*;

    pub(super) fn serialize<S: Serializer>(
        lists: &[Arc<[i64]>],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(lists.iter().map(|times| {
            let before = std::iter::once(&0).chain(times.iter());

            times
                .iter()
                .zip(before)
                .map(|(time, before)| time.wrapping_sub(*before))
                .collect::<Vec<_>>()
        }))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<Arc<[i64]>>, D::Error> {
        let lists = Vec::<Vec<i64>>::deserialize(deserializer)?;

        Ok(lists
            .into_iter()
            .map(|gaps| {
                gaps.into_iter()
                    .scan(0_i64, |time, gap| {
                        *time = time.wrapping_add(gap);
                        Some(*time)
                    })
                    .collect()
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gathered(series: &[Vec<i64>]) -> Option<SeriesTimes> {
        let mut builder = SeriesTimesBuilder::default();

        for times in series {
            for part in times.chunks(3) {
                builder.add(part);
            }

            builder.close();
        }

        builder.finish()
    }

    fn every(step: i64, from: i64, count: i64) -> Vec<i64> {
        (0..count).map(|at| from - at * step).collect()
    }

    #[test]
    fn series_of_one_target_share_their_times() {
        let (a, b) = (every(15, 1_000, 10), every(15, 1_007, 10));
        let mut series = vec![a.clone(); 12];
        series.extend(vec![b.clone(); 12]);
        series.push(a.clone());

        let times = gathered(&series).expect("shared times are kept");

        assert_eq!(times.lists.len(), 2);
        assert!((0..series.len()).all(|at| times.of(at) == series[at]));
        assert!(times.consistent(&[10; 25]));
        assert!(!times.consistent(&[9; 25]));

        // Later than the start, not later than the end.
        let within = times.within(970, 1_000);
        assert_eq!((within.of(0), within.of(12)), (0..2, 1..3));

        let outside = times.within(2_000, 3_000);
        assert!(outside.of(0).is_empty());

        let mut cbor = Vec::new();
        ciborium::into_writer(&times, &mut cbor).unwrap();
        let back: SeriesTimes = ciborium::from_reader(cbor.as_slice()).unwrap();
        assert_eq!(back, times);
    }

    #[test]
    fn times_no_series_share_are_not_kept() {
        let few = (0..20)
            .map(|at| every(15, 1_000 + at, 10))
            .collect::<Vec<_>>();

        assert_eq!(gathered(&few), None);

        let many = (0..2_000)
            .map(|at| every(15, 1_000 + at, 50))
            .collect::<Vec<_>>();

        assert_eq!(gathered(&many), None);
    }
}

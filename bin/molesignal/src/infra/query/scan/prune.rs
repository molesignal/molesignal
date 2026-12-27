// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The pruning pipeline: the steps that leave a query's files out before any is read.
//!
//! Each step proves some atoms of the where tree ([`WhereTree`]) false in a file and adds them to
//! the file's [`Refutations`]; a file whose tree can no longer hold is left out. A step proves only
//! the atoms it understands, so an `OR` whose branches are refuted by different steps still leaves
//! a file out. The steps run cheapest first:
//!
//! 1. the files' own stage ([`FilePruner`]), each step taken only when the stream has what it
//!    reads: [`shards`] (the shard a file was written to), [`filters`] (the partition's or the
//!    segment's filters), [`columns`] (the catalog's column statistics);
//! 2. the full-text index ([`tantivy_pruner`](crate::infra::query::tantivy_pruner)), opened only
//!    for the files left, which also counts the rows of whole-value atoms;
//! 3. the rows of each file, which the SQL engine chooses from the index's pages and the block
//!    filters with what the steps before proved (see
//!    `search::datafusion_engine::selection`).
//!
//! The pipeline records the files each stage leaves in the query's stats.

pub mod columns;
pub mod filters;
pub mod refutations;
pub mod shards;

use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use domain::{storage::QueryFile, stream::StreamDefinition};
use query_language::{Refuted, WhereTree};

use self::{filters::FilterTerms, refutations::Refutations};
use crate::infra::{
    query::{
        catalog_source::CatalogQuerySource,
        stats::{self, QueryStats, Stage},
        tantivy_pruner::{self, IndexedAtom, Pruned, TantivyPruner, indexed_atoms},
    },
    storage::filters::FilterRef,
};

/// A step of the files' own stage: it proves atoms false from what is known of each file without
/// opening it.
#[async_trait]
pub trait FilePruner: Send + Sync {
    /// The atoms the step can prove false in a file.
    fn mask(&self) -> Refuted;

    /// `files` whose where tree may still hold once the step proved what it can.
    async fn prune(&self, files: Vec<QueryFile>, refutations: &mut Refutations) -> Vec<QueryFile>;
}

/// What the filters of a table's files are read from: the catalog, and the filter objects of the
/// sealed partitions and of the segments, by segment id.
pub struct FilterSources<'a> {
    pub catalog: Option<&'a CatalogQuerySource>,
    pub partitions: &'a HashMap<String, String>,
    pub segments: &'a HashMap<String, FilterRef>,
}

/// One query's pipeline over its main table.
pub struct Pruning {
    refutations: Refutations,
    shards: shards::Atoms,
    filters: FilterTerms,
    columns: Option<columns::Atoms>,
    /// The atoms the full-text index can answer; none when no step could leave a file out.
    indexed: Vec<IndexedAtom>,
    /// Whether proving every atom the steps understand could leave a file out.
    prunable: bool,
    stats: Option<Arc<QueryStats>>,
}

impl Pruning {
    /// The pipeline for `tree` over a stream defined by `definition`.
    pub fn new(tree: WhereTree, definition: Option<&StreamDefinition>) -> Self {
        let shards = shards::Atoms::new(&tree);
        let filters = FilterTerms::new(definition, &tree);
        let columns = definition.map(|definition| columns::Atoms::new(&tree, &definition.schema));
        let indexed =
            definition.map_or_else(Vec::new, |definition| indexed_atoms(&tree, definition));
        let refutations = Refutations::new(tree);

        // When proving every atom the steps understand still leaves no file out, no step is taken.
        let prunable = refutations.could_drop(
            shards.mask()
                | filters.mask()
                | columns.as_ref().map_or(0, columns::Atoms::mask)
                | tantivy_pruner::mask(&indexed),
        );

        Self {
            refutations,
            shards,
            filters,
            columns,
            indexed: if prunable { indexed } else { Vec::new() },
            prunable,
            stats: stats::current(),
        }
    }

    /// The files of the window less those the files' own stage leaves out.
    pub async fn files(
        &mut self,
        mut files: Vec<QueryFile>,
        sources: FilterSources<'_>,
    ) -> Vec<QueryFile> {
        let stats = self.stats.as_deref();
        stats::files(stats, Stage::Candidates, &files);

        if self.prunable {
            // A step is taken only when the stream has what it reads.
            let filters = sources.catalog.map(|catalog| filters::Step {
                terms: &self.filters,
                catalog,
                partitions: sources.partitions,
                segments: sources.segments,
            });

            let steps: [Option<&dyn FilePruner>; 3] = [
                Some(&self.shards),
                filters.as_ref().map(|step| step as &dyn FilePruner),
                self.columns.as_ref().map(|step| step as &dyn FilePruner),
            ];

            for step in steps.into_iter().flatten() {
                if step.mask() != 0 {
                    files = step.prune(files, &mut self.refutations).await;
                }
            }
        }

        stats::files(stats, Stage::AfterFilters, &files);
        files
    }

    /// `files` less those the full-text index leaves out, with the rows of each left that its
    /// whole-value atoms count; `index_keys` are the files' index archives.
    pub async fn index(
        &mut self,
        pruner: &TantivyPruner,
        files: Vec<QueryFile>,
        index_keys: &HashMap<String, String>,
    ) -> kernel::Result<Pruned> {
        let pruned = pruner
            .prune_counting(files, &self.indexed, &mut self.refutations, index_keys)
            .await
            .map_err(|error| kernel::Error::internal(format!("tantivy prune: {error}")))?;

        stats::files(self.stats.as_deref(), Stage::AfterIndex, &pruned.files);
        Ok(pruned)
    }

    /// Whether the full-text index has atoms to answer.
    pub fn indexes(&self) -> bool {
        !self.indexed.is_empty()
    }

    /// The atoms the full-text index can answer.
    pub fn indexed(&self) -> &[IndexedAtom] {
        &self.indexed
    }

    /// Whether the index's counts bound the rows of each file: a page in time order then reads
    /// the files with the most first.
    pub fn counts_rows(&self) -> bool {
        tantivy_pruner::counts_rows(self.refutations.tree(), &self.indexed)
    }

    pub fn filter_terms(&self) -> &FilterTerms {
        &self.filters
    }

    pub fn refutations(&self) -> &Refutations {
        &self.refutations
    }
}

#[async_trait]
impl FilePruner for shards::Atoms {
    fn mask(&self) -> Refuted {
        shards::Atoms::mask(self)
    }

    async fn prune(&self, files: Vec<QueryFile>, refutations: &mut Refutations) -> Vec<QueryFile> {
        refutations.retain(files, |file| self.refuted(file))
    }
}

#[async_trait]
impl FilePruner for columns::Atoms {
    fn mask(&self) -> Refuted {
        columns::Atoms::mask(self)
    }

    async fn prune(&self, files: Vec<QueryFile>, refutations: &mut Refutations) -> Vec<QueryFile> {
        refutations.retain(files, |file| self.refuted(file))
    }
}

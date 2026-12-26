// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Series indexes read back for queries. A bundle never changes once written, so a decoded index
//! is kept, absence included, under the key of the bundle it is a section of; queries that miss
//! the same one at once share one read.

use std::sync::Arc;

use kernel::{Error, Result};
use moka::future::Cache;
use object_store::ObjectStore;

use super::SeriesIndex;
use crate::infra::storage::index_bundle::SectionRef;

/// Bytes of decoded indexes kept.
const CACHE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone)]
pub struct SeriesIndexCache {
    segments: Cache<String, Option<Arc<SeriesIndex>>>,
}

impl Default for SeriesIndexCache {
    fn default() -> Self {
        let segments = Cache::builder()
            .max_capacity(CACHE_BYTES)
            .weigher(|_key: &String, value: &Option<Arc<SeriesIndex>>| {
                let bytes = value.as_ref().map_or(1, |index| index.weight().max(1));
                u32::try_from(bytes).unwrap_or(u32::MAX)
            })
            .build();

        Self { segments }
    }
}

impl SeriesIndexCache {
    /// The index at `series`; `None` when it cannot be read, and the file is then read by its
    /// label columns. A failed read is logged and not kept.
    pub async fn get(
        &self,
        store: &dyn ObjectStore,
        series: &SectionRef,
    ) -> Option<Arc<SeriesIndex>> {
        // The usual case, without the locking a miss takes.
        if let Some(kept) = self.segments.get(&series.key).await {
            return kept;
        }

        match self
            .segments
            .try_get_with(series.key.clone(), read(store, series))
            .await
        {
            Ok(index) => index,
            Err(error) => {
                tracing::warn!(object_key = series.key, %error, "series index unreadable");
                None
            }
        }
    }
}

async fn read(store: &dyn ObjectStore, series: &SectionRef) -> Result<Option<Arc<SeriesIndex>>> {
    match series.read(store).await {
        Ok(bytes) => Ok(Some(Arc::new(SeriesIndex::decode(&bytes)?))),
        Err(object_store::Error::NotFound { .. }) => Ok(None),
        Err(error) => Err(Error::internal(format!("read series index: {error}"))),
    }
}

#[cfg(test)]
mod tests {
    use object_store::{ObjectStoreExt, PutPayload, memory::InMemory, path::Path};

    use super::{
        super::{SeriesColumn, SeriesSemantics, Stored},
        *,
    };

    #[tokio::test]
    async fn an_index_is_read_once_and_a_missing_object_is_none() {
        let index = SeriesIndex::new(Stored {
            metric: SeriesColumn {
                name: "metric_name".into(),
                values: vec!["up".into()],
                ids: vec![0],
            },
            labels: Vec::new(),
            rows: vec![9],
            semantics: vec![SeriesSemantics::Counter],
            times: None,
        });

        let store = InMemory::new();
        let bytes = index.encode().unwrap();
        let series = SectionRef::whole("series", bytes.len() as u64);

        store
            .put(&Path::from("series"), PutPayload::from(bytes))
            .await
            .unwrap();

        let cache = SeriesIndexCache::default();

        assert_eq!(cache.get(&store, &series).await.as_deref(), Some(&index));

        store.delete(&Path::from("series")).await.unwrap();

        assert!(cache.get(&store, &series).await.is_some());
        assert!(
            cache
                .get(&store, &SectionRef::whole("missing", 1))
                .await
                .is_none()
        );
    }
}

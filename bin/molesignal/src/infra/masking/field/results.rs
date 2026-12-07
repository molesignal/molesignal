// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Masking a tabular query result: which columns are masked and by what, found once from the column
//! names, then applied to the rows in hand or to each value of a result sent a batch at a time.

use std::collections::HashMap;

use domain::{
    masking::{FieldMaskingAlgorithm, ResultMasks},
    query::QueryRequest,
};
use kernel::{Result, ids::Id};
use postgres::cipher::CipherRootKey;
use serde_json::Value;

use super::{FieldMaskingService, aliases::sensitive_columns, mask_value};

/// The masked columns of one result, by position.
pub(super) struct ColumnMasks {
    columns: HashMap<usize, FieldMaskingAlgorithm>,
    root_key: CipherRootKey,
    org_id: Id,
}

impl FieldMaskingService {
    /// The masks for a result of `request` with `columns`; `None` when no column is masked.
    pub(super) async fn column_masks(
        &self,
        request: &QueryRequest,
        columns: &[String],
    ) -> Result<Option<ColumnMasks>> {
        let algorithms = self.algorithms_for_request(request).await?;

        if algorithms.is_empty() {
            return Ok(None);
        }

        let columns = sensitive_columns(columns, &algorithms);

        Ok((!columns.is_empty()).then(|| ColumnMasks {
            columns,
            root_key: self.root_key.clone(),
            org_id: request.org_id.clone(),
        }))
    }
}

impl ColumnMasks {
    pub(super) fn apply(&self, rows: &mut [Vec<Value>]) {
        for row in rows {
            for (index, algorithm) in &self.columns {
                if let Some(value) = row.get_mut(*index) {
                    mask_value(value, algorithm, &self.root_key, &self.org_id);
                }
            }
        }
    }
}

impl ResultMasks for ColumnMasks {
    fn masks(&self, index: usize) -> bool {
        self.columns.contains_key(&index)
    }

    fn mask(&self, index: usize, value: &mut Value) {
        if let Some(algorithm) = self.columns.get(&index) {
            mask_value(value, algorithm, &self.root_key, &self.org_id);
        }
    }
}

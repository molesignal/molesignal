// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Masking a tabular query result. Which fields are masked, and by what, is read once for the
//! request; the columns of the result it turns out to have are then masked by position, a value at a
//! time.

use std::{collections::HashMap, sync::Arc};

use domain::masking::{FieldMaskingAlgorithm, RequestMasks, ResultMasks};
use kernel::ids::Id;
use postgres::cipher::CipherRootKey;
use serde_json::Value;

use super::{aliases::sensitive_columns, mask_value};

/// The masked fields of the streams one request reads, by name.
pub(super) struct FieldMasks {
    algorithms: HashMap<String, FieldMaskingAlgorithm>,
    root_key: CipherRootKey,
    org_id: Id,
}

impl FieldMasks {
    pub(super) fn new(
        algorithms: HashMap<String, FieldMaskingAlgorithm>,
        root_key: CipherRootKey,
        org_id: Id,
    ) -> Self {
        Self {
            algorithms,
            root_key,
            org_id,
        }
    }
}

impl RequestMasks for FieldMasks {
    fn for_columns(&self, columns: &[String]) -> Option<Arc<dyn ResultMasks>> {
        if self.algorithms.is_empty() {
            return None;
        }

        let columns = sensitive_columns(columns, &self.algorithms);

        if columns.is_empty() {
            return None;
        }

        Some(Arc::new(ColumnMasks {
            columns,
            root_key: self.root_key.clone(),
            org_id: self.org_id.clone(),
        }))
    }
}

/// The masked columns of one result, by position.
struct ColumnMasks {
    columns: HashMap<usize, FieldMaskingAlgorithm>,
    root_key: CipherRootKey,
    org_id: Id,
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

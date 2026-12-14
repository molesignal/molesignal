// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The kernel error a failed read answers with.

use std::error::Error as StdError;

use kernel::Error;

use crate::infra::storage::object::production::is_permits_exhausted;

/// A failed read is an internal error, except when object storage was saturated: the request
/// gave up waiting for a free request permit, so it is answered as exhausted resources and can be
/// tried again later.
pub(super) fn read_error(context: &str, error: impl StdError + 'static) -> Error {
    if is_permits_exhausted(&error) {
        return Error::resource_exhausted(format!("{context}: {error}"));
    }

    Error::internal(format!("{context}: {error}"))
}

#[cfg(test)]
mod tests {
    use object_store::Error as OsError;
    use parquet::errors::ParquetError;

    use super::*;

    #[test]
    fn other_read_failures_stay_internal() {
        let error = ParquetError::External(Box::new(OsError::Generic {
            store: "local",
            source: "disk gone".into(),
        }));

        assert!(matches!(
            read_error("parquet read", error),
            Error::Internal(message) if message.starts_with("parquet read: ")
        ));
    }
}

// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What every read of a query's data files shares, whichever engine plans it: SQL scans, the
//! counts and lookups answered on encoded pages, and PromQL's sample reads.

pub mod footers;
pub mod morsels;
pub(crate) mod pages;
pub mod prune;

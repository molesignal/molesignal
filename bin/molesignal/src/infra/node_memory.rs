// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! How much memory this process may take, for the parts of it that size themselves by it.

/// The container's memory limit (cgroup v2, then v1), or else the machine's memory.
pub fn limit_bytes() -> Option<u64> {
    let read = |path: &str| std::fs::read_to_string(path).ok();

    if let Some(value) = read("/sys/fs/cgroup/memory.max")
        && let Ok(bytes) = value.trim().parse::<u64>()
    {
        return Some(bytes);
    }

    // cgroup v1 reports "no limit" as a number near the largest page-aligned i64.
    if let Some(value) = read("/sys/fs/cgroup/memory/memory.limit_in_bytes")
        && let Ok(bytes) = value.trim().parse::<u64>()
        && bytes < 1 << 60
    {
        return Some(bytes);
    }

    read("/proc/meminfo")?
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| {
            rest.trim()
                .trim_end_matches("kB")
                .trim()
                .parse::<u64>()
                .ok()
        })
        .map(|kib| kib * 1024)
}

// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use std::time::Duration;

use kernel::Error;

use super::*;

const MIB: u64 = 1024 * 1024;

fn samples(bytes: u64) -> usize {
    (bytes / SAMPLE_BYTES) as usize
}

#[tokio::test]
async fn a_lease_holds_what_it_charged_until_it_is_dropped() {
    let budget = SampleBudget::new(MIB);
    let lease = budget.lease();

    lease.charge(samples(MIB / 2)).await.unwrap();
    assert_eq!(budget.permits.available_permits(), 8);

    lease.charge(samples(MIB / 4)).await.unwrap();
    assert_eq!(budget.permits.available_permits(), 4);

    drop(lease);
    assert_eq!(budget.permits.available_permits(), 16);
}

#[tokio::test]
async fn a_lease_gives_back_what_it_no_longer_holds() {
    let budget = SampleBudget::new(MIB);
    let lease = budget.lease();

    lease.charge(samples(3 * MIB / 4)).await.unwrap();
    assert_eq!(budget.permits.available_permits(), 4);

    // Half a MiB is not a whole number of samples: one more gives back all of it.
    lease.release(samples(MIB / 2) + 1);
    assert_eq!(budget.permits.available_permits(), 12);

    // What was given back can be charged again, by this query or another.
    lease.charge(samples(MIB / 2)).await.unwrap();
    assert_eq!(budget.permits.available_permits(), 4);

    lease.release(samples(2 * MIB));
    assert_eq!(budget.permits.available_permits(), 16);
}

#[tokio::test]
async fn a_query_larger_than_the_whole_budget_fails_at_once() {
    let budget = SampleBudget::new(MIB);
    let lease = budget.lease();

    let error = lease.charge(samples(2 * MIB)).await.unwrap_err();

    assert!(matches!(error, Error::ResourceExhausted(_)), "{error:?}");
    assert!(error.to_string().contains("1 MiB"), "{error}");
}

#[tokio::test]
async fn a_query_waits_for_budget_other_queries_release() {
    let budget = SampleBudget::with_wait(MIB, Duration::from_secs(5));
    let first = budget.lease();
    first.charge(samples(MIB * 3 / 4)).await.unwrap();

    let second = budget.lease();
    let waiting = tokio::spawn(async move { second.charge(samples(MIB / 2)).await });

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiting.is_finished());

    drop(first);
    waiting.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_query_that_waits_too_long_is_told_to_retry() {
    let budget = SampleBudget::with_wait(MIB, Duration::from_millis(50));
    let first = budget.lease();
    first.charge(samples(MIB * 3 / 4)).await.unwrap();

    let error = budget.lease().charge(samples(MIB / 2)).await.unwrap_err();

    assert!(matches!(error, Error::ResourceExhausted(_)), "{error:?}");
    assert_eq!(error.http_status_code(), 429);
}

#[tokio::test]
async fn the_running_query_finds_its_lease() {
    let budget = SampleBudget::new(MIB);

    assert!(current().is_none());

    LEASE
        .scope(budget.lease(), async {
            let lease = current().expect("lease of the running query");
            lease.charge(samples(MIB / 4)).await.unwrap();
        })
        .await;

    assert_eq!(budget.permits.available_permits(), 16);
}

#[test]
fn an_unset_size_takes_a_share_of_the_memory_limit() {
    assert_eq!(SampleBudget::sized(512).bytes(), 512 * MIB);
    assert!(SampleBudget::sized(0).bytes() >= MINIMUM_BYTES);
}

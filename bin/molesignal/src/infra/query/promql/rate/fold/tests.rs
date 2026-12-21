// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use super::*;

const FUNCS: [&str; 3] = ["rate", "increase", "irate"];

type Point = ((i64, f64), MetricSampleMetadata);

/// A small deterministic generator, so a failing case can be run again.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn metadata_kind(kind: u64, start_us: i64) -> MetricSampleMetadata {
    match kind {
        0 => MetricSampleMetadata::default(),
        1 => MetricSampleMetadata::new(MetricTemporality::Cumulative, Some(false), None),
        2 => MetricSampleMetadata::new(MetricTemporality::Delta, Some(true), Some(start_us)),
        _ => MetricSampleMetadata::new(MetricTemporality::Delta, Some(false), None),
    }
}

/// Samples as files give them: time order, now and then a timestamp read twice, a counter reset,
/// a value that is not finite, and a change of meaning.
fn samples(seed: u64, len: usize) -> Vec<Point> {
    let mut lcg = Lcg(seed);
    let mut out = Vec::with_capacity(len);
    let mut ts = 1_000_000_i64 + lcg.below(5_000_000) as i64;
    let mut value = lcg.below(100) as f64;
    let mut kind = lcg.below(4);

    for _ in 0..len {
        if lcg.below(20) == 0 {
            kind = lcg.below(4);
        }

        value = match lcg.below(30) {
            0 => lcg.below(10) as f64,
            1 => f64::NAN,
            2 => -(lcg.below(10) as f64),
            _ if value.is_finite() => value + lcg.below(50) as f64 / 7.0,
            _ => lcg.below(100) as f64,
        };

        out.push(((ts, value), metadata_kind(kind, ts - 7_000_000)));

        // A timestamp read twice keeps the value read last.
        if lcg.below(10) != 0 {
            ts += 1 + lcg.below(20_000_000) as i64;
        }
    }

    out
}

/// What the functions give over the samples held whole.
fn held(samples: &[Point], func: &str, window: RangeWindow) -> Option<f64> {
    let mut series = Series::default();

    for (sample, metadata) in samples {
        SeriesSink::push(&mut series, *sample, *metadata, i64::MAX);
    }

    SeriesSink::finish(&mut series);

    let metadata = series.metadata_slice(0, series.samples.len());
    rate_window_value_with_metadata(func, &series.samples, metadata, window)
}

/// The samples spread over files as a scan reads them, the files in the order of their first
/// times. With `overlap` files take samples from anywhere, as files of the hour still being written
/// do; without, each holds a stretch of time, as compacted hours do. A file gives a series' rows
/// newest first, as storage keeps them, or now and then oldest first.
fn files(samples: &[Point], seed: u64, overlap: bool) -> Vec<Vec<Point>> {
    let mut lcg = Lcg(seed);
    let count = 1 + lcg.below(6) as usize;
    let mut files = vec![Vec::new(); count];
    let mut file = 0;

    for (index, point) in samples.iter().enumerate() {
        let moves_on = index == 0 || point.0.0 > samples[index - 1].0.0;

        // A time read twice stays in one file, where the row read last is the later one.
        if moves_on {
            file = if overlap {
                lcg.below(count as u64) as usize
            } else {
                (file + usize::from(lcg.below(8) == 0)).min(count - 1)
            };
        }

        files[file].push(*point);
    }

    files.retain(|file| !file.is_empty());
    files.sort_by_key(|file| file[0].0.0);

    // Newest first, keeping the order read among rows of one time.
    for file in &mut files {
        if lcg.below(4) != 0 {
            file.sort_by_key(|point| std::cmp::Reverse(point.0.0));
        }
    }

    files
}

/// The first time of a file.
fn first(file: &[Point]) -> i64 {
    file.iter().map(|point| point.0.0).min().unwrap()
}

/// Folds the files as a scan does, each read knowing the first time of the next.
fn fold(files: &[Vec<Point>]) -> Option<RateFold> {
    let mut fold = RateFold::default();

    for (index, file) in files.iter().enumerate() {
        let bound = files.get(index + 1).map_or(i64::MAX, |next| first(next));

        for (sample, metadata) in file {
            fold.push(*sample, *metadata, bound);
        }

        fold.seal(bound)?;
    }

    Some(fold)
}

/// The same value, but for the order a fold adds up resets and DELTA samples in.
fn assert_same(folded: Option<f64>, held: Option<f64>, case: &str) {
    match (folded, held) {
        (Some(folded), Some(held)) => assert!(
            folded == held
                || (folded.is_nan() && held.is_nan())
                || (folded - held).abs() <= 1e-12 * folded.abs().max(held.abs()),
            "{case}: folded {folded}, held {held}"
        ),
        (folded, held) => assert_eq!(folded, held, "{case}"),
    }
}

#[test]
fn a_fold_gives_what_the_held_samples_give() {
    for seed in 0..400 {
        let samples = samples(seed, 1 + (seed as usize % 150));
        let last_ts = samples.last().unwrap().0.0;

        for overlap in [false, true] {
            let files = files(&samples, seed ^ 0x5eed, overlap);
            let folded = fold(&files).expect("files read in the order of their first times fold");
            let read = files.concat();

            for func in FUNCS {
                for range_secs in [30, 600, 86_400] {
                    let window =
                        RangeWindow::new(last_ts + 3_000_000, Duration::from_secs(range_secs));

                    assert_same(
                        folded.value(func, window),
                        held(&read, func, window),
                        &format!("seed {seed} overlap {overlap} {func} {range_secs}s"),
                    );
                }
            }
        }
    }
}

/// Files that follow each other, each folded on its own as a parallel scan does, then joined in
/// order, give what the held samples give.
#[test]
fn files_folded_on_their_own_and_joined_give_what_the_held_samples_give() {
    for seed in 0..400 {
        let samples = samples(seed, 1 + (seed as usize % 150));
        let last_ts = samples.last().unwrap().0.0;
        let files = files(&samples, seed ^ 0x5eed, false);
        let mut joined = RateFold::default();

        for file in &files {
            let mut own = RateFold::default();

            for (sample, metadata) in file {
                own.push(*sample, *metadata, i64::MAX);
            }

            own.seal(i64::MAX)
                .expect("a file of one stretch of time folds");
            assert!(
                joined.then(own),
                "seed {seed}: files that follow each other join"
            );
        }

        for func in FUNCS {
            for range_secs in [30, 600, 86_400] {
                let window = RangeWindow::new(last_ts + 3_000_000, Duration::from_secs(range_secs));

                assert_same(
                    joined.value(func, window),
                    held(&files.concat(), func, window),
                    &format!("seed {seed} {func} {range_secs}s"),
                );
            }
        }
    }
}

/// Runs of samples of one meaning, as a file with a series index gives them, cut anywhere as
/// batches cut them, fold as the same samples one by one.
#[test]
fn runs_fold_as_their_samples_do() {
    for seed in 0..400 {
        let samples = samples(seed, 1 + (seed as usize % 150));
        let last_ts = samples.last().unwrap().0.0;
        let mut lcg = Lcg(seed ^ 0xcafe);

        for overlap in [false, true] {
            let mut files = files(&samples, seed ^ 0x5eed, overlap);

            for file in &mut files {
                file.sort_by_key(|point| std::cmp::Reverse(point.0.0));
            }

            let mut runs = RateFold::default();

            for (index, file) in files.iter().enumerate() {
                let bound = files.get(index + 1).map_or(i64::MAX, |next| first(next));
                let mut rest = file.as_slice();

                while let Some((_, metadata)) = rest.first() {
                    let same = rest.iter().take_while(|point| point.1 == *metadata).count();
                    let run = 1 + lcg.below(same as u64) as usize;
                    let (now, later) = rest.split_at(run);
                    let (times, values): (Vec<i64>, Vec<f64>) =
                        now.iter().map(|point| point.0).unzip();

                    runs.push_run(&times, &values, *metadata, bound);
                    rest = later;
                }

                runs.seal(bound).expect("runs newest first fold");
            }

            for func in FUNCS {
                for range_secs in [30, 600, 86_400] {
                    let window =
                        RangeWindow::new(last_ts + 3_000_000, Duration::from_secs(range_secs));

                    assert_same(
                        runs.value(func, window),
                        held(&files.concat(), func, window),
                        &format!("seed {seed} overlap {overlap} {func} {range_secs}s"),
                    );
                }
            }
        }
    }
}

/// A file joined after one it overlaps is not folded: the scan reads the window whole instead.
#[test]
fn a_file_joined_before_what_was_folded_is_not_folded() {
    let metadata = MetricSampleMetadata::default();
    let mut earlier = RateFold::default();
    let mut later = RateFold::default();

    for ts in [10, 20, 30] {
        earlier.push((ts, ts as f64), metadata, i64::MAX);
    }

    for ts in [25, 40] {
        later.push((ts, ts as f64), metadata, i64::MAX);
    }

    earlier.seal(i64::MAX).unwrap();
    later.seal(i64::MAX).unwrap();

    assert!(!earlier.then(later));
}

#[test]
fn files_after_their_bound_hold_only_their_own_samples() {
    let metadata = MetricSampleMetadata::default();
    let mut fold = RateFold::default();

    // Compacted hours: nothing is held.
    for ts in [10, 20] {
        assert_eq!(fold.push((ts, ts as f64), metadata, 30), 0);
    }

    assert_eq!(fold.seal(30), Some(0));
    assert!(fold.held.is_empty());

    // Two files of the hour being written, both from 30: the first holds its samples until the
    // second is read.
    for ts in [30, 50] {
        assert_eq!(fold.push((ts, ts as f64), metadata, 30), 1);
    }

    assert_eq!(fold.seal(30), Some(0));
    assert_eq!(fold.held.len(), 2);
    assert!(fold.push((40, 40.0), metadata, i64::MAX) > 0);
    assert_eq!(fold.seal(i64::MAX), Some(3));
    assert!(fold.held.is_empty());
    assert_eq!(fold.folded.unwrap().last_ts(), 50);
}

#[test]
fn a_sample_before_what_was_folded_is_not_folded() {
    let point = |ts| ((ts, 1.0), MetricSampleMetadata::default());

    // The first file said nothing would come before 100; the second breaks it.
    let files = [vec![point(10), point(40)], vec![point(30)]];
    let mut fold = RateFold::default();

    for (sample, metadata) in &files[0] {
        fold.push(*sample, *metadata, 100);
    }

    assert_eq!(fold.seal(100), Some(0));

    for (sample, metadata) in &files[1] {
        fold.push(*sample, *metadata, i64::MAX);
    }

    assert_eq!(fold.seal(i64::MAX), None);
}

#[test]
fn rows_in_any_order_are_held_and_sorted() {
    let point = |ts, value| ((ts, value), MetricSampleMetadata::default());
    let rows = [
        point(30, 3.0),
        point(10, 1.0),
        point(20, 2.0),
        point(20, 5.0),
    ];
    let mut fold = RateFold::default();

    // Buffered batches, which no file order bounds.
    for (sample, metadata) in rows {
        assert_eq!(fold.push(sample, metadata, i64::MIN), 1);
    }

    assert_eq!(fold.seal(i64::MAX), Some(4));

    let window = RangeWindow::new(40, Duration::from_secs(1));

    for func in FUNCS {
        assert_same(fold.value(func, window), held(&rows, func, window), func);
    }
}

#[test]
fn a_file_out_of_time_order_is_not_folded() {
    let metadata = MetricSampleMetadata::default();
    let mut fold = RateFold::default();

    for ts in [30, 10, 20] {
        fold.push((ts, 1.0), metadata, i64::MAX);
    }

    assert_eq!(fold.seal(i64::MAX), None);
}

#[test]
fn a_selector_folds_rows_as_series_builder_reads_them() {
    use arrow::datatypes::{Field, Schema, TimeUnit};

    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "_timestamp",
            DataType::Timestamp(TimeUnit::Microsecond, None),
            false,
        ),
        Field::new("value", DataType::Float64, false),
        Field::new("host", DataType::Utf8, true),
        Field::new("metric_name", DataType::Utf8, false),
    ]));

    let batch = |rows: &[(i64, f64, &str)]| {
        RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(TimestampMicrosecondArray::from(
                    rows.iter().map(|row| row.0).collect::<Vec<_>>(),
                )),
                Arc::new(Float64Array::from(
                    rows.iter().map(|row| row.1).collect::<Vec<_>>(),
                )),
                Arc::new(StringArray::from(
                    rows.iter().map(|row| row.2).collect::<Vec<_>>(),
                )),
                Arc::new(StringArray::from(vec!["requests_total"; rows.len()])),
            ],
        )
        .unwrap()
    };

    // Two files, each with the rows of a series together and in time order.
    let files = [
        batch(&[
            (10_000_000, 1.0, "a"),
            (20_000_000, 4.0, "a"),
            (10_000_000, 7.0, "b"),
            (20_000_000, 2.0, "b"),
        ]),
        batch(&[
            (30_000_000, 9.0, "a"),
            (40_000_000, 12.0, "a"),
            (30_000_000, 5.0, "b"),
            (30_000_000, 6.0, "b"),
            (40_000_000, 8.0, "b"),
        ]),
    ];

    let filter = MetricFilter::Name("requests_total".into());
    let matchers = Matchers::empty();
    let mut folds = SeriesBuilder::<RateFold>::new(&matchers, &filter, 0, 45_000_000, usize::MAX);

    // Only a new series costs memory: the samples are folded, not kept.
    for (file, (added, bound)) in files
        .iter()
        .zip([(2 * RateFold::SERIES_COST, 30_000_000), (0, i64::MAX)])
    {
        folds.read_until(bound);
        assert_eq!(folds.push(file).unwrap(), added);
        assert_eq!(folds.seal(bound), Some(0));
    }

    let folds = folds.finish(None);
    let series = batches_to_series(&files, &matchers, &filter, 0, 45_000_000, usize::MAX).unwrap();
    let window = RangeWindow::new(45_000_000, Duration::from_secs(45));

    assert_eq!(folds.len(), 2);

    for func in FUNCS {
        let held = apply_rate_like(func, series.clone(), window);

        for ((labels, fold), (held_labels, held_value)) in folds.iter().zip(&held.items) {
            assert_eq!(labels, held_labels);
            assert_same(fold.value(func, window), Some(*held_value), func);
        }
    }
}

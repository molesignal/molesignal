// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Scans of files as the Parquet writer makes them, against counting the rows one by one.

use arrow::{
    array::{
        ArrayRef, Float64Array, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray,
    },
    datatypes::{DataType, Field, Schema, TimeUnit},
};
use kernel::time::TimestampMicros;
use object_store::{ObjectStoreExt, memory::InMemory, path::Path};
use parquet::{
    arrow::{ArrowWriter, arrow_reader::RowSelector},
    basic::Encoding,
    file::properties::WriterProperties,
};

use super::*;
use crate::infra::{query::parquet_table::parquet_metadata_cache, storage::arrow_schema::TS_COL};

#[derive(Debug, Clone)]
struct Row {
    time: i64,
    service: Option<String>,
    size: Option<i64>,
    message: Option<String>,
}

/// `count` rows, newest first: few services in runs and out of them, some values missing, and
/// messages too different from each other to stay in a dictionary.
fn rows(count: usize, nulls: bool) -> Vec<Row> {
    (0..count)
        .map(|row| {
            let missing = |every: usize| nulls && row % every == 3;

            Row {
                time: ((count - row) * 10) as i64,
                service: (!missing(11)).then(|| format!("svc-{}", (row / 700 + row % 3) % 5)),
                size: (!missing(7)).then(|| ((row * 37) % 1000) as i64 - 100),
                message: (!missing(5)).then(|| {
                    let mark = match row {
                        _ if row % 1000 == 0 => "Needle-rare",
                        _ if row % 10 == 0 => "needle-often",
                        _ => "need",
                    };
                    format!(
                        "row {row} {:0width$} {mark}",
                        row * 7919,
                        width = 20 + row % 30
                    )
                }),
            }
        })
        .collect()
}

struct Layout {
    group_rows: usize,
    page_rows: usize,
    dictionary_bytes: usize,
    /// Integers are stored as the differences between them.
    differences: bool,
}

/// The three ways files are laid out: pages of the default size, of a block, and one row group
/// after another whose messages leave the dictionary part way through a page.
const LAYOUTS: [Layout; 3] = [
    Layout {
        group_rows: 1_000_000,
        page_rows: 20_000,
        dictionary_bytes: 1 << 20,
        differences: false,
    },
    Layout {
        group_rows: 30_000,
        page_rows: 1_024,
        dictionary_bytes: 1 << 20,
        differences: true,
    },
    Layout {
        group_rows: 17_001,
        page_rows: 3_000,
        dictionary_bytes: 4 << 10,
        differences: true,
    },
];

/// The bytes of a file of `rows`.
fn encoded(rows: &[Row], layout: &Layout) -> Vec<u8> {
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            TS_COL,
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("service", DataType::Utf8, true),
        Field::new("size", DataType::Int64, true),
        Field::new("message", DataType::Utf8, true),
        Field::new("ratio", DataType::Float64, false),
    ]));

    let times = rows.iter().map(|row| row.time).collect::<Vec<_>>();

    let columns: Vec<ArrayRef> = vec![
        Arc::new(TimestampMicrosecondArray::from(times).with_timezone("UTC")),
        Arc::new(
            rows.iter()
                .map(|row| row.service.as_deref())
                .collect::<StringArray>(),
        ),
        Arc::new(rows.iter().map(|row| row.size).collect::<Int64Array>()),
        Arc::new(
            rows.iter()
                .map(|row| row.message.as_deref())
                .collect::<StringArray>(),
        ),
        Arc::new(Float64Array::from(vec![0.5; rows.len()])),
    ];

    let mut properties = WriterProperties::builder()
        .set_compression(crate::infra::storage::parquet::writer::compression())
        .set_max_row_group_row_count(Some(layout.group_rows))
        .set_data_page_row_count_limit(layout.page_rows)
        .set_write_batch_size(layout.page_rows.min(1024))
        .set_dictionary_page_size_limit(layout.dictionary_bytes);

    if layout.differences {
        for column in [TS_COL, "size"] {
            properties = properties
                .set_column_dictionary_enabled(column.into(), false)
                .set_column_encoding(column.into(), Encoding::DELTA_BINARY_PACKED);
        }
    }

    let mut bytes = Vec::new();
    let mut writer =
        ArrowWriter::try_new(&mut bytes, schema.clone(), Some(properties.build())).unwrap();
    writer
        .write(&RecordBatch::try_new(schema, columns).unwrap())
        .unwrap();
    writer.close().unwrap();

    bytes
}

async fn stored(rows: &[Row], layout: &Layout) -> (Arc<dyn ObjectStore>, ObjectMeta) {
    let bytes = encoded(rows, layout);
    let store = InMemory::new();
    let path = Path::from("scanned.parquet");
    store.put(&path, bytes.into()).await.unwrap();
    let object = store.head(&path).await.unwrap();

    (Arc::new(store), object)
}

fn window(start: i64, end: i64) -> TimeRange {
    TimeRange::new(TimestampMicros(start), TimestampMicros(end))
}

fn every(tally: Tally) -> Scan {
    Scan {
        window: window(i64::MIN, i64::MAX),
        equal: Vec::new(),
        contains: Vec::new(),
        integers: Vec::new(),
        tally,
    }
}

/// The scan's counts of `rows` as they come one by one.
fn one_by_one(rows: &[Row], scan: &Scan, selected: impl Fn(usize) -> bool) -> Counted {
    let mut counted = Counted::default();
    let mut scratch = Vec::new();

    let text = |row: &Row, column: &str| match column {
        "service" => row.service.clone(),
        "message" => row.message.clone(),
        _ => None,
    };

    for (index, row) in rows.iter().enumerate() {
        let passes = selected(index)
            && (scan.window.start.0..scan.window.end.0).contains(&row.time)
            && scan
                .equal
                .iter()
                .all(|(column, value)| text(row, column).as_ref() == Some(value))
            && scan.contains.iter().all(|(column, search)| {
                text(row, column).is_some_and(|text| search.holds(text.as_bytes(), &mut scratch))
            })
            && scan
                .integers
                .iter()
                .all(|(_, range)| row.size.is_some_and(|size| range.contains(&size)));

        if !passes {
            continue;
        }

        counted.rows += 1;

        match &scan.tally {
            Tally::Rows => {}
            Tally::Values(column) => match text(row, column) {
                Some(value) => *counted.values.entry(value).or_default() += 1,
                None => counted.nulls += 1,
            },
            Tally::Bars(bars, level) => {
                let bar = (row.time - bars.origin) / bars.width;
                let into = counted.bars.entry(bar).or_default();
                into.0 += 1;

                let error = level.as_ref().and_then(|level| text(row, level));
                into.1 += u64::from(error.is_some_and(|level| level.to_uppercase() == "ERROR"));
            }
        }
    }

    counted
}

fn search(text: &str, fold: bool) -> Arc<Search> {
    Arc::new(Search::new(&[text.to_owned()], fold).unwrap())
}

/// Conditions alone and together, over all of the time and over part of it.
fn scans(tally: &Tally, last: i64) -> Vec<Scan> {
    let service = ("service".to_owned(), "svc-2".to_owned());
    let contains = |text: &str, fold| ("message".to_owned(), search(text, fold));
    let size = |range| ("size".to_owned(), range);

    let mut scans = vec![every(tally.clone())];

    for (equal, contains, integers) in [
        (vec![service.clone()], vec![], vec![]),
        (vec![("service".into(), "svc-9".into())], vec![], vec![]),
        (vec![], vec![contains("needle-often", false)], vec![]),
        (vec![], vec![contains("needle-", true)], vec![]),
        (vec![], vec![contains("Needle-rare", false)], vec![]),
        (vec![], vec![contains("absent", false)], vec![]),
        (vec![], vec![], vec![size(100..=i64::MAX)]),
        (
            vec![service],
            vec![contains("needle", true), contains("99", false)],
            vec![size(-50..=700)],
        ),
        (vec![("gone".into(), "x".into())], vec![], vec![]),
    ] {
        scans.push(Scan {
            equal,
            contains,
            integers,
            ..every(tally.clone())
        });
    }

    let cut = scans.iter().map(|scan| Scan {
        window: window(last / 3 + 5, last / 2),
        ..scan.clone()
    });

    cut.chain(scans.clone()).collect()
}

#[tokio::test]
async fn scans_count_what_the_rows_say() {
    let cache = parquet_metadata_cache(16 << 20).unwrap();

    for nulls in [false, true] {
        let rows = rows(60_000, nulls);
        let last = rows[0].time;

        for (index, layout) in LAYOUTS.iter().enumerate() {
            let (store, object) = stored(&rows, layout).await;

            // Each layout is another file: the footers are cached by its key.
            let cache = match index {
                0 if !nulls => cache.clone(),
                _ => parquet_metadata_cache(16 << 20).unwrap(),
            };

            let bars = |origin, width| Bars { origin, width };

            for tally in [
                Tally::Rows,
                Tally::Values("service".into()),
                Tally::Values("gone".into()),
                Tally::Bars(bars(0, 60_000), None),
                Tally::Bars(bars(300_001, 777), Some("service".into())),
            ] {
                for scan in scans(&tally, last) {
                    let file = ScannedFile {
                        object: object.clone(),
                        inside: scan.window == window(i64::MIN, i64::MAX),
                        selection: None,
                    };

                    let (counted, taken) = count(store.clone(), &cache, vec![file], &scan, 3)
                        .await
                        .unwrap();

                    assert_eq!(taken, [true]);
                    assert_eq!(
                        counted,
                        one_by_one(&rows, &scan, |_| true),
                        "layout {index}, nulls {nulls}, {tally:?}, {:?} {:?} {:?}",
                        scan.window,
                        scan.equal,
                        scan.integers,
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn only_selected_rows_are_counted() {
    let rows = rows(60_000, true);
    let selected = |row: usize| (5_000..5_100).contains(&row) || (40_000..60_000).contains(&row);

    for layout in &LAYOUTS {
        let (store, object) = stored(&rows, layout).await;
        let cache = parquet_metadata_cache(16 << 20).unwrap();
        let scan = scans(&Tally::Values("service".into()), 1).remove(13);

        let file = ScannedFile {
            object,
            inside: true,
            selection: Some(RowSelection::from(vec![
                RowSelector::skip(5_000),
                RowSelector::select(100),
                RowSelector::skip(34_900),
                RowSelector::select(20_000),
            ])),
        };

        let (counted, _) = count(store, &cache, vec![file], &scan, 2).await.unwrap();

        assert!(counted.rows > 0);
        assert_eq!(counted, one_by_one(&rows, &scan, selected));
    }
}

#[tokio::test]
async fn a_file_with_a_column_of_another_kind_is_not_counted() {
    let (store, object) = stored(&rows(100, false), &LAYOUTS[0]).await;
    let cache = parquet_metadata_cache(16 << 20).unwrap();

    for (equal, tally) in [
        (vec![("ratio".to_owned(), "x".to_owned())], Tally::Rows),
        (Vec::new(), Tally::Values("size".into())),
    ] {
        let file = ScannedFile {
            object: object.clone(),
            inside: true,
            selection: None,
        };
        let scan = Scan {
            equal,
            ..every(tally)
        };

        let (counted, taken) = count(store.clone(), &cache, vec![file], &scan, 2)
            .await
            .unwrap();

        assert_eq!((counted, taken), (Counted::default(), vec![false]));
    }
}

#[tokio::test]
async fn the_first_rows_are_found_with_those_of_the_same_time() {
    for nulls in [false, true] {
        let mut newer = rows(60_000, nulls);

        // Several rows share a time, and the two files overlap.
        newer
            .iter_mut()
            .for_each(|row| row.time = row.time / 40 * 40);
        let older: Vec<Row> = newer
            .iter()
            .map(|row| Row {
                time: row.time - 300_000,
                ..row.clone()
            })
            .collect();

        for layout in &LAYOUTS {
            let cache = parquet_metadata_cache(16 << 20).unwrap();
            let store = InMemory::new();
            let mut files = Vec::new();

            for (name, rows) in [("newer", &newer), ("older", &older)] {
                let bytes = encoded(rows, layout);
                let path = Path::from(name);
                store.put(&path, bytes.into()).await.unwrap();
                files.push(store.head(&path).await.unwrap());
            }

            let store: Arc<dyn ObjectStore> = Arc::new(store);

            for scan in scans(&Tally::Rows, newer[0].time) {
                for newest in [true, false] {
                    let first = First { newest, rows: 100 };

                    let scanned = files
                        .iter()
                        .map(|object| ScannedFile {
                            object: object.clone(),
                            inside: scan.window == window(i64::MIN, i64::MAX),
                            selection: None,
                        })
                        .collect();

                    let found = first_rows(store.clone(), &cache, scanned, &scan, first, 3)
                        .await
                        .unwrap()
                        .unwrap();

                    assert_eq!(found, first_of(&[&newer, &older], &scan, first));
                }
            }
        }
    }
}

/// The places of the first rows of `files`, as they come one by one.
fn first_of(files: &[&Vec<Row>], scan: &Scan, first: First) -> Vec<Vec<u64>> {
    let mut passing: Vec<(i64, usize, u64)> = Vec::new();

    for (file, rows) in files.iter().enumerate() {
        for (place, row) in rows.iter().enumerate() {
            let one = std::slice::from_ref(row);

            if one_by_one(one, scan, |_| true).rows == 1 {
                let key = if first.newest { -row.time } else { row.time };
                passing.push((key, file, place as u64));
            }
        }
    }

    passing.sort_unstable();

    if let Some((last, ..)) = passing.get(first.rows - 1).copied() {
        passing.retain(|(key, ..)| *key <= last);
    }

    let mut places = vec![Vec::new(); files.len()];

    for (_, file, place) in passing {
        places[file].push(place);
    }

    places.iter_mut().for_each(|places| places.sort_unstable());
    places
}

#[test]
fn units_are_cut_only_where_pages_start() {
    let starts = || (0..10_000).step_by(700);

    assert_eq!(
        cut(0..10_000, 3_000, starts()),
        [0..3_500, 3_500..7_000, 7_000..10_000]
    );
    assert_eq!(cut(0..3_500, 3_000, starts()).len(), 1);
    assert_eq!(cut(0..0, 3_000, starts()), Vec::<Range<usize>>::new());
}

#[test]
fn only_neighbours_are_joined() {
    let run = |group, first, rows| Run { group, first, rows };
    let runs = vec![
        run(0, 0, 0..100),
        run(0, 0, 100..200),
        run(0, 0, 200..300),
        run(0, 0, 400..500),
        run(1, 500, 0..100),
        run(1, 500, 100..250),
    ];

    let joined: Vec<_> = joined(runs, 200)
        .into_iter()
        .map(|run| (run.group, run.first, run.rows))
        .collect();

    assert_eq!(
        joined,
        [
            (0, 0, 0..200),
            (0, 0, 200..300),
            (0, 0, 400..500),
            (1, 500, 0..100),
            (1, 500, 100..250),
        ]
    );
}

#[tokio::test]
async fn runs_that_cannot_pass_are_left_out() {
    let rows = rows(60_000, false);
    let (store, object) = stored(&rows, &LAYOUTS[1]).await;
    let cache = parquet_metadata_cache(16 << 20).unwrap();

    let file = |inside, selection| ScannedFile {
        object: object.clone(),
        inside,
        selection,
    };

    // Newest first: the window holds the rows from 10,000 to 11,000.
    let scan = Scan {
        window: window(490_010, 500_010),
        ..every(Tally::Rows)
    };
    let opened = open(store.clone(), &cache, vec![file(false, None)], &scan)
        .await
        .unwrap();
    let runs = opened[0].as_ref().unwrap().runs();

    assert_eq!(runs.len(), 1);
    assert!(runs[0].rows.contains(&10_000));

    let selection = RowSelection::from(vec![RowSelector::skip(59_000), RowSelector::select(10)]);
    let scan = every(Tally::Rows);
    let opened = open(
        store.clone(),
        &cache,
        vec![file(true, Some(selection))],
        &scan,
    )
    .await
    .unwrap();
    let runs = opened[0].as_ref().unwrap().runs();

    assert_eq!(runs.len(), 1);
    assert_eq!((runs[0].group, runs[0].first), (1, 30_000));
}

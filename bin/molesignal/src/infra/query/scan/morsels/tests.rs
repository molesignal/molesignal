// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use kernel::time::TimestampMicros;

use super::*;

/// The runs of rows `selection` selects, as `[start, end)` row numbers of the file.
fn runs(selection: &RowSelection) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut row = 0;

    for selector in selection.iter() {
        if !selector.skip {
            runs.push((row, row + selector.row_count));
        }

        row += selector.row_count;
    }

    runs
}

fn rows_covered(selection: &RowSelection) -> usize {
    selection.row_count() + selection.skipped_row_count()
}

/// Each morsel covers every row of the file, no row is selected by two morsels, and together they
/// select exactly the rows of `selection`.
fn assert_morsels_of(selection: &RowSelection, morsels: &[RowSelection]) {
    let total = rows_covered(selection);
    let mut union = RowSelection::from(vec![RowSelector::skip(total)]);

    for morsel in morsels {
        assert_eq!(rows_covered(morsel), total, "{morsel:?}");
        assert!(!union.intersection(morsel).selects_any(), "{morsels:?}");

        union = union.union(morsel);
    }

    assert_eq!(runs(&union), runs(selection));
}

#[test]
fn a_thread_gets_four_morsels_of_bounded_rows() {
    let most = MAX_MORSEL_ROWS;

    assert_eq!(morsel_rows(32 * MIN_MORSEL_ROWS, 8, most), MIN_MORSEL_ROWS);
    assert_eq!(
        morsel_rows(64 * MIN_MORSEL_ROWS, 8, most),
        2 * MIN_MORSEL_ROWS
    );
    assert_eq!(morsel_rows(1_000, 8, most), MIN_MORSEL_ROWS);
    assert_eq!(morsel_rows(usize::MAX / 2, 8, most), MAX_MORSEL_ROWS);
    assert_eq!(
        morsel_rows(usize::MAX / 2, 8, 2 * most),
        2 * MAX_MORSEL_ROWS
    );
    assert_eq!(morsel_rows(usize::MAX / 2, 8, 0), MIN_MORSEL_ROWS);
}

#[test]
fn a_query_without_a_set_width_reads_with_every_thread() {
    assert_eq!(width(3), 3);
    assert!(width(0) >= 1);
}

/// Files whose times overlap one of a run join it; a run ends where the next file starts after
/// every file of it.
#[test]
fn files_whose_times_overlap_are_one_run() {
    let spans = [
        (0, 10),
        (11, 20),
        (15, 30),
        (21, 25),
        (31, 40),
        (40, 50),
        (60, 70),
    ]
    .map(|(start, end)| TimeRange::new(TimestampMicros(start), TimestampMicros(end)));

    let runs = time_runs(spans);

    assert_eq!(runs, [0..1, 1..4, 4..6, 6..7]);
    assert_eq!(in_runs((0..4).collect(), &runs), [vec![0], vec![1, 2, 3]]);
    assert!(time_runs([]).is_empty());
}

#[test]
fn rows_are_cut_only_where_the_reader_allows() {
    let starts = || (0..10_000).step_by(700);

    assert_eq!(
        cut_at(0..10_000, 3_000, starts()),
        [0..3_500, 3_500..7_000, 7_000..10_000]
    );
    assert_eq!(cut_at(0..3_500, 3_000, starts()).len(), 1);
    assert_eq!(cut_at(0..0, 3_000, starts()), Vec::<Range<usize>>::new());
}

#[test]
fn the_next_morsel_goes_to_the_file_whose_morsels_are_largest() {
    assert_eq!(allocate(&[3_225_806, 72_645], 3), [2, 1]);
    assert_eq!(allocate(&[806_452], 3), [3]);
    assert_eq!(allocate(&[100_000, 100_000], 3), [2, 1]);
    assert_eq!(allocate(&[100_000, 300_000], 4), [1, 3]);
}

#[test]
fn a_morsel_keeps_the_fewest_rows_worth_opening_a_file_for() {
    assert_eq!(allocate(&[2 * MIN_MORSEL_ROWS - 1], 4), [1]);
    assert_eq!(allocate(&[2 * MIN_MORSEL_ROWS], 4), [2]);
    assert_eq!(allocate(&[0, 0], 3), [1, 1]);
}

#[test]
fn morsels_select_as_many_rows_each_and_start_on_blocks() {
    let groups = [4 * BLOCK_ROWS, 4 * BLOCK_ROWS, 1_000];
    let all = RowSelection::from(vec![RowSelector::select(groups.iter().sum())]);

    let morsels = cut_selection(&all, &groups, 3);

    assert_morsels_of(&all, &morsels);
    assert_eq!(
        morsels.iter().map(runs).collect::<Vec<_>>(),
        [
            vec![(0, 3 * BLOCK_ROWS)],
            vec![(3 * BLOCK_ROWS, 6 * BLOCK_ROWS)],
            vec![(6 * BLOCK_ROWS, 8 * BLOCK_ROWS + 1_000)],
        ]
    );
}

#[test]
fn morsels_share_out_the_selected_rows_not_the_file() {
    let groups = [8 * BLOCK_ROWS, 8 * BLOCK_ROWS];

    // 1,000 rows selected near the start, 6,000 in the second row group.
    let chosen = RowSelection::from(vec![
        RowSelector::skip(100),
        RowSelector::select(1_000),
        RowSelector::skip(9_000 - 1_100),
        RowSelector::select(6_000),
        RowSelector::skip(16 * BLOCK_ROWS - 15_000),
    ]);

    let morsels = cut_selection(&chosen, &groups, 2);

    assert_morsels_of(&chosen, &morsels);
    assert_eq!(
        morsels.iter().map(runs).collect::<Vec<_>>(),
        [vec![(100, 1_100), (9_000, 11_264)], vec![(11_264, 15_000)]]
    );
}

#[test]
fn a_selection_of_no_rows_stays_whole() {
    let groups = [4 * BLOCK_ROWS];
    let none = RowSelection::from(vec![RowSelector::skip(4 * BLOCK_ROWS)]);

    assert_eq!(
        cut_selection(&none, &groups, 3),
        std::slice::from_ref(&none)
    );
}

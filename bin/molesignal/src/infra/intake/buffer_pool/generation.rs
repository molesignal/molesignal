// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Buffer generation identity and immutable query/flush snapshots.

use std::sync::Arc;

use anyhow::{Result, anyhow};
use arrow::{
    array::{
        Array, ArrayRef, BooleanArray, RecordBatch, TimestampMicrosecondArray, new_null_array,
    },
    compute::filter_record_batch,
    datatypes::{DataType, Schema as ArrowSchema, TimeUnit},
};
use domain::storage::{
    FlushId, FlushProvenance, SequenceRange, WalSequence, WriterEpoch, WriterNodeId,
};
use kernel::time::TimeRange;

use super::{ColumnBuilder, RecordBuilder};
use crate::infra::storage::arrow_schema::{TS_COL, widen_column};

/// WAL sequence namespace carried by one buffer generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferWriter {
    pub writer_node_id: WriterNodeId,
    pub writer_epoch: WriterEpoch,
}

impl BufferWriter {
    pub fn new(writer_node_id: WriterNodeId, writer_epoch: WriterEpoch) -> Self {
        Self {
            writer_node_id,
            writer_epoch,
        }
    }
}

/// Immutable Arrow generation kept visible while it is being published.
///
/// `sequences` is a row-aligned sidecar rather than a user-visible Arrow column. A single WAL
/// record may contain several events, so adjacent rows can legitimately carry the same sequence.
#[derive(Clone)]
pub struct BufferedRecordBatch {
    pub batch: RecordBatch,
    pub writer: BufferWriter,
    sequences: Arc<[WalSequence]>,
    accounted_size_bytes: usize,
    approximate_size_bytes: usize,
    collected_bytes: Option<u64>,
    /// An earlier flush of it failed.
    failed: bool,
}

impl std::fmt::Debug for BufferedRecordBatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BufferedRecordBatch")
            .field("rows", &self.batch.num_rows())
            .field("writer", &self.writer)
            .field("sequence_range", &self.sequence_range())
            .field("accounted_size_bytes", &self.accounted_size_bytes)
            .finish()
    }
}

impl BufferedRecordBatch {
    pub(super) fn new(
        batch: RecordBatch,
        writer: BufferWriter,
        sequences: Vec<WalSequence>,
        accounted_size_bytes: usize,
        approximate_size_bytes: usize,
        collected_bytes: Option<u64>,
    ) -> Result<Self> {
        if batch.num_rows() == 0 {
            return Err(anyhow!("buffer generation must not be empty"));
        }

        if batch.num_rows() != sequences.len() {
            return Err(anyhow!(
                "buffer sequence sidecar has {} rows for {} Arrow rows",
                sequences.len(),
                batch.num_rows()
            ));
        }

        if sequences.windows(2).any(|pair| pair[0] > pair[1]) {
            return Err(anyhow!("buffer WAL sequences are not monotonic"));
        }

        Ok(Self {
            batch,
            writer,
            sequences: sequences.into(),
            accounted_size_bytes,
            approximate_size_bytes,
            collected_bytes,
            failed: false,
        })
    }

    pub fn sequence_range(&self) -> SequenceRange {
        SequenceRange::new(
            *self
                .sequences
                .first()
                .expect("non-empty generation has first sequence"),
            *self
                .sequences
                .last()
                .expect("non-empty generation has last sequence"),
        )
    }

    pub fn provenance(&self) -> FlushProvenance {
        let mut provenance = FlushProvenance::derive(
            self.writer.writer_node_id.clone(),
            self.writer.writer_epoch,
            self.sequence_range(),
        );

        provenance.collected_bytes = self.collected_bytes;
        provenance
    }

    pub fn flush_id(&self) -> FlushId {
        self.provenance().flush_id
    }

    pub fn accounted_size_bytes(&self) -> usize {
        self.accounted_size_bytes
    }

    pub fn approximate_size_bytes(&self) -> usize {
        self.approximate_size_bytes
    }

    pub(super) fn failed(&self) -> bool {
        self.failed
    }

    /// Apply the query snapshot's checkpoint and absolute time range without exposing WAL
    /// sequence as a table column.
    pub fn visible_after(
        &self,
        committed_sequence: WalSequence,
        time_range: TimeRange,
    ) -> Result<Option<RecordBatch>> {
        let timestamp_index = self
            .batch
            .schema()
            .index_of(TS_COL)
            .map_err(|_| anyhow!("buffer batch missing {TS_COL}"))?;

        let timestamp_column = self.batch.column(timestamp_index);

        let DataType::Timestamp(TimeUnit::Microsecond, _) = timestamp_column.data_type() else {
            return Err(anyhow!(
                "buffer {TS_COL} must be Timestamp(Microsecond), got {:?}",
                timestamp_column.data_type()
            ));
        };

        let timestamps = timestamp_column
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .ok_or_else(|| anyhow!("downcast buffer {TS_COL}"))?;

        let mut all_visible = true;
        let mut any_visible = false;

        let mask = self
            .sequences
            .iter()
            .enumerate()
            .map(|(row, sequence)| {
                let visible = !timestamps.is_null(row)
                    && *sequence > committed_sequence
                    && timestamps.value(row) >= time_range.start.0
                    && timestamps.value(row) < time_range.end.0;

                all_visible &= visible;
                any_visible |= visible;
                visible
            })
            .collect::<Vec<_>>();

        if !any_visible {
            return Ok(None);
        }

        if all_visible {
            return Ok(Some(self.batch.clone()));
        }

        filter_record_batch(&self.batch, &BooleanArray::from(mask))
            .map(Some)
            .map_err(|error| anyhow!("filter buffer query snapshot: {error}"))
    }
}

impl RecordBuilder {
    /// Unknown legacy batches keep the entire generation explicitly incomplete.
    pub fn add_collected_bytes(&mut self, bytes: Option<u64>) {
        self.collected_bytes = self
            .collected_bytes
            .zip(bytes)
            .map(|(total, bytes)| total.saturating_add(bytes));
    }

    /// Rotate the oldest retry generation, or the current active generation, into in-flight.
    /// The in-flight clone stays owned by the builder so query snapshots cannot observe a gap.
    pub fn begin_flush(&mut self) -> Result<Option<BufferedRecordBatch>> {
        if self.inflight.is_some() {
            return Err(anyhow!("buffer generation is already being flushed"));
        }

        let generation = match self.pending.pop_front() {
            Some(generation) => generation,
            None if self.row_count > 0 => self.finish_active()?,
            None => return Ok(None),
        };

        self.inflight = Some(generation.clone());
        Ok(Some(generation))
    }

    /// Catalog publication failed; keep the immutable generation for the next retry.
    pub fn fail_flush(&mut self, flush_id: &FlushId) -> Result<()> {
        let mut generation = self.take_inflight(flush_id)?;
        generation.failed = true;
        self.pending.push_front(generation);
        Ok(())
    }

    /// Catalog commit succeeded; retire the exact in-flight generation and return its memory
    /// reservation for process-wide accounting release.
    pub fn complete_flush(&mut self, flush_id: &FlushId) -> Result<usize> {
        Ok(self.take_inflight(flush_id)?.accounted_size_bytes())
    }

    /// Snapshot retry, in-flight, and active generations without mutating writer state.
    pub fn query_snapshot(&self) -> Result<Vec<BufferedRecordBatch>> {
        let mut batches = Vec::with_capacity(
            self.pending.len()
                + usize::from(self.inflight.is_some())
                + usize::from(self.row_count > 0),
        );

        batches.extend(self.pending.iter().cloned());
        batches.extend(self.inflight.iter().cloned());

        if self.row_count > 0 {
            batches.push(self.snapshot_active()?);
        }

        Ok(batches)
    }

    pub(super) fn finish_active(&mut self) -> Result<BufferedRecordBatch> {
        let arrays = self
            .column_order
            .iter()
            .map(|name| {
                self.columns
                    .get_mut(name)
                    .ok_or_else(|| anyhow!("column {name} missing on finish"))
                    .map(ColumnBuilder::finish)
            })
            .collect::<Result<Vec<_>>>()?;

        let batch = RecordBatch::try_new(Arc::new(ArrowSchema::new(self.fields.clone())), arrays)
            .map_err(|error| anyhow!("RecordBatch::try_new failed: {error}"))?;

        let writer = self
            .active_writer
            .take()
            .ok_or_else(|| anyhow!("active buffer rows have no WAL writer identity"))?;

        let sequences = std::mem::take(&mut self.active_sequences);
        let accounted_size_bytes = std::mem::take(&mut self.accounted_size_bytes);
        let approximate_size_bytes = std::mem::take(&mut self.approx_size_bytes);
        self.row_count = 0;
        self.active_started_at = None;

        BufferedRecordBatch::new(
            batch,
            writer,
            sequences,
            accounted_size_bytes,
            approximate_size_bytes,
            self.collected_bytes.replace(0),
        )
    }

    fn snapshot_active(&self) -> Result<BufferedRecordBatch> {
        let arrays = self
            .column_order
            .iter()
            .map(|name| {
                self.columns
                    .get(name)
                    .ok_or_else(|| anyhow!("column {name} missing on snapshot"))
                    .map(ColumnBuilder::finish_cloned)
            })
            .collect::<Result<Vec<_>>>()?;

        let batch = RecordBatch::try_new(Arc::new(ArrowSchema::new(self.fields.clone())), arrays)
            .map_err(|error| anyhow!("RecordBatch snapshot failed: {error}"))?;

        BufferedRecordBatch::new(
            batch,
            self.active_writer
                .clone()
                .ok_or_else(|| anyhow!("active buffer rows have no WAL writer identity"))?,
            self.active_sequences.clone(),
            self.accounted_size_bytes,
            self.approx_size_bytes,
            self.collected_bytes,
        )
    }

    fn take_inflight(&mut self, flush_id: &FlushId) -> Result<BufferedRecordBatch> {
        let generation = self
            .inflight
            .take()
            .ok_or_else(|| anyhow!("buffer has no in-flight generation"))?;

        if generation.flush_id() != *flush_id {
            self.inflight = Some(generation);

            return Err(anyhow!(
                "in-flight buffer generation does not match flush {flush_id}"
            ));
        }

        Ok(generation)
    }
}

/// 把暂存的历史 batch 转换为当前 schema：缺的列整列补 null，提升为 Float64 的整型列转成浮点。
pub(crate) fn align_to_schema(
    batch: RecordBatch,
    target: &Arc<ArrowSchema>,
) -> Result<RecordBatch> {
    if batch.schema() == *target {
        return Ok(batch);
    }

    let rows = batch.num_rows();
    let source = batch.schema();
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(target.fields().len());

    for field in target.fields() {
        match source.index_of(field.name()) {
            Ok(index) => columns.push(
                widen_column(field.name(), batch.column(index), field.data_type())
                    .map_err(|error| anyhow!("align pending batch to evolved schema: {error}"))?,
            ),
            Err(_) => columns.push(new_null_array(field.data_type(), rows)),
        }
    }

    RecordBatch::try_new(target.clone(), columns)
        .map_err(|error| anyhow!("align pending batch to evolved schema: {error}"))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use arrow::array::StringArray;
    use domain::stream::{
        FieldDef, FieldType, Schema, StreamDefinition, StreamIndexType, StreamType,
    };
    use kernel::{ids::Id, time::TimestampMicros};

    use super::*;
    use crate::infra::intake::{RotationReason, row_columns::timestamp_type};

    fn builder(limit: usize) -> RecordBuilder {
        RecordBuilder::new(&StreamDefinition {
            id: Id::new(),
            org_id: Id::from_string("org-a"),
            name: "app".into(),
            stream_type: StreamType::LOGS,
            schema: Schema {
                fields: vec![FieldDef {
                    name: "message".into(),
                    data_type: FieldType::Utf8,
                    nullable: true,
                    index_type: StreamIndexType::None,
                    encrypted: false,
                }],
            },
            retention: None,
            created_at: TimestampMicros(0),
            updated_at: TimestampMicros(0),
        })
        .with_generation_limit(limit)
    }

    fn push(builder: &mut RecordBuilder, sequence: u64) {
        let batch = RecordBatch::try_new(
            Arc::new(ArrowSchema::new(vec![
                arrow::datatypes::Field::new(TS_COL, timestamp_type(), false),
                arrow::datatypes::Field::new("message", DataType::Utf8, true),
            ])),
            vec![
                Arc::new(TimestampMicrosecondArray::from(vec![1]).with_timezone("UTC")),
                Arc::new(StringArray::from(vec!["x".repeat(100)])),
            ],
        )
        .unwrap();

        let writer = BufferWriter::new(WriterNodeId::new("node"), WriterEpoch(1));
        builder.add_accounted_bytes(100);
        builder
            .push_batch(&batch, &writer, WalSequence(sequence))
            .unwrap();
    }

    #[test]
    fn a_full_generation_is_sealed_while_an_earlier_one_is_flushed() {
        let mut builder = builder(150);
        push(&mut builder, 1);
        let first = builder.begin_flush().unwrap().unwrap();

        for sequence in 2..8 {
            push(&mut builder, sequence);
        }

        // Two rows reach the limit: 2–3 and 4–5 are sealed, 6–7 wait for the next write.
        assert_eq!(builder.waiting_generations(), 3);
        assert_eq!(builder.accounted_size_bytes(), 700);
        builder.complete_flush(&first.flush_id()).unwrap();

        assert_eq!(
            builder.rotation_due(usize::MAX, Duration::MAX, Instant::now()),
            Some(RotationReason::Size)
        );

        let mut ranges = Vec::new();

        while let Some(generation) = builder.begin_flush().unwrap() {
            let range = generation.sequence_range();
            ranges.push((range.start.0, range.end.0));
            builder.complete_flush(&generation.flush_id()).unwrap();
        }

        assert_eq!(ranges, vec![(2, 3), (4, 5), (6, 7)]);
    }

    #[test]
    fn batches_of_one_sequence_are_never_split_between_generations() {
        let mut builder = builder(150);

        for _ in 0..5 {
            push(&mut builder, 1);
        }

        assert_eq!(builder.waiting_generations(), 1);
        push(&mut builder, 2);
        assert_eq!(builder.waiting_generations(), 2);

        let first = builder.begin_flush().unwrap().unwrap();
        assert_eq!(first.batch.num_rows(), 5);
    }
}

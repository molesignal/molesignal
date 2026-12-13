// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The sink that writes kept traces into this deployment's own storage.
//!
//! Its worker retries a failed batch until it is written, so a write that fails halfway must
//! leave behind only what is still unwritten: the traces of every (org, stream) group written in
//! full leave the batch, and a group whose spans were written but whose summary rows were not
//! keeps just those rows, which go first on the next attempt.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use async_trait::async_trait;
use domain::{
    intake::{IntakeBatch, RawEvent},
    storage::{DatasetTypeId, type_id::builtin},
    stream::{MOLESIGNAL_SYSTEM_STREAM, StreamType},
};
use kernel::{ids::Id, time::TimestampMicros};
use parking_lot::Mutex;
use signals::{
    self_telemetry::with_suppression, tail_sampling::DecidedTrace, trace_normalization::SpanRow,
};

use super::{TraceSink, processing, summary};
use crate::app::intake::IntakeService;

/// Writes the traces that were kept into this deployment's own storage: tenants' always, the
/// process's own only with self telemetry on.
pub struct SelfIntakeTraceSink {
    intake: Arc<IntakeService>,
    system_org_id: Id,
    stores_own_traces: bool,
    /// Summary rows of groups whose spans are already written.
    unwritten_summaries: Mutex<Vec<Rows>>,
}

/// Rows bound for one stream.
struct Rows {
    org_id: String,
    stream: String,
    internal: bool,
    events: Vec<RawEvent>,
}

impl SelfIntakeTraceSink {
    pub fn new(intake: Arc<IntakeService>, system_org_id: Id, stores_own_traces: bool) -> Self {
        Self {
            intake,
            system_org_id,
            stores_own_traces,
            unwritten_summaries: Mutex::new(Vec::new()),
        }
    }

    /// The batch's traces by the stream they are written to: positions in the batch.
    fn groups(&self, traces: &[DecidedTrace]) -> BTreeMap<(String, String, bool), Vec<usize>> {
        let mut groups: BTreeMap<(String, String, bool), Vec<usize>> = BTreeMap::new();

        for (index, trace) in traces.iter().enumerate() {
            let key = match &trace.stream {
                Some(stream) => (trace.org_id.clone(), stream.clone(), false),
                None => (
                    self.system_org_id.0.clone(),
                    MOLESIGNAL_SYSTEM_STREAM.into(),
                    true,
                ),
            };

            groups.entry(key).or_default().push(index);
        }

        groups
    }

    /// Writes the spans of the traces at `indexes`, all bound for one stream, and returns their
    /// summary rows. A tenant's spans go the columnar path when their stream takes it; the rest
    /// become events, which meet the stream's real-time pipeline first.
    async fn write_group(
        &self,
        traces: &[DecidedTrace],
        (org_id, stream, internal): (&str, &str, bool),
        indexes: &[usize],
    ) -> Result<Vec<RawEvent>, String> {
        let rows: Vec<SpanRow<'_>> = indexes
            .iter()
            .flat_map(|&index| traces[index].spans.iter().map(SpanRow::new))
            .collect();

        // The rows of each trace, in batch order.
        let per_trace = || {
            let mut start = 0;

            indexes.iter().map(move |&index| {
                let trace = &traces[index];
                let end = start + trace.spans.len();
                let range = start..end;

                start = end;
                (trace, range)
            })
        };

        if !internal
            && let Some(result) = with_suppression(self.intake.intake_span_rows(
                &Id(org_id.to_owned()),
                stream,
                &rows,
            ))
            .await
            .map_err(|error| error.to_string())?
        {
            if result.rejected != 0 {
                return Err(format!("Trace storage rejected {} spans", result.rejected));
            }

            return Ok(per_trace()
                .filter(|(trace, _)| summary::summarized(trace))
                .filter_map(|(_, range)| {
                    summary::summary_event(&rows[range], SpanRow::to_raw_event)
                })
                .collect());
        }

        let mut spans = Vec::with_capacity(rows.len());
        let mut summaries = Vec::new();

        for (trace, range) in per_trace() {
            let events: Vec<RawEvent> = rows[range].iter().map(SpanRow::to_raw_event).collect();

            let events = if internal {
                events
            } else {
                processing::written_spans(&self.intake, org_id, stream, events).await?
            };

            if summary::summarized(trace) {
                summaries.extend(summary::summary_event(&events, RawEvent::clone));
            }

            spans.extend(events);
        }

        if !spans.is_empty() {
            self.write_spans(Rows {
                org_id: org_id.to_owned(),
                stream: stream.to_owned(),
                internal,
                events: spans,
            })
            .await?;
        }

        Ok(summaries)
    }

    /// Writes summary rows left over from an earlier attempt; what fails stays for the next one.
    async fn write_unwritten_summaries(&self) -> Result<(), String> {
        let pending = std::mem::take(&mut *self.unwritten_summaries.lock());
        let mut pending = pending.into_iter();

        while let Some(rows) = pending.next() {
            if let Err(error) = self.write_summaries(&rows).await {
                let mut unwritten = self.unwritten_summaries.lock();
                unwritten.push(rows);
                unwritten.extend(pending);
                return Err(error);
            }
        }

        Ok(())
    }

    async fn write_spans(&self, rows: Rows) -> Result<(), String> {
        let batch = IntakeBatch {
            batch_id: Id::new(),
            org_id: Id(rows.org_id),
            stream: rows.stream,
            stream_type: StreamType::TRACES,
            events: rows.events,
            received_at: TimestampMicros::now(),
        };

        let result = if rows.internal {
            with_suppression(self.intake.intake_self_telemetry(batch)).await
        } else {
            with_suppression(self.intake.intake(batch)).await
        }
        .map_err(|error| error.to_string())?;

        if result.rejected != 0 {
            return Err(format!("Trace storage rejected {} spans", result.rejected));
        }

        Ok(())
    }

    async fn write_summaries(&self, rows: &Rows) -> Result<(), String> {
        let batch = IntakeBatch {
            batch_id: Id::new(),
            org_id: Id(rows.org_id.clone()),
            stream: rows.stream.clone(),
            stream_type: StreamType::TRACES,
            events: rows.events.clone(),
            received_at: TimestampMicros::now(),
        };

        let dataset = DatasetTypeId::builtin(builtin::DATASET_TRACE_SUMMARY);

        let result = if rows.internal {
            with_suppression(self.intake.intake_self_telemetry_dataset(batch, dataset)).await
        } else {
            with_suppression(self.intake.intake_derived_dataset(batch, dataset)).await
        }
        .map_err(|error| error.to_string())?;

        if result.rejected != 0 {
            return Err(format!(
                "Trace summary storage rejected {} rows",
                result.rejected
            ));
        }

        Ok(())
    }
}

#[async_trait]
impl TraceSink for SelfIntakeTraceSink {
    fn name(&self) -> &'static str {
        "self_intake"
    }

    fn takes(&self, trace: &DecidedTrace) -> bool {
        self.stores_own_traces || trace.stream.is_some()
    }

    /// No: a write the WAL has queued is committed even when nobody waits for it any more.
    /// Every step of a write is bounded on its own (the WAL's object writes have their timeout
    /// and attempts), so waiting for the answer cannot hang.
    fn cancel_safe(&self) -> bool {
        false
    }

    async fn export(&self, traces: &mut Vec<DecidedTrace>) -> Result<(), String> {
        self.write_unwritten_summaries().await?;

        let mut written = HashSet::new();
        let mut failure = None;

        for ((org_id, stream, internal), indexes) in self.groups(traces) {
            let summaries = match self
                .write_group(traces, (&org_id, &stream, internal), &indexes)
                .await
            {
                Ok(summaries) => summaries,
                Err(error) => {
                    failure.get_or_insert(error);
                    continue;
                }
            };

            written.extend(indexes);

            if summaries.is_empty() {
                continue;
            }

            let summaries = Rows {
                org_id,
                stream,
                internal,
                events: summaries,
            };

            if let Err(error) = self.write_summaries(&summaries).await {
                self.unwritten_summaries.lock().push(summaries);
                failure.get_or_insert(error);
            }
        }

        let Some(error) = failure else {
            traces.clear();
            return Ok(());
        };

        let mut index = 0;

        traces.retain(|_| {
            let keep = !written.contains(&index);
            index += 1;
            keep
        });

        Err(error)
    }
}

// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The columnar path for the spans a tenant's traces keep.
//!
//! The row path turns each span into a JSON map (`CanonicalSpan::into_raw_event`), then checks
//! it against the schema, measures it and converts it field by field: a profile of the trace
//! benchmark put about a third of the node's CPU there. This path reads the same fields from the
//! span in place ([`SpanRow`]) and builds the buffer's columns from them in one pass (see
//! [`decode`]), applying the row path's rules.
//!
//! It takes a trace stream that exists and whose spans nothing changes or watches: no real-time
//! pipeline, no write-time masking, no encrypted field and no real-time alert rule. Anything else,
//! and a node that forwards its writes or is draining, keeps the row path.

mod decode;

use domain::{
    intake::{IntakeResult, SpanFields},
    stream::{
        FieldType, StreamDefinition, StreamType, is_reserved_system_stream, refuse_platform_stream,
        validate_stream_name,
    },
};
use kernel::{Result, ids::Id};
use signals::trace_normalization::SpanRow;

use super::ColumnarBatch;
use crate::app::intake::{IntakeService, apply_index_rules, schema::extend_schema};

impl IntakeService {
    /// Writes the spans of `rows` to `stream` of `org_id` by the columnar path; `None`, with nothing
    /// written, when the stream does not take it and the spans go the row path.
    #[tracing::instrument(
        name = "intake.batch",
        skip_all,
        fields(
            otel.kind = "internal",
            molesignal.intake.origin = "External",
            molesignal.intake.signal = "traces",
            molesignal.intake.path = "columnar",
            molesignal.intake.event_count = rows.len()
        )
    )]
    pub(crate) async fn intake_span_rows(
        &self,
        org_id: &Id,
        stream: &str,
        rows: &[SpanRow<'_>],
    ) -> Result<Option<IntakeResult>> {
        let Some(definition) = self.span_stream(org_id, stream).await? else {
            return Ok(None);
        };

        let Some(sink) = &self.columnar else {
            return Ok(None);
        };

        let decoded = decode::decode(rows, &definition.schema)?;

        // Schema evolution, as on the row path: widened Int64 fields become Float64, and new fields
        // get their indexes by the stream's rules.
        if !decoded.new_fields.is_empty() || !decoded.widened.is_empty() {
            let known = definition.schema.fields.len();
            let mut widened = definition.schema.clone();

            for field in &mut widened.fields {
                if decoded.widened.contains(&field.name) {
                    field.data_type = FieldType::Float64;
                }
            }

            let mut extended =
                extend_schema(&widened, decoded.new_fields.clone(), StreamType::TRACES);

            match self.streams.get_settings(&definition.id).await {
                Ok(settings) => apply_index_rules(&mut extended, known, &settings),
                Err(error) => tracing::warn!(
                    stream = %definition.name,
                    %error,
                    "stream settings unreadable; new fields keep the default indexes"
                ),
            }

            self.streams.update_schema(&definition.id, extended).await?;
        }

        // Service call edges from the kept spans, as the row path derives them.
        if !decoded.kept.is_empty()
            && let Some(observer) = &self.service_graph
        {
            let kept: Vec<&dyn SpanFields> = decoded
                .kept
                .iter()
                .map(|&index| &rows[index] as &dyn SpanFields)
                .collect();

            observer.observe_spans(org_id, &kept);
        }

        let mut result = if decoded.columns.num_rows() == 0 {
            IntakeResult {
                accepted: 0,
                rejected: 0,
                errors: Vec::new(),
            }
        } else {
            let dataset_type = self.sink.primary_dataset_type(StreamType::TRACES)?;

            sink.write_columns(
                dataset_type,
                ColumnarBatch {
                    org_id: definition.org_id.clone(),
                    stream: definition.name.clone(),
                    stream_type: StreamType::TRACES,
                    collected_bytes: Some(decoded.collected_bytes),
                    columns: decoded.columns,
                },
            )
            .await?
        };

        result.rejected += decoded.errors.len();
        result.errors.extend(decoded.errors);
        Ok(Some(result))
    }

    /// The stream, when its spans may take the columnar path (see the module docs).
    async fn span_stream(&self, org_id: &Id, stream: &str) -> Result<Option<StreamDefinition>> {
        let refused = is_reserved_system_stream(stream)
            || refuse_platform_stream(stream).is_err()
            || validate_stream_name(stream).is_err();

        let draining = self
            .drain
            .as_ref()
            .is_some_and(|drain| !drain.accepts_writes());

        if self.columnar.is_none() || self.forwarder.is_some() || refused || draining {
            return Ok(None);
        }

        if let Some(engine) = &self.realtime
            && engine
                .repository
                .for_source(org_id, StreamType::TRACES, stream)
                .await?
                .is_some()
        {
            return Ok(None);
        }

        if let Some(alerts) = &self.realtime_alerts
            && alerts
                .watched_fields(org_id, stream, StreamType::TRACES)
                .is_some()
        {
            return Ok(None);
        }

        if let Some(masking) = &self.masking
            && !masking.intake_masker(org_id).await?.is_empty()
        {
            return Ok(None);
        }

        let definition = match self.streams.get(org_id, stream, StreamType::TRACES).await {
            Ok(definition) => definition,
            Err(kernel::Error::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        };

        if definition.schema.fields.iter().any(|field| field.encrypted) {
            return Ok(None);
        }

        Ok(Some(definition))
    }
}

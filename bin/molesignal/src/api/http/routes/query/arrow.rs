// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `/query` answered as an Arrow IPC stream, for a caller whose `Accept` names
//! `application/vnd.apache.arrow.stream`: the web console. A SQL query of this cluster is written a
//! record batch at a time as the engine produces it; anything else answers from its rows. The
//! stream is described in [`arrow_ipc`].

use axum::{
    body::Body,
    http::{
        HeaderMap,
        header::{ACCEPT, CONTENT_TYPE},
    },
    response::Response,
};
use bytes::Bytes;
use domain::{iam::IamContext, query::QueryRequest};
use futures::{Stream, StreamExt, stream};
use kernel::Result;
use signals::trace_stream::segmented_result_stream;

use super::SlowQueryCapture;
use crate::{
    api::AppState,
    app::query::batches::QueryAnswer,
    infra::query::arrow_ipc::{self, Finished},
};

/// Whether the caller asked for the Arrow IPC stream.
pub(super) fn wanted(headers: &HeaderMap) -> bool {
    headers
        .get(ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains(arrow_ipc::CONTENT_TYPE))
}

/// Runs `req` and answers with its stream. A query that fails before its first batch answers
/// with its error; one that fails later cuts the stream short.
pub(super) async fn answer(
    state: &AppState,
    ctx: &IamContext,
    req: QueryRequest,
) -> Result<Response> {
    let slow = SlowQueryCapture::of(&req);

    let answer = state
        .query
        .run_batches(req, ctx.user_id.clone(), ctx.organization_role_key())
        .await?;

    match answer {
        QueryAnswer::Rows(out) => {
            slow.record(
                state,
                &ctx.org_id,
                out.duration,
                out.scanned_rows,
                out.rows.len() as u64,
            );

            let messages = arrow_ipc::encode(out)?;

            Ok(response(stream::iter(messages)))
        }
        QueryAnswer::Batches(answer) => {
            let state = state.clone();
            let org_id = ctx.org_id.clone();

            let messages = arrow_ipc::encode_batches(
                answer.query,
                answer.masks,
                answer.started,
                move |finished: Finished| {
                    slow.record(
                        &state,
                        &org_id,
                        finished.duration,
                        finished.scanned_rows,
                        finished.returned_rows,
                    );
                },
            )
            .await?;

            Ok(response(messages))
        }
    }
}

fn response(messages: impl Stream<Item = Result<Bytes>> + Send + 'static) -> Response {
    let messages = messages.map(|message| message.map_err(std::io::Error::other));
    let body = segmented_result_stream(messages, "query.http.arrow", "http");

    Response::builder()
        .status(200)
        .header(CONTENT_TYPE, arrow_ipc::CONTENT_TYPE)
        .body(Body::from_stream(body))
        .unwrap_or_else(|error| {
            tracing::error!(%error, "Arrow IPC response cannot be built");
            Response::new(Body::empty())
        })
}

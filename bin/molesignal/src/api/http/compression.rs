// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! gzip for what the HTTP server answers (`[http].gzip`): API responses and the embedded web UI.
//!
//! The encoding is negotiated by `Accept-Encoding`, and a compressed response carries
//! `Vary: Accept-Encoding`, so a cache never hands it to a client that did not ask for it. A
//! response that already has a `Content-Encoding` (a snappy Prometheus answer) or a
//! `Content-Range` is sent as it is.

use tower_http::compression::{
    CompressionLayer, DefaultPredicate, Predicate, predicate::NotForContentType,
};

/// The default predicate already leaves out bodies under 32 bytes, images, gRPC and event streams.
/// Besides those, nothing that is read as it arrives (NDJSON query results) is compressed, since
/// the encoder would hold rows back until it has a block to write; and nothing that is compressed
/// already (fonts, archives, media, opaque files), since a second pass only spends CPU.
pub(crate) fn layer() -> CompressionLayer<impl Predicate> {
    CompressionLayer::new().compress_when(
        DefaultPredicate::new()
            .and(NotForContentType::const_new("application/x-ndjson"))
            .and(NotForContentType::const_new("font/woff"))
            .and(NotForContentType::const_new("application/zip"))
            .and(NotForContentType::const_new("application/gzip"))
            .and(NotForContentType::const_new("application/octet-stream"))
            .and(NotForContentType::const_new("video/"))
            .and(NotForContentType::const_new("audio/")),
    )
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode, header},
        routing::get,
    };
    use tower::ServiceExt as _;

    use super::*;

    fn route(router: Router, path: &'static str, content_type: &'static str) -> Router {
        router.route(
            path,
            get(move || async move { ([(header::CONTENT_TYPE, content_type)], vec![b'7'; 8192]) }),
        )
    }

    async fn compressed(app: &Router, path: &str) -> bool {
        let request = Request::get(path)
            .header(header::ACCEPT_ENCODING, "gzip")
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK, "path: {path}");

        response.headers().contains_key(header::CONTENT_ENCODING)
    }

    #[tokio::test]
    async fn json_and_scripts_are_compressed_but_streams_and_compressed_formats_are_not() {
        let cases = [
            ("/json", "application/json", true),
            ("/script", "text/javascript; charset=utf-8", true),
            ("/csv", "text/csv", true),
            ("/ndjson", "application/x-ndjson", false),
            ("/events", "text/event-stream", false),
            ("/woff", "font/woff", false),
            ("/woff2", "font/woff2", false),
            ("/zip", "application/zip", false),
            ("/file", "application/octet-stream", false),
            ("/video", "video/mp4", false),
        ];
        let app = cases
            .iter()
            .fold(Router::new(), |router, (path, content_type, _)| {
                route(router, path, content_type)
            })
            .route(
                "/tiny",
                get(|| async { ([(header::CONTENT_TYPE, "application/json")], "{}") }),
            )
            .layer(layer());

        for (path, _, expected) in cases {
            assert_eq!(compressed(&app, path).await, expected, "path: {path}");
        }

        assert!(!compressed(&app, "/tiny").await);
    }

    #[tokio::test]
    async fn an_answer_already_encoded_is_left_alone() {
        let app = Router::new()
            .route(
                "/snappy",
                get(|| async {
                    (
                        [
                            (header::CONTENT_TYPE, "application/x-protobuf"),
                            (header::CONTENT_ENCODING, "snappy"),
                        ],
                        vec![7_u8; 8192],
                    )
                }),
            )
            .layer(layer());
        let request = Request::get("/snappy")
            .header(header::ACCEPT_ENCODING, "gzip")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.headers()[header::CONTENT_ENCODING], "snappy");
    }
}

//! 直链媒体预览：Range 透传与流式转发。

use std::sync::Arc;

use axum::{
    body::Body,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use tracing::warn;

use crate::{
    preview::{target::ResolvedTarget, Session},
    state::AppState,
};

/// 代理直链媒体的字节流。
pub async fn stream_direct(
    state: &Arc<AppState>,
    session: &Session,
    range: Option<&str>,
) -> Response {
    let target = session
        .target
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let Some(target) = target else {
        return (StatusCode::NOT_FOUND, "Preview target missing").into_response();
    };
    let client = match target.proxy.as_ref() {
        Some(proxy) => state.client_for_proxy(proxy),
        None => state.http.clone(),
    };
    stream_direct_with(&client, &target, range).await
}

async fn stream_direct_with(
    client: &reqwest::Client,
    target: &ResolvedTarget,
    range: Option<&str>,
) -> Response {
    let mut request = client.get(&target.url);
    for (name, value) in &target.headers {
        request = request.header(name.as_str(), value.as_str());
    }
    if let Some(range) = range {
        request = request.header("Range", range);
    }
    let upstream = match request.send().await {
        Ok(response) => response,
        Err(error) => {
            warn!(error = %error.without_url(), "预览直链上游连接失败");
            return (StatusCode::BAD_GATEWAY, "Upstream Error").into_response();
        }
    };
    let status = upstream.status();
    let Some(status) = StatusCode::from_u16(status.as_u16()).ok() else {
        return (StatusCode::BAD_GATEWAY, "Upstream Error").into_response();
    };
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        return forward_response(upstream, status);
    }
    if !status.is_success() {
        warn!(status = %status, "预览直链上游返回失败状态");
        return (StatusCode::BAD_GATEWAY, "Upstream Error").into_response();
    }
    forward_response(upstream, status)
}

fn forward_response(upstream: reqwest::Response, status: StatusCode) -> Response {
    let headers: Vec<(header::HeaderName, Vec<u8>)> = [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
    ]
    .iter()
    .filter_map(|name| {
        upstream
            .headers()
            .get(name.as_str())
            .map(|value| (name.clone(), value.as_bytes().to_vec()))
    })
    .collect();
    let mut builder = Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL.as_str(), "no-store");
    for (name, value) in headers {
        builder = builder.header(name.as_str(), value);
    }
    match builder.body(Body::from_stream(upstream.bytes_stream())) {
        Ok(response) => response,
        Err(_) => (StatusCode::BAD_GATEWAY, "Upstream Error").into_response(),
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        http::{header, HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        routing::get,
        Router,
    };

    use super::stream_direct_with;
    use crate::preview::target::ResolvedTarget;

    async fn clip(headers: HeaderMap) -> Response {
        if headers.get("x-token").and_then(|value| value.to_str().ok()) != Some("preview-token") {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let range = headers
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok());
        match range {
            None => (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "video/mp4"),
                    (header::ACCEPT_RANGES, "bytes"),
                    (header::CONTENT_LENGTH, "10"),
                ],
                b"0123456789".to_vec(),
            )
                .into_response(),
            Some("bytes=0-3") => (
                StatusCode::PARTIAL_CONTENT,
                [
                    (header::CONTENT_TYPE, "video/mp4"),
                    (header::ACCEPT_RANGES, "bytes"),
                    (header::CONTENT_RANGE, "bytes 0-3/10"),
                    (header::CONTENT_LENGTH, "4"),
                ],
                b"0123".to_vec(),
            )
                .into_response(),
            Some(_) => (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [
                    (header::CONTENT_RANGE, "bytes */10"),
                    (header::CONTENT_LENGTH, "0"),
                ],
                Vec::new(),
            )
                .into_response(),
        }
    }

    async fn fixture() -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route("/clip.mp4", get(clip))
            .route("/boom.mp4", get(|| async { StatusCode::NOT_FOUND }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("监听");
        let addr = listener.local_addr().expect("地址");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), handle)
    }

    fn target(base: &str, path: &str, token: &str) -> ResolvedTarget {
        ResolvedTarget {
            url: format!("{base}{path}"),
            headers: vec![("X-Token".to_string(), token.to_string())],
            proxy: None,
        }
    }

    async fn body_text(response: Response) -> (StatusCode, HeaderMap, String) {
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("正文");
        (
            status,
            headers,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }

    #[tokio::test]
    async fn forwards_headers_and_streams_full_body() {
        let (base, handle) = fixture().await;
        let client = reqwest::Client::new();
        let response =
            stream_direct_with(&client, &target(&base, "/clip.mp4", "preview-token"), None).await;
        let (status, headers, body) = body_text(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("video/mp4")
        );
        assert_eq!(
            headers
                .get(header::ACCEPT_RANGES)
                .and_then(|v| v.to_str().ok()),
            Some("bytes")
        );
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(body, "0123456789");
        handle.abort();
    }

    #[tokio::test]
    async fn forwards_range_and_keeps_206_headers() {
        let (base, handle) = fixture().await;
        let client = reqwest::Client::new();
        let response = stream_direct_with(
            &client,
            &target(&base, "/clip.mp4", "preview-token"),
            Some("bytes=0-3"),
        )
        .await;
        let (status, headers, body) = body_text(response).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            headers
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok()),
            Some("bytes 0-3/10")
        );
        assert_eq!(
            headers
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some("4")
        );
        assert_eq!(
            headers
                .get(header::ACCEPT_RANGES)
                .and_then(|v| v.to_str().ok()),
            Some("bytes")
        );
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("video/mp4")
        );
        assert_eq!(body, "0123");
        handle.abort();
    }

    #[tokio::test]
    async fn passes_through_unsatisfiable_range() {
        let (base, handle) = fixture().await;
        let client = reqwest::Client::new();
        let response = stream_direct_with(
            &client,
            &target(&base, "/clip.mp4", "preview-token"),
            Some("bytes=99-"),
        )
        .await;
        let (status, headers, _) = body_text(response).await;
        assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            headers
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok()),
            Some("bytes */10")
        );
        handle.abort();
    }

    #[tokio::test]
    async fn maps_upstream_failure_to_502() {
        let (base, handle) = fixture().await;
        let client = reqwest::Client::new();
        let response =
            stream_direct_with(&client, &target(&base, "/boom.mp4", "preview-token"), None).await;
        let (status, _, _) = body_text(response).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        handle.abort();
    }
}

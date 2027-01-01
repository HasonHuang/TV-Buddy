//! 临时预览会话与播放路由。

use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    dash_hls::{PreviewDashConfig, PreviewMasterError},
    http::ext::{base_url, PanelUser},
    preview::{
        hls::{self, HlsError, ManifestKind},
        native,
        target::{resolve_target, ResolveError, ResolvedTarget, SessionTarget},
        CreateError, Session, SessionKind, MAX_SESSIONS,
    },
    state::AppState,
};

const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(15);
const PREFLIGHT_LIMIT: usize = 4 * 1024 * 1024;
const FIRST_SEGMENT_WAIT: Duration = Duration::from_secs(10);
const SESSION_NOTE: &str = "临时预览，不修改配置";

#[derive(Debug, Deserialize)]
pub struct CreateRequest {
    target: SessionTarget,
}

fn preview_error(status: StatusCode, reason: &str, message: &str) -> Response {
    (
        status,
        Json(json!({
            "error": message,
            "reason": reason,
        })),
    )
        .into_response()
}

fn require_admin(user: &PanelUser) -> Result<(), Response> {
    if user.is_admin {
        Ok(())
    } else {
        Err(preview_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "需要管理员权限",
        ))
    }
}

fn valid_sid(sid: &str) -> bool {
    sid.len() == 32
        && sid
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn resolve_error(error: ResolveError) -> Response {
    let status = match &error {
        ResolveError::BadRequest(_, _) | ResolveError::Archived => StatusCode::BAD_REQUEST,
        ResolveError::NotFound(_) => StatusCode::NOT_FOUND,
    };
    preview_error(status, error.reason(), &error.message())
}

fn upstream_error() -> Response {
    preview_error(StatusCode::BAD_GATEWAY, "upstream_failed", "上游抓取失败")
}

fn preview_master_error(error: PreviewMasterError) -> Response {
    match error {
        PreviewMasterError::Encrypted => preview_error(
            StatusCode::BAD_REQUEST,
            "encrypted",
            "上游使用 DRM 加密，预览不支持解密",
        ),
        PreviewMasterError::Upstream(error) => {
            tracing::warn!(error = %error, "预览主清单失败");
            upstream_error()
        }
    }
}

/// 判定正文是否已足够确定为非清单内容。
fn clearly_direct(body: &[u8]) -> bool {
    // UTF-8 BOM 可能被网络分块拆开，等下一块再判断。
    let bom = [0xef, 0xbb, 0xbf];
    if body.len() < bom.len() && bom.starts_with(body) {
        return false;
    }
    let body = body.strip_prefix(&bom).unwrap_or(body);
    let mut rest = body;
    while let Some((first, tail)) = rest.split_first() {
        if first.is_ascii_whitespace() {
            rest = tail;
        } else {
            break;
        }
    }
    let Some(first) = rest.first() else {
        return false;
    };
    if *first == b'#' {
        let prefix = b"#EXTM3U";
        if rest.len() >= prefix.len() {
            return !rest.starts_with(prefix);
        }
        return !prefix.starts_with(rest);
    }
    if *first == b'<' {
        return false;
    }
    // FLV 魔数可能被网络分块拆开，等下一块再判断。
    if rest.len() < 3 && b"FLV".starts_with(rest) {
        return false;
    }
    true
}

async fn preflight(
    state: &Arc<AppState>,
    target: &ResolvedTarget,
) -> Result<ManifestKind, Response> {
    let client = match target.proxy.as_ref() {
        Some(proxy) => state.client_for_proxy(proxy),
        None => state.http.clone(),
    };
    let mut request = client.get(&target.url).timeout(PREFLIGHT_TIMEOUT);
    for (name, value) in &target.headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let mut response = match tokio::time::timeout(PREFLIGHT_TIMEOUT, request.send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            tracing::warn!(error = %error.without_url(), "预览预检连接失败");
            return Err(upstream_error());
        }
        Err(_) => {
            tracing::warn!("预览预检连接超时");
            return Err(upstream_error());
        }
    };
    if !response.status().is_success() {
        tracing::warn!(status = %response.status(), "预览预检上游状态异常");
        return Err(upstream_error());
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let mut body = Vec::new();
    while body.len() < PREFLIGHT_LIMIT {
        match tokio::time::timeout(PREFLIGHT_TIMEOUT, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                let remaining = PREFLIGHT_LIMIT - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                if hls::looks_like_flv(&body) || clearly_direct(&body) {
                    break;
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(error)) => {
                tracing::warn!(error = %error.without_url(), "预览预检读取失败");
                return Err(upstream_error());
            }
            Err(_) => {
                tracing::warn!("预览预检读取超时");
                return Err(upstream_error());
            }
        }
    }
    let kind = hls::classify_manifest_bytes(&body, content_type.as_deref());
    if matches!(kind, ManifestKind::Direct | ManifestKind::Flv) {
        let content_type = content_type.as_deref().unwrap_or("").to_ascii_lowercase();
        let text = String::from_utf8_lossy(&body);
        if crate::proxy::modes::looks_like_error_page(&content_type, &body)
            || crate::proxy::modes::looks_like_html(&text)
        {
            tracing::warn!("预览预检上游不是媒体流");
            return Err(upstream_error());
        }
    }
    Ok(kind)
}

/// `POST /api/panel/play/session`：创建临时预览会话。
pub async fn create_session(
    State(state): State<Arc<AppState>>,
    user: PanelUser,
    headers: HeaderMap,
    Json(request): Json<CreateRequest>,
) -> Response {
    if let Err(response) = require_admin(&user) {
        return response;
    }
    let target = match resolve_target(&state, &request.target).await {
        Ok(target) => target,
        Err(error) => return resolve_error(error),
    };
    let manifest = match preflight(&state, &target).await {
        Ok(kind) => kind,
        Err(response) => return response,
    };
    let (kind, protocol, suffix) = match manifest {
        ManifestKind::Hls => (SessionKind::Hls, "hls", ".m3u8"),
        ManifestKind::Dash => (SessionKind::Dash, "hls", ".m3u8"),
        ManifestKind::Flv => (SessionKind::Flv, "hls", ".m3u8"),
        ManifestKind::Direct => (SessionKind::Native, "native", "/direct"),
    };
    let self_base = base_url(&headers);
    let base = self_base.trim_end_matches('/').to_string();
    let hls_state = matches!(kind, SessionKind::Hls).then(hls::HlsState::default);
    let meta = match state
        .preview
        .create_with(kind, Some(target.clone()), hls_state, |id| {
            format!("{base}/api/preview/{id}{suffix}")
        }) {
        Ok(meta) => meta,
        Err(CreateError::Limit) => {
            return preview_error(
                StatusCode::TOO_MANY_REQUESTS,
                "limit",
                &format!("预览会话已达上限（{MAX_SESSIONS}）"),
            )
        }
    };
    if matches!(kind, SessionKind::Flv) {
        state.preview_flv.ensure(&meta.id, target.clone());
    }
    if matches!(kind, SessionKind::Dash) {
        let config = state.snapshot();
        let keep = config.cache.dash.playlist_min_secs.ceil().max(1.0) as u64;
        let dash_config = PreviewDashConfig {
            upstream: target.url.clone(),
            headers: target.headers.clone(),
            proxy: target.proxy.clone(),
            keep_seconds: keep,
            pool: 1,
        };
        if let Err(error) = state
            .dash_hls
            .preview_master(&state, &meta.id, dash_config, &self_base)
            .await
        {
            state.preview.remove(&meta.id);
            return preview_master_error(error);
        }
    }
    Json(json!({
        "id": meta.id,
        "play_url": meta.play_url,
        "protocol": protocol,
        "expires_at": meta.expires_at,
        "note": SESSION_NOTE,
    }))
    .into_response()
}

/// `DELETE /api/panel/play/session/:id`：删除临时预览会话。
pub async fn delete_session(
    State(state): State<Arc<AppState>>,
    user: PanelUser,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = require_admin(&user) {
        return response;
    }
    if state.preview.remove(&id) {
        state.preview_flv.remove(&id);
        state.dash_hls.preview_remove(&id);
        Json(json!({"ok": true})).into_response()
    } else {
        preview_error(StatusCode::NOT_FOUND, "not_found", "会话不存在")
    }
}

fn session_not_found() -> Response {
    preview_error(StatusCode::NOT_FOUND, "not_found", "会话不存在")
}

fn starting_response() -> Response {
    let mut response = preview_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "starting",
        "预览流准备中",
    );
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

fn manifest_response(body: String) -> Response {
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.apple.mpegurl"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn body_response(content_type: &'static str, body: Vec<u8>) -> Response {
    let mut response = Response::new(Body::from(body));
    if let Ok(value) = HeaderValue::from_str(content_type) {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn hls_error_response(error: HlsError) -> Response {
    if error.not_found {
        preview_error(StatusCode::NOT_FOUND, "not_found", "路径不存在")
    } else {
        preview_error(StatusCode::BAD_GATEWAY, "upstream_failed", "上游抓取失败")
    }
}

fn session_target(session: &Session) -> Option<ResolvedTarget> {
    session
        .target
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

async fn dash_master(
    state: &Arc<AppState>,
    session: &Session,
    self_base: &str,
) -> Result<String, Response> {
    let target = session_target(session).ok_or_else(session_not_found)?;
    let snapshot = state.snapshot();
    let keep = snapshot.cache.dash.playlist_min_secs.ceil().max(1.0) as u64;
    let config = PreviewDashConfig {
        upstream: target.url,
        headers: target.headers,
        proxy: target.proxy,
        keep_seconds: keep,
        pool: 1,
    };
    state
        .dash_hls
        .preview_master(state, &session.id, config, self_base)
        .await
        .map_err(preview_master_error)
}

/// `GET /api/preview/:file`：根清单（`{sid}.m3u8`）。
pub async fn play_root(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(file): Path<String>,
) -> Response {
    let Some(sid) = file.strip_suffix(".m3u8") else {
        return preview_error(StatusCode::NOT_FOUND, "not_found", "路径不存在");
    };
    if !valid_sid(sid) {
        return preview_error(StatusCode::NOT_FOUND, "not_found", "路径不存在");
    }
    let Some(session) = state.preview.get(sid) else {
        return session_not_found();
    };
    let self_base = base_url(&headers);
    match session.kind {
        SessionKind::Hls => match hls::fetch_root(&state, &session, &self_base).await {
            Ok(result) => body_response(result.content_type, result.body),
            Err(error) => hls_error_response(error),
        },
        SessionKind::Dash => match dash_master(&state, &session, &self_base).await {
            Ok(body) => manifest_response(body),
            Err(response) => response,
        },
        SessionKind::Flv => {
            let Some(target) = session_target(&session) else {
                return session_not_found();
            };
            let flv = state.preview_flv.ensure(&session.id, target);
            if !flv.wait_ready(FIRST_SEGMENT_WAIT).await {
                return starting_response();
            }
            match flv.playlist(&self_base) {
                Some(body) => manifest_response(body),
                None => starting_response(),
            }
        }
        SessionKind::Native => preview_error(StatusCode::NOT_FOUND, "not_found", "路径不存在"),
    }
}

fn range_header(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
}

/// `GET /api/preview/:sid/*rest`：预览子路径。
pub async fn play_rest(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((sid, rest)): Path<(String, String)>,
) -> Response {
    let rest = rest.trim_start_matches('/');
    if !valid_sid(&sid) {
        return session_not_found();
    }
    let Some(session) = state.preview.get(&sid) else {
        return session_not_found();
    };
    let self_base = base_url(&headers);
    match session.kind {
        SessionKind::Hls => {
            let Some(file) = rest.strip_prefix("item/") else {
                return preview_error(StatusCode::NOT_FOUND, "not_found", "路径不存在");
            };
            match hls::fetch_item(&state, &session, file, &self_base).await {
                Ok(result) => body_response(result.content_type, result.body),
                Err(error) => hls_error_response(error),
            }
        }
        SessionKind::Dash => {
            let rest = rest.strip_prefix("media/").unwrap_or(rest);
            match state
                .dash_hls
                .preview_serve(&state, &sid, rest, &self_base)
                .await
            {
                Some(response) => response,
                None => preview_error(StatusCode::NOT_FOUND, "not_found", "路径不存在"),
            }
        }
        SessionKind::Native => {
            if rest != "direct" {
                return preview_error(StatusCode::NOT_FOUND, "not_found", "路径不存在");
            }
            native::stream_direct(&session, range_header(&headers)).await
        }
        SessionKind::Flv => {
            let Some(name) = rest.strip_prefix("item/") else {
                return preview_error(StatusCode::NOT_FOUND, "not_found", "路径不存在");
            };
            let Some(flv) = state.preview_flv.get(&sid) else {
                return preview_error(StatusCode::NOT_FOUND, "not_found", "路径不存在");
            };
            match flv.segment(name) {
                Some(bytes) => body_response("video/mp2t", bytes),
                None => preview_error(StatusCode::NOT_FOUND, "not_found", "路径不存在"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::clearly_direct;

    #[test]
    fn waits_for_split_magic_prefixes() {
        assert!(!clearly_direct(&[]));
        assert!(!clearly_direct(&[0xef]));
        assert!(!clearly_direct(&[0xef, 0xbb]));
        assert!(!clearly_direct(b"F"));
        assert!(!clearly_direct(b"FL"));
        assert!(clearly_direct(b"FLV\x01"));
        assert!(clearly_direct(&[0xef, 0xbb, 0xbf, b'x']));
        assert!(!clearly_direct(b"\xef\xbb\xbf#EXTM3U\n"));
        assert!(!clearly_direct(b"#"));
        assert!(clearly_direct(b"# not a playlist"));
    }
}

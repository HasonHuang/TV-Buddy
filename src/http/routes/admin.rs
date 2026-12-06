//! 运维接口：缓存状态与清空、运行指标、运行日志（M4）。
//!
//! 契约见 [`docs/design/03-http-contract.md`](../../../docs/design/03-http-contract.md) §6.4。
//! 响应形状为本实现自定（目标未逐字段采证）。

use std::sync::Arc;

use axum::{extract::State, Json};
use serde_json::{json, Value};

use crate::{
    cache_gc::dir_usage,
    http::{error::ApiError, ext::PanelAuth},
    state::AppState,
};

/// 清空缓存时清理的目录（`dash/` 保留，S-CACHE-06）。
const FLUSH_DIRS: [&str; 4] = ["m3u8", "seg_url", "seg_bytes", "sub_url"];

/// `GET /panel/api/cache/stats`。
///
/// 字段面按目标 v0.8.2 实测（F-021 §6）。附加字段 `entries`、`recommend`
/// 供本实现的面板使用。
pub async fn cache_stats(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
) -> Json<Value> {
    let mut entries = serde_json::Map::new();
    let mut disk_bytes = 0u64;
    let mut counts: std::collections::HashMap<&str, u64> = std::collections::HashMap::new();
    for name in [
        "m3u8",
        "seg_url",
        "seg_bytes",
        "sub_url",
        "dash",
        "timeshift",
        "dash_timeshift",
        "recordings",
        "livestream",
    ] {
        let (files, size) = dir_usage(&state.cache_dir.join(name));
        counts.insert(name, files);
        disk_bytes += size;
        if matches!(name, "m3u8" | "seg_url" | "seg_bytes" | "sub_url" | "dash") {
            entries.insert(name.to_string(), json!(files));
        }
    }
    let dir_bytes = |name: &str| dir_usage(&state.cache_dir.join(name)).1;
    let config = state.snapshot();
    let segment_body_bytes = dir_bytes("seg_bytes");
    let segment_index_bytes = dir_bytes("seg_url");
    Json(json!({
        // 目标字段
        "disk_bytes": disk_bytes,
        "m3u8_entries": counts.get("m3u8").copied().unwrap_or(0),
        "segment_entries": counts.get("seg_bytes").copied().unwrap_or(0),
        "segment_url_entries": counts.get("seg_url").copied().unwrap_or(0),
        "segment_body_bytes": segment_body_bytes,
        "segment_index_bytes": segment_index_bytes,
        "segment_cache_bytes": segment_body_bytes.saturating_add(segment_index_bytes),
        "sub_url_entries": counts.get("sub_url").copied().unwrap_or(0),
        "dash_disk_bytes": dir_bytes("dash"),
        "timeshift_disk_bytes": dir_bytes("timeshift") + dir_bytes("dash_timeshift"),
        "recording_disk_bytes": dir_bytes("recordings"),
        "livestream_disk_bytes": dir_bytes("livestream"),
        // 本实现附加字段
        "disk_path": state.cache_dir.display().to_string(),
        "cdn_enabled": config.cdn.enabled,
        "entries": Value::Object(entries),
        "bytes": disk_bytes,
        "playlist_cache_entries": state.playlist_cache_entries(),
        // 推荐 TTL / 磁盘上限（被动实测，见 `docs/design/06-low-spec-optimization.md` §3）。
        "recommend": crate::cache_gc::recommendation(&state),
    }))
}

/// `POST /panel/api/cache/flush`。
pub async fn cache_flush(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, ApiError> {
    let mut removed = 0;
    for name in FLUSH_DIRS {
        removed += dir_usage(&state.cache_dir.join(name)).0;
        let dir = state.cache_dir.join(name);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(ApiError::internal(format!(
                    "清理 {} 失败: {err}",
                    dir.display()
                )))
            }
        }
        if let Err(err) = std::fs::create_dir_all(&dir) {
            return Err(ApiError::internal(format!(
                "重建 {} 失败: {err}",
                dir.display()
            )));
        }
    }
    // 同步丢弃内存索引与清单缓存，避免清空后仍命中旧数据。
    state.segments.clear();
    state.playlists.clear();
    state.sources.clear();
    state.preview_snapshots.clear();
    tracing::info!(removed, "缓存已清空");
    Ok(Json(json!({ "ok": true, "removed": removed })))
}

/// `GET /panel/api/stats`。
pub async fn stats(PanelAuth(_): PanelAuth, State(state): State<Arc<AppState>>) -> Json<Value> {
    let snapshot = state.stats.snapshot();
    let config = state.snapshot();
    // 频道排行：只列窗口内有人观看的频道，按人数降序。
    let per_channel = state
        .metrics
        .online_by_channel(config.stats.online_window_secs);
    let channels: Vec<Value> = per_channel
        .iter()
        .map(|(key, online)| {
            let (gid, cid) = key.split_once('/').unwrap_or((key.as_str(), ""));
            let name = config
                .group(gid)
                .and_then(|group| group.channels.iter().find(|item| item.id == cid))
                .map(|item| item.name.clone())
                .unwrap_or_default();
            json!({
                "gid": gid,
                "cid": cid,
                "name": name,
                "online": online,
                "requests": state.stats.channel_requests(key),
            })
        })
        .collect();
    let active_channels = channels.len();
    // 配置删除分组后，统计表可能还有旧键。响应只保留当前配置里的分组。
    let configured: std::collections::HashSet<&str> = config
        .groups
        .iter()
        .map(|group| group.id.as_str())
        .collect();
    let groups: Vec<Value> = snapshot
        .groups
        .iter()
        .filter(|(id, _)| configured.contains(id.as_str()))
        .map(|(id, requests)| json!({ "id": id, "requests": requests }))
        .collect();
    Json(json!({
        "version": state.version(),
        "uptime_secs": state.uptime_secs(),
        "requests": snapshot.requests,
        "playlists": snapshot.playlists,
        "segments": snapshot.segments,
        "segment_hits": snapshot.segment_hits,
        "upstream_failures": snapshot.upstream_failures,
        "online_window_secs": config.stats.online_window_secs,
        "online_viewers": state.metrics.online(config.stats.online_window_secs),
        "active_channels": active_channels,
        "channels": channels,
        "groups": groups,
    }))
}

/// `GET /panel/api/metrics/history?range=5m`——趋势图历史。
///
/// 窗口：`5m`、`10m`、`1h`、`24h`、`7d`。未知或缺失按 `5m` 处理。
/// 聚合在阻塞线程池执行，避免 7 天范围的查询占住 tokio worker。
pub async fn metrics_history(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let range = query
        .get("range")
        .and_then(|value| crate::metrics_store::Range::parse(value))
        .unwrap_or(crate::metrics_store::Range::M5);
    let store = state.history.clone();
    let points = tokio::task::spawn_blocking(move || store.history(range))
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .map_err(|error| ApiError::internal(error.to_string()))?;
    Ok(Json(json!({ "range": range.key(), "points": points })))
}

/// `GET /panel/api/logs?limit=n`。
pub async fn logs(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(200)
        .min(500);
    let lines = state.logs.tail(limit);
    Json(json!({
        "total": state.logs.len(),
        "lines": lines,
    }))
}

/// 统计中间件：记总请求数，并按首个路径段记分组。
///
/// 只登记配置中存在的分组。未知路径只增加总数，不写分组表。
/// 这样扫描器无法用随机地址撑大内存。
pub async fn count_request(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = request.uri().path();
    let gid = group_of(path).unwrap_or_default();
    if gid.is_empty() {
        state.stats.record_request("");
    } else {
        // 快照只在有首段路径时读取。未知分组只增加总数。
        let config = state.snapshot();
        match config.group(&gid) {
            Some(_) => {
                state.stats.record_request(&gid);
                if let Some(key) = channel_of(path, &gid) {
                    // 配置里的频道键做 O(1) 判定；已登记的键继续累加。
                    // 未知 cid 不写统计表，也不扫描频道列表。
                    if state.channel_configured(&key) || state.stats.channel_tracked(&key) {
                        state.stats.record_channel(&key);
                    }
                }
            }
            None => state.stats.record_request(""),
        }
    }
    let response = next.run(request).await;
    count_out(state, response)
}

/// 把响应体包一层，边发边累加出网字节。
///
/// 目标 `traffic_out_bytes` 随响应增长（F-021 §6）。不缓冲正文。
fn count_out(state: Arc<AppState>, response: axum::response::Response) -> axum::response::Response {
    use axum::body::Body;
    use http_body_util::BodyExt;
    let (parts, body) = response.into_parts();
    let metrics = state.metrics.clone();
    let counted = body.map_frame(move |frame| {
        if let Some(data) = frame.data_ref() {
            metrics.add_out(data.len() as u64);
        }
        frame
    });
    axum::response::Response::from_parts(parts, Body::new(counted))
}

/// 把播放路径还原为计数用的 `{gid}/{cid}/...` 形状。
///
/// `/media` 与 `/api/play` 去掉前缀。`/api/play/token/...` 是令牌入口，
/// 与旧 `/l/...` 一样不归组。其他路径只去掉前导 `/`。
fn stats_rest(path: &str) -> Option<&str> {
    if let Some(rest) = path.strip_prefix("/media/") {
        return Some(rest);
    }
    if let Some(rest) = path.strip_prefix("/api/play/") {
        return (!rest.starts_with("token/")).then_some(rest);
    }
    let rest = path.trim_start_matches('/');
    (!rest.is_empty()).then_some(rest)
}

/// 从路径取分组 id。面板、静态资源与公开文件不算。
fn group_of(path: &str) -> Option<String> {
    let first = stats_rest(path)?.split('/').next()?;
    if first.is_empty() || first.contains('.') {
        return None;
    }
    if matches!(
        first,
        "panel"
            | "__assets"
            | "epg"
            | "logo"
            | "unban"
            | "api"
            | "health"
            | "static"
            | "page"
            | "sub"
    ) {
        return None;
    }
    Some(first.to_string())
}

/// 取路径前两段组成频道键 `gid/cid`。非频道路径返回 `None`。
fn channel_of(path: &str, gid: &str) -> Option<String> {
    let mut parts = stats_rest(path)?.splitn(3, '/');
    parts.next()?;
    let cid = parts.next()?;
    if cid.is_empty() || cid.contains('.') {
        return None;
    }
    Some(format!("{gid}/{cid}"))
}

#[cfg(test)]
mod tests {
    use super::{channel_of, group_of};

    #[test]
    fn stats_parse_new_playback_paths() {
        assert_eq!(group_of("/media/g1/c1/seg.png").as_deref(), Some("g1"));
        assert_eq!(
            channel_of("/media/g1/c1/seg.png", "g1").as_deref(),
            Some("g1/c1")
        );
        assert_eq!(
            group_of("/api/play/g1/c1/index.m3u8").as_deref(),
            Some("g1")
        );
        assert_eq!(
            channel_of("/api/play/g1/c1/index.m3u8", "g1").as_deref(),
            Some("g1/c1")
        );
        assert_eq!(group_of("/api/play/g1/c1.m3u8").as_deref(), Some("g1"));
        assert_eq!(channel_of("/api/play/g1/c1.m3u8", "g1"), None);
        assert_eq!(group_of("/api/play/token/tk/g1/c1/index.m3u8"), None);
    }

    #[test]
    fn stats_skip_reserved_prefixes() {
        for path in [
            "/sub/t/playlist.m3u",
            "/api/sub/t/playlist.m3u",
            "/static/panel/x.js",
            "/page/panel",
            "/api/panel/config",
            "/api/health",
            "/api/unban",
            "/",
        ] {
            assert_eq!(group_of(path), None, "{path}");
        }
    }

    #[test]
    fn stats_keep_legacy_paths() {
        assert_eq!(group_of("/g1/c1/seg.png").as_deref(), Some("g1"));
        assert_eq!(channel_of("/g1/c1/seg.png", "g1").as_deref(), Some("g1/c1"));
    }
}

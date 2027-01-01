//! 播放链路：入口清单 → 媒体清单 → 伪装切片（M2）与直连模式（M3）。
//!
//! 契约见 [`docs/design/03-http-contract.md`](../../../docs/design/03-http-contract.md) §4。

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Body,
    extract::{ConnectInfo, Path, Query, RawQuery, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use url::Url;

use crate::{
    auth::{Decision, Verdict},
    config::{
        model::{Channel, Group},
        Config,
    },
    http::ext::client_ip_with_peer,
    paths, proxy,
    state::AppState,
};

/// proxy 模式 MPD 缓存头（目标实测 1 秒）。
const MPD_CACHE: &str = "public, max-age=1, s-maxage=1";
/// MPD 正文类型（目标带 UTF-8 字符集）。
const MPD_CONTENT_TYPE: &str = "application/dash+xml; charset=utf-8";
/// Rewrite 模式缓存头。
const REWRITE_CACHE: &str = "no-cache, must-revalidate";
/// 主清单入口缓存头：变体清单每次都要重取（S-PROXY-08）。
const MASTER_CACHE: &str = "no-cache, no-store";
/// 清单缺 `#EXT-X-TARGETDURATION` 时的缓存窗口（秒）。
const DEFAULT_TARGET_DURATION: u64 = 6;
/// 切片 TTL（秒）：手动值优先；`0` 时用实测推荐值，无实测用 600 秒回退。
pub(crate) fn segment_ttl_secs(state: &AppState) -> u64 {
    let config = state.snapshot();
    if config.cache.ttl.segment_secs != 0 {
        config.cache.ttl.segment_secs
    } else {
        state
            .estimate
            .ttl_secs()
            .unwrap_or(crate::cache_estimate::FALLBACK_TTL_SECS)
    }
}

/// 切片缓存头；`[cache.ttl].segment_secs` 控制时长。
///
/// `[cdn].enabled` 只控制响应头范围，不再控制 TTL 取值：
/// `cache.ttl.segment_secs = 0` 时使用实测推荐值，无实测用 600 秒回退。
/// CDN 开启且命中路径可共享时转 `public`（`docs/design/06-low-spec-optimization.md` §6）。
fn segment_cache_control(state: &AppState, first: bool) -> String {
    let config = state.snapshot();
    let secs = segment_ttl_secs(state);
    let scope = if !config.cdn.enabled {
        if first {
            "public"
        } else {
            "private"
        }
    } else if first || config.cdn.shared_cache_hits {
        "public"
    } else {
        "private"
    };
    format!("{scope}, max-age={secs}")
}

/// `GET /api/play/{gid}/{cid}.m3u8` 与 `/api/play/{gid}/{cid}.mpd`。
pub async fn entry(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((gid, file)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let config = state.snapshot();
    let Some((cid, ext)) = split_entry(&file) else {
        return placeholder(&config);
    };
    if let Some(response) = rate_limit(&state, &config, &headers, Some(peer)) {
        return response;
    }
    if let Some(response) = session_limit(&state, &config, &headers, Some(peer), &cid) {
        return response;
    }
    play_entry(&state, &gid, &cid, &ext, &query, &headers, None, false).await
}

/// `GET /api/play/token/:token/:gid/:file`：订阅条目的路径令牌入口。
pub async fn token_entry(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((token, gid, file)): Path<(String, String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let config = state.snapshot();
    let Some((cid, ext)) = split_entry(&file) else {
        return placeholder(&config);
    };
    if let Some(response) = rate_limit(&state, &config, &headers, Some(peer)) {
        return response;
    }
    if let Some(response) = session_limit(&state, &config, &headers, Some(peer), &cid) {
        return response;
    }
    play_entry(
        &state,
        &gid,
        &cid,
        &ext,
        &query,
        &headers,
        Some(&token),
        false,
    )
    .await
}

/// `GET /api/play/token/:token/:gid/:cid/index.m3u8`：入口别名。
pub async fn token_alias(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((token, gid, cid, rest)): Path<(String, String, String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let config = state.snapshot();
    if rest.trim_start_matches('/') != "index.m3u8" {
        return placeholder(&config);
    }
    if let Some(response) = rate_limit(&state, &config, &headers, Some(peer)) {
        return response;
    }
    if let Some(response) = session_limit(&state, &config, &headers, Some(peer), &cid) {
        return response;
    }
    play_entry(
        &state,
        &gid,
        &cid,
        "m3u8",
        &query,
        &headers,
        Some(&token),
        false,
    )
    .await
}

/// 入口逻辑的实体：`/api/play/{gid}/{cid}.m3u8` 与子路径别名
/// `/api/play/{gid}/{cid}/index.m3u8` 共用。
///
/// 目标是「别名与入口同义」（2026-10-25 实测：`redirect` / `rewrite` 两组的两条路径
/// 给出完全相同的 `302` 目标或清单正文），所以不能再按模式分裂实现。
// 处理器签名由路由参数决定，拆分只增加无价值包装。
#[allow(clippy::too_many_arguments)]
async fn play_entry(
    state: &Arc<AppState>,
    gid: &str,
    cid: &str,
    ext: &str,
    query: &HashMap<String, String>,
    headers: &HeaderMap,
    token: Option<&str>,
    authorized: bool,
) -> Response {
    let config = state.snapshot();
    let self_base = self_base(&config, headers);
    let Some(group) = config.group(gid) else {
        return unknown_endpoint(state, &config, query, token, authorized);
    };
    // 归档组停播（F-009）。
    if group.access == "archived" {
        return placeholder(&config);
    }
    let Some(channel) = group.channels.iter().find(|channel| channel.id == cid) else {
        return unknown_endpoint(state, &config, query, token, authorized);
    };
    if !token_ok(state, &config, group, channel, query, token, authorized) {
        return redirect_asset(&config, &config.auth.token_failure_url);
    }
    // 在线观众：目标是「窗口内带播放 Token 的不同客户端 IP 数」（2026-10-26 实测：
    // 同 IP 重复播放不增；换 `X-Forwarded-For` 增 1；Token 关闭时恒 0）。
    if config.auth.token_enabled
        && (token.is_some_and(|value| !value.is_empty())
            || query.get("token").is_some_and(|value| !value.is_empty()))
    {
        state.metrics.viewer(
            &crate::http::ext::client_ip_with_peer(headers, None),
            &format!("{gid}/{cid}"),
        );
    }
    // 上游解析脚本：每次播放前算地址（S-RES-01）。
    let resolved = match crate::resolver::resolve(state, gid, cid, channel).await {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(gid = %gid, cid = %cid, "解析脚本失败: {error:#}");
            return redirect_asset(&config, &config.server.error_url);
        }
    };
    let base = resolved.unwrap_or_else(|| channel.url.clone());
    // 回看：只把 `playseek` 原样追加到上游（S-EP-04），其余回看参数丢弃。
    let mut upstream = with_playseek(&base, query);
    // 本地回看：点亮 `livestream` 的频道优先读缓冲；未命中落回实时（S-TS-01）。
    // DASH 频道走 `dash-timeshift` 路由，不走这里（目标实测：两条路径互不替代）。
    if channel.livestream {
        if let Some((start, end)) =
            crate::timeshift::range(query, config.server.timezone_offset_hours as i64)
        {
            if let Some(body) = state.timeshift.playlist(state, gid, cid, start, end) {
                return crate::timeshift::vad_response(body);
            }
            upstream = base.clone();
        }
    }
    // Passthrough 原样下发上游地址（S-MODE-11）。
    let mode = group.effective_mode(channel);
    if mode == "passthrough" {
        return redirect(&upstream);
    }

    // 切片路径签名前缀。关闭签名时为空串。
    let slice = crate::sign::prefix(&config, gid, cid);
    match mode {
        // 302 直连上游；缓存解析出的地址（S-MODE-08/13）。
        "redirect" => redirect_entry(state, &config, group, cid, &upstream).await,
        // 清单绝对化，客户端直连上游切片（S-MODE-09/14）。
        "rewrite" => rewrite_entry(state, &config, group, cid, &upstream).await,
        // 连续流转封装：纯 Rust 切片；未产出前 503（S-MODE-16/18）。
        "remux" => {
            let session = state.remux.ensure(state, gid, cid, &upstream);
            match session.playlist(&slice) {
                Some(body) => remux_playlist(body),
                None => warming_up(),
            }
        }
        // 就绪门：30 秒内拿到上游主清单，否则 503（S-MODE-15）。
        "dash" => dash_entry(state, group, gid, cid, &upstream, &self_base).await,
        // 代理：上游是主清单则自造单变体主清单；上游是媒体清单则直接改写。
        _ => proxy_entry(state, &config, gid, cid, &upstream, &self_base, ext, &slice).await,
    }
}

/// 回看参数：只保留 `playseek`，按上游已有查询串拼接（S-EP-04）。
fn with_playseek(url: &str, query: &HashMap<String, String>) -> String {
    let Some(value) = query
        .get("playseek")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    else {
        return url.to_string();
    };
    let encoded: String = url::form_urlencoded::byte_serialize(value.as_bytes()).collect();
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}playseek={encoded}")
}

/// 缓存键里的地址标签：同一频道不同回看区间不互相覆盖。
fn url_tag(url: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(url.as_bytes())[..4])
}

/// Redirect 模式：302 到上游；`解析最佳画质` 时先取主清单挑最高码率。
async fn redirect_entry(
    state: &Arc<AppState>,
    config: &Config,
    group: &Group,
    cid: &str,
    channel_url: &str,
) -> Response {
    let ttl = proxy::modes::effective_redirect_ttl(group.redirect_ttl);
    let key = format!("redirect:{}:{cid}:{}", group.id, url_tag(channel_url));
    if let Some(url) = state.modes.get(&key, ttl) {
        return redirect_asset(config, &url);
    }
    let resolved = if proxy::modes::wants_best_quality(&group.redirect_mode) {
        match fetch_playlist_with_url(state, channel_url, &group.id, cid).await {
            Ok((text, final_url)) => {
                if !proxy::modes::looks_like_hls(&text) && !proxy::modes::looks_like_mpd(&text) {
                    tracing::warn!(url = %channel_url, "上游不是有效清单");
                    state.stats.record_upstream_failure();
                    return redirect_asset(config, &config.server.error_url);
                }
                proxy::modes::best_variant(&text, &final_url).unwrap_or(final_url)
            }
            // 失败不缓存（S-MODE-08）。
            Err(err) => {
                tracing::warn!(url = %channel_url, error = %err, "解析上游主清单失败");
                return redirect_asset(config, &config.server.error_url);
            }
        }
    } else {
        channel_url.to_string()
    };
    state.modes.put(&key, resolved.clone());
    redirect_asset(config, &resolved)
}

/// Rewrite 模式：取一次清单，把相对地址改绝对，切片客户端直连（S-MODE-09）。
async fn rewrite_entry(
    state: &Arc<AppState>,
    config: &Config,
    group: &Group,
    cid: &str,
    channel_url: &str,
) -> Response {
    let key = format!("rw:{}:{cid}:{}", group.id, url_tag(channel_url));
    if let Some(body) = state.playlists.get(&key) {
        return rewrite_response(body);
    }
    let (upstream, final_url) =
        match fetch_playlist_with_url(state, channel_url, &group.id, cid).await {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!(url = %channel_url, error = %err, "抓取上游清单失败");
                return redirect_asset(config, &config.server.error_url);
            }
        };
    if !proxy::modes::looks_like_hls(&upstream) && !proxy::modes::looks_like_mpd(&upstream) {
        tracing::warn!(url = %channel_url, "上游不是有效清单");
        state.stats.record_upstream_failure();
        return redirect_asset(config, &config.server.error_url);
    }
    let rendered = proxy::rewrite_media(&upstream, &final_url, &group.id, cid, &[], false, "", "");
    state.playlists.put(&key, rendered.body.clone());
    rewrite_response(rendered.body)
}

/// DASH 模式：MPD→HLS。30 秒就绪门与看门狗沿用目标行为（S-MODE-15/17）。
async fn dash_entry(
    state: &Arc<AppState>,
    group: &Group,
    gid: &str,
    cid: &str,
    channel_url: &str,
    self_base: &str,
) -> Response {
    let key = format!("dash:{}:{cid}", group.id);
    let dash = state.snapshot().cache.dash.clone();
    let watchdog_max = dash.watchdog_rebuild_max.max(1);
    let watchdog_cooldown = std::time::Duration::from_secs(dash.watchdog_cooldown_secs);
    if state.watchdog.is_cooling(&key) {
        return not_ready();
    }
    match state
        .dash_hls
        .master(state, gid, cid, channel_url, self_base)
        .await
    {
        Ok(body) => {
            state.watchdog.record_success(&key);
            let mut response = Response::new(Body::from(body));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/vnd.apple.mpegurl"),
            );
            insert_header(&mut response, header::CACHE_CONTROL, MASTER_CACHE);
            response
        }
        Err(error) => {
            tracing::warn!(url = %channel_url, error = %error, "DASH 主清单失败");
            state.stats.record_upstream_failure();
            if state
                .watchdog
                .record_failure_with(&key, watchdog_max, watchdog_cooldown)
            {
                tracing::warn!(
                    group = %group.id,
                    %cid,
                    max_failures = watchdog_max,
                    cooldown_secs = watchdog_cooldown.as_secs(),
                    "DASH 连续失败，进入冷却"
                );
            }
            if error.starts_with("MPD 解析失败") {
                (StatusCode::BAD_GATEWAY, "Upstream Error").into_response()
            } else {
                not_ready()
            }
        }
    }
}

/// Rewrite 响应：`text/plain` + `no-cache, must-revalidate`（S-MODE-09）。
fn rewrite_response(body: String) -> Response {
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    insert_header(&mut response, header::CACHE_CONTROL, REWRITE_CACHE);
    response
}

/// DASH 未就绪响应（S-MODE-15）。
fn not_ready() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "timeout waiting for master playlist",
    )
        .into_response()
}

/// Remux 清单响应：`text/plain`，禁止缓存。
fn remux_playlist(body: String) -> Response {
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    insert_header(
        &mut response,
        header::CACHE_CONTROL,
        "no-cache, must-revalidate",
    );
    response
}

/// Remux 预热响应（S-MODE-16）。
fn warming_up() -> Response {
    let mut response = (StatusCode::SERVICE_UNAVAILABLE, "remux warming up").into_response();
    insert_header(&mut response, header::RETRY_AFTER, "2");
    insert_header(&mut response, header::CACHE_CONTROL, "no-store");
    response
}

/// `GET /api/play/{gid}/{cid}/*path`：只提供清单。
pub async fn play_wildcard(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((gid, cid, rest)): Path<(String, String, String)>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let rest = rest.trim_start_matches('/').to_string();
    let config = state.snapshot();
    if let Some(response) = session_limit(&state, &config, &headers, Some(peer), &cid) {
        return response;
    }
    serve_rest(
        &state,
        &config,
        &headers,
        &gid,
        &cid,
        &rest,
        raw_query.as_deref(),
        None,
        false,
        Placement::Play,
    )
    .await
}

/// `GET /media/{gid}/{cid}/*path`：只提供媒体数据。
pub async fn media_wildcard(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((gid, cid, rest)): Path<(String, String, String)>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let rest = rest.trim_start_matches('/').to_string();
    let config = state.snapshot();
    if let Some(response) = session_limit(&state, &config, &headers, Some(peer), &cid) {
        return response;
    }
    serve_rest(
        &state,
        &config,
        &headers,
        &gid,
        &cid,
        &rest,
        raw_query.as_deref(),
        None,
        false,
        Placement::Media,
    )
    .await
}

/// `GET /api/play/{gid}/{cid}/l/{exp}/{sig}/*path`：签名清单。
pub async fn signed_play(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((gid, cid, exp, sig, rest)): Path<(String, String, String, String, String)>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let config = state.snapshot();
    if !crate::sign::verify(&config, &gid, &cid, &exp, &sig) {
        return redirect_asset(&config, &config.auth.token_failure_url);
    }
    if let Some(response) = session_limit(&state, &config, &headers, Some(peer), &cid) {
        return response;
    }
    let rest = rest.trim_start_matches('/').to_string();
    serve_rest(
        &state,
        &config,
        &headers,
        &gid,
        &cid,
        &rest,
        raw_query.as_deref(),
        None,
        true,
        Placement::Play,
    )
    .await
}

/// `GET /media/{gid}/{cid}/l/{exp}/{sig}/*path`：签名媒体数据。
pub async fn signed_media(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((gid, cid, exp, sig, rest)): Path<(String, String, String, String, String)>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let config = state.snapshot();
    if !crate::sign::verify(&config, &gid, &cid, &exp, &sig) {
        return redirect_asset(&config, &config.auth.token_failure_url);
    }
    if let Some(response) = session_limit(&state, &config, &headers, Some(peer), &cid) {
        return response;
    }
    let rest = rest.trim_start_matches('/').to_string();
    serve_rest(
        &state,
        &config,
        &headers,
        &gid,
        &cid,
        &rest,
        raw_query.as_deref(),
        None,
        true,
        Placement::Media,
    )
    .await
}

/// 路径面：`/api/play` 只给清单，`/media` 只给媒体数据。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Placement {
    Play,
    Media,
}

/// 路径面是否允许这个子路径。
fn placement_allows(placement: Placement, rest: &str) -> bool {
    match placement {
        Placement::Play => paths::is_manifest_rest(rest),
        Placement::Media => !paths::is_manifest_rest(rest),
    }
}

/// 通配子路径的实际分发。
///
/// `token` 是路径里的访问令牌；`authorized` 表示已通过签名校验。
#[allow(clippy::too_many_arguments)]
async fn serve_rest(
    state: &Arc<AppState>,
    config: &Config,
    headers: &HeaderMap,
    gid: &str,
    cid: &str,
    rest: &str,
    raw_query: Option<&str>,
    token: Option<&str>,
    authorized: bool,
    placement: Placement,
) -> Response {
    if !placement_allows(placement, rest) {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    // 签名开启后，本地切片一律要求带签名。入口别名 `index.m3u8` 除外：
    // 它自己会做令牌校验。
    let group = config.group(gid);
    let channel = group.and_then(|group| group.channels.iter().find(|channel| channel.id == cid));
    let mode = match (group, channel) {
        (Some(group), Some(channel)) => Some(group.effective_mode(channel)),
        _ => None,
    };
    // 归档组整组停播，包括清单、切片、时移与 DASH 子路径。
    if group.is_some_and(|group| group.access == "archived") {
        return placeholder(config);
    }
    if crate::sign::enabled(config) && !authorized && rest != "index.m3u8" {
        // 本地处理器不看模式：频道级覆盖成 redirect/rewrite/passthrough 后，
        // 已存在的回看或 remux 会话仍能返回本地字节。门禁必须按处理器判断。
        let local_mode = matches!(mode, Some("proxy" | "remux" | "dash"));
        let local_buffer = (rest.starts_with("timeshift/")
            && state.timeshift.has_session(gid, cid))
            || state.remux.handles(gid, cid, rest);
        if local_mode || local_buffer {
            return redirect_asset(config, &config.auth.token_failure_url);
        }
    }
    // 只统计配置里存在的频道：未知路径不能撑大活动表。
    if channel.is_some() {
        state.segments.note_channel(gid, cid);
    }
    if let Some(name) = rest.strip_prefix("timeshift/") {
        return state
            .timeshift
            .serve(gid, cid, name)
            .unwrap_or_else(|| (StatusCode::NOT_FOUND, "Segment not found").into_response());
    }
    // DASH 时移：`dash-timeshift/{track}/{playlist,playlist.txt,playlist.m3u8,分片}`。
    // 目标实测（2026-10-26）：该前缀一律由时移处理器答复。未知分组、非 `dash`
    // 组、未点亮 `dash_timeshift` 都返回 `404` 文本，不落回 302 分流。
    if let Some(name) = rest.strip_prefix("dash-timeshift/") {
        let query: HashMap<String, String> = raw_query
            .map(|raw| {
                url::form_urlencoded::parse(raw.as_bytes())
                    .into_owned()
                    .collect()
            })
            .unwrap_or_default();
        return state
            .dash_timeshift
            .handle(state, gid, cid, name, &query)
            .await;
    }
    if let Some(response) = state.remux.serve(gid, cid, rest) {
        return response;
    }
    if mode == Some("dash") {
        if let Some(response) = state
            .dash_hls
            .serve(state, gid, cid, rest, &self_base(config, headers))
            .await
        {
            return response;
        }
    }
    if let Some(path) = rest.strip_prefix("mpd/") {
        return mpd_segment(state, gid, cid, path, raw_query).await;
    }
    match rest {
        // 变体媒体清单：只有上游是主清单时存在（S-PROXY-07）。
        "video/index.txt" => variant_playlist(state, gid, cid, &self_base(config, headers)).await,
        // 同义别名：与入口一致（目标实测：`redirect` / `rewrite` 两条路径结果一致）。
        "index.m3u8" => {
            let query: HashMap<String, String> = raw_query
                .map(|raw| {
                    url::form_urlencoded::parse(raw.as_bytes())
                        .into_owned()
                        .collect()
                })
                .unwrap_or_default();
            play_entry(state, gid, cid, "m3u8", &query, headers, token, authorized).await
        }
        // 非 `proxy` 模式没有伪装切片面：目标实测（2026-10-25）`remux`/`rewrite`/
        // `passthrough`/`redirect` 下的任意子路径（含 `video/index.txt`、合法 remux 名、
        // 伪装切片形状）一律 `302 not_found_url`。只有 `proxy` 模式的切片分支才用
        // `error_url`，两者不能混。
        _ if mode != Some("proxy") => placeholder(config),
        _ => segment(state, gid, cid, rest).await,
    }
}

/// 代理模式入口。
///
/// - 上游是主清单 → 自造单变体主清单（S-PROXY-06）。
/// - 上游是媒体清单 → 直接改写为伪装切片地址（S-PROXY-01）。
// 处理器签名由路由参数决定，拆分只增加无价值包装。
#[allow(clippy::too_many_arguments)]
async fn proxy_entry(
    state: &Arc<AppState>,
    config: &Config,
    gid: &str,
    cid: &str,
    channel_url: &str,
    self_base: &str,
    ext: &str,
    slice: &str,
) -> Response {
    // 相对地址（`<BaseURL>`、变体与切片路径）以重定向后的最终地址为准。
    let (upstream, channel_url) = match upstream_playlist(state, channel_url, gid, cid).await {
        Ok(pair) => pair,
        Err(err) => {
            tracing::warn!(url = %channel_url, error = %err, "抓取上游清单失败");
            state.stats.record_upstream_failure();
            return redirect_asset(config, &config.server.error_url);
        }
    };
    if proxy::modes::looks_like_mpd(&upstream) {
        let keep = config
            .group(gid)
            .map(|group| group.mpd_keep_seconds)
            .unwrap_or(0);
        return proxy_mpd(&upstream, gid, cid, &channel_url, self_base, keep, slice);
    }
    if !proxy::modes::looks_like_hls(&upstream) {
        tracing::warn!(%gid, %cid, "上游不是有效 HLS 清单");
        state.stats.record_upstream_failure();
        return redirect_asset(config, &config.server.error_url);
    }
    if proxy::media::is_master(&upstream) {
        return master_entry(&upstream, &channel_url, gid, cid, self_base, ext, slice);
    }
    media_entry(
        state,
        config,
        gid,
        cid,
        &channel_url,
        &upstream,
        self_base,
        slice,
    )
}

/// 频道在某个切片空间下的播放基址：`{self_base}/api/play/{gid}/{cid}[/{slice}]`。
fn play_base(self_base: &str, gid: &str, cid: &str, slice: &str) -> String {
    let suffix = if slice.is_empty() {
        String::new()
    } else {
        format!("/{slice}")
    };
    format!(
        "{}{}",
        self_base.trim_end_matches('/'),
        paths::play(&format!("/{gid}/{cid}{suffix}"))
    )
}

/// 自造主清单：保留最佳变体的属性，只指向本服务的变体媒体清单。
fn master_entry(
    upstream: &str,
    channel_url: &str,
    gid: &str,
    cid: &str,
    self_base: &str,
    ext: &str,
    slice: &str,
) -> Response {
    let attrs = proxy::media::best_variant(upstream, channel_url)
        .map(|(attrs, _)| proxy::media::normalize_variant_attrs(&attrs))
        .unwrap_or_else(|| "BANDWIDTH=1000000".to_string());
    let body = format!(
        "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-STREAM-INF:{attrs}\n{}/video/index.txt\n",
        play_base(self_base, gid, cid, slice)
    );
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(match ext {
            "mpd" => "application/dash+xml",
            _ => "application/vnd.apple.mpegurl",
        }),
    );
    insert_header(&mut response, header::CACHE_CONTROL, MASTER_CACHE);
    response
}

/// 改写媒体清单并登记切片。
// 处理器签名由路由参数决定，拆分只增加无价值包装。
#[allow(clippy::too_many_arguments)]
fn media_entry(
    state: &Arc<AppState>,
    config: &Config,
    gid: &str,
    cid: &str,
    channel_url: &str,
    upstream: &str,
    self_base: &str,
    slice: &str,
) -> Response {
    state.segments.note_channel(gid, cid);
    let disguise = config.cache.disguise.enabled && config.cache.disguise.playlist;
    let rendered = proxy::rewrite_media(
        upstream,
        channel_url,
        gid,
        cid,
        &config.cache.disguise.formats,
        disguise,
        self_base,
        slice,
    );
    state.segments.register(gid, cid, &rendered.segments);
    // 磁盘索引也要有界：不加限制时单频道 JSON 会随清单刷新无限增长。
    let index_max = match config.cache.segments.per_channel_max {
        0 => proxy::DEFAULT_INDEX_MAX,
        value => value as usize,
    };
    proxy::save_index(&state.cache_dir, gid, cid, &rendered.segments, index_max);
    // 被动实测：从清单取窗口参数（T/N/W），供推荐 TTL 使用。
    state.estimate.observe_playlist(gid, upstream);
    spawn_prefetch(
        state.clone(),
        config.prefetch_for(gid, cid),
        gid.to_string(),
        cid.to_string(),
        rendered.segments.clone(),
    );
    state.stats.record_playlist();
    media_response(rendered.body, upstream)
}

/// 按 `[cache.prefetch]` 预取媒体清单切片；失败只记日志。
fn spawn_prefetch(
    state: Arc<AppState>,
    config: crate::config::model::CachePrefetchCfg,
    gid: String,
    cid: String,
    mut entries: Vec<(String, String, String)>,
) {
    if !config.enabled || entries.is_empty() {
        return;
    }
    let skip_tail = config.skip_tail as usize;
    if skip_tail > 0 && entries.len() > skip_tail {
        entries.truncate(entries.len() - skip_tail);
    }
    if config.prefetch_limit > 0 {
        entries.truncate(config.prefetch_limit as usize);
    }
    if entries.is_empty() {
        return;
    }
    let timeout = std::time::Duration::from_secs(config.timeout.clamp(1, 120));
    let concurrency = config.concurrency.clamp(1, 32) as usize;
    tokio::spawn(async move {
        let semaphore = Arc::new(tokio::sync::Semaphore::new(concurrency));
        let mut tasks = tokio::task::JoinSet::new();
        for (suffix, url, _ext) in entries {
            let path = proxy::segment_path(&state.cache_dir, &gid, &cid, &suffix);
            if path.is_file() {
                continue;
            }
            let Ok(permit) = semaphore.clone().acquire_owned().await else {
                break;
            };
            let state = state.clone();
            let gid = gid.clone();
            let cid = cid.clone();
            tasks.spawn(async move {
                let _permit = permit;
                let Ok(result) =
                    tokio::time::timeout(timeout, fetch_bytes(&state, &url, &gid, &cid)).await
                else {
                    return;
                };
                let Ok(bytes) = result else {
                    return;
                };
                if let Some(parent) = path.parent() {
                    let _ = tokio::fs::create_dir_all(parent).await;
                }
                let _ = tokio::fs::write(path, bytes).await;
            });
        }
        while tasks.join_next().await.is_some() {}
    });
}

/// 媒体清单响应：VOD 取上游 `#EXT-X-TARGETDURATION`，直播禁止缓存（S-PROXY-03）。
fn media_response(body: String, upstream: &str) -> Response {
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    insert_header(
        &mut response,
        header::CACHE_CONTROL,
        &media_cache_control(upstream),
    );
    response
}

/// v0.8.2 实测：VOD 清单 `public, max-age=<TARGETDURATION>`；直播清单 `no-cache, no-store`。
fn media_cache_control(upstream: &str) -> String {
    let vod = upstream.contains("#EXT-X-PLAYLIST-TYPE:VOD") || upstream.contains("#EXT-X-ENDLIST");
    if vod {
        let seconds = proxy::media::target_duration(upstream).unwrap_or(DEFAULT_TARGET_DURATION);
        format!("public, max-age={seconds}, s-maxage={seconds}")
    } else {
        "no-cache, no-store".to_string()
    }
}

/// 变体媒体清单：抓最佳变体的清单再改写。
/// 变体媒体清单（`.../video/index.txt`）。
///
/// 只有 `proxy` 模式会自造主清单、才有这条路径；其它模式与未知频道一律
/// `302 not_found_url`（目标实测 2026-10-25：`rewrite`/`redirect`/`passthrough`
/// 下该路径是 `404.mp4`，而 `proxy` 模式下上游没有主清单才是 `error_url`）。
async fn variant_playlist(
    state: &Arc<AppState>,
    gid: &str,
    cid: &str,
    self_base: &str,
) -> Response {
    let config = state.snapshot();
    let Some((group, channel_url)) = resolve(&config, gid, cid) else {
        return placeholder(&config);
    };
    let Some(channel) = group.channels.iter().find(|channel| channel.id == cid) else {
        return placeholder(&config);
    };
    if group.access == "archived" || group.effective_mode(channel) != "proxy" {
        return placeholder(&config);
    }
    let (upstream, channel_url) = match upstream_playlist(state, &channel_url, gid, cid).await {
        Ok(pair) => pair,
        Err(err) => {
            tracing::warn!(%gid, %cid, error = %err, "抓取上游清单失败");
            state.stats.record_upstream_failure();
            return redirect_asset(&config, &config.server.error_url);
        }
    };
    // 上游是媒体清单时没有变体清单这条路（S-PROXY-07）。
    let Some((_attrs, variant_url)) = proxy::media::best_variant(&upstream, &channel_url) else {
        return redirect_asset(&config, &config.server.error_url);
    };
    let (text, variant_url) = match fetch_playlist_with_url(state, &variant_url, gid, cid).await {
        Ok(pair) => pair,
        Err(err) => {
            tracing::warn!(url = %variant_url, error = %err, "抓取变体清单失败");
            state.stats.record_upstream_failure();
            return redirect_asset(&config, &config.server.error_url);
        }
    };
    if proxy::modes::looks_like_mpd(&text) {
        return dash_body(text);
    }
    if !proxy::modes::looks_like_hls(&text) {
        tracing::warn!(url = %variant_url, "变体不是有效 HLS 清单");
        state.stats.record_upstream_failure();
        return redirect_asset(&config, &config.server.error_url);
    }
    let slice = crate::sign::prefix(&config, gid, cid);
    media_entry(
        state,
        &config,
        gid,
        cid,
        &variant_url,
        &text,
        self_base,
        &slice,
    )
}

/// 上游清单：进程内短暂复用，减少突发请求（S-CACHE-02）。
async fn upstream_playlist(
    state: &AppState,
    url: &str,
    gid: &str,
    cid: &str,
) -> Result<(String, String), reqwest::Error> {
    let key = format!("upstream:{gid}:{cid}");
    if let Some(cached) = state.playlists.get(&key) {
        if let Ok(pair) = serde_json::from_str::<(String, String)>(&cached) {
            return Ok(pair);
        }
    }
    let pair = fetch_playlist_with_url(state, url, gid, cid).await?;
    if let Ok(encoded) = serde_json::to_string(&pair) {
        state.playlists.put(&key, encoded);
    }
    Ok(pair)
}

/// `proxy` 模式的 MPD：保留正文，把所有 `<BaseURL>` 指到本服务的 `mpd/` 路径。
///
/// 目标实测：绝对、相对与缺失 `<BaseURL>` 都会落成本地反代地址；本地路径带
/// 令牌和 Base64 编码的原始 BaseURL，切片请求再还原上游地址（F-021）。
fn proxy_mpd(
    body: &str,
    gid: &str,
    cid: &str,
    mpd_url: &str,
    self_base: &str,
    keep_seconds: u64,
    slice: &str,
) -> Response {
    let body = trim_mpd_window(body, keep_seconds);
    let body = rewrite_mpd_base_urls(&body, gid, cid, mpd_url, self_base, slice);
    let body = rewrite_minimum_update_period(&body);
    let body = rewrite_publish_time(&body);
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(MPD_CONTENT_TYPE),
    );
    insert_header(&mut response, header::CACHE_CONTROL, MPD_CACHE);
    response
}

/// 目标 v0.8.2 把 `minimumUpdatePeriod` 统一改成 `PT1S`（F-022）。
///
/// 只改已有属性；缺失时不主动插入，避免改变上游声明的刷新模式。
fn rewrite_minimum_update_period(xml: &str) -> String {
    rewrite_attribute(xml, "minimumUpdatePeriod", "PT1S")
}

/// 目标每次代理 MPD 时把已有 `publishTime` 改成当前 UTC 时间（F-022）。
fn rewrite_publish_time(xml: &str) -> String {
    rewrite_attribute(xml, "publishTime", &format_utc(now_secs()))
}

/// 替换一个双引号或单引号属性的值；保留引号、空白和其余正文。
fn rewrite_attribute(xml: &str, key: &str, value: &str) -> String {
    let mut output = String::with_capacity(xml.len());
    let mut cursor = 0;
    while let Some(offset) = xml[cursor..].find(key) {
        let key_start = cursor + offset;
        output.push_str(&xml[cursor..key_start]);
        let after_key = key_start + key.len();
        let Some(eq_offset) = xml[after_key..].find('=') else {
            output.push_str(&xml[key_start..]);
            return output;
        };
        let eq = after_key + eq_offset;
        let value_start = eq + 1;
        let rest = &xml[value_start..];
        let trimmed = rest.trim_start();
        let whitespace = rest.len() - trimmed.len();
        let Some(quote) = trimmed.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            output.push_str(&xml[key_start..value_start + whitespace]);
            cursor = value_start + whitespace;
            continue;
        };
        let after_quote = &trimmed[1..];
        let Some(end) = after_quote.find(quote) else {
            output.push_str(&xml[key_start..]);
            return output;
        };
        let value_start = value_start + whitespace + 1;
        output.push_str(&xml[key_start..value_start]);
        output.push_str(value);
        cursor = value_start + end;
    }
    output.push_str(&xml[cursor..]);
    output
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

fn format_utc(secs: u64) -> String {
    let days = secs / 86_400;
    let remainder = secs % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        remainder / 3_600,
        remainder % 3_600 / 60,
        remainder % 60
    )
}

/// Howard Hinnant 的 civil_from_days 算法；仅用于 MPD 时间戳。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = year + if month <= 2 { 1 } else { 0 };
    (year, month as u32, day as u32)
}

/// 按 `mpd_keep_seconds` 裁掉 MPD 时间线中最旧的切片。
///
/// 只处理带 `SegmentTimeline` 的 `SegmentTemplate` 与 `SegmentList`。裁剪后
/// 若模板使用 `$Number$`，同步增加 `startNumber`，避免播放器请求错位。
fn trim_mpd_window(xml: &str, keep_seconds: u64) -> String {
    if keep_seconds == 0 {
        return xml.to_string();
    }
    let Ok(document) = roxmltree::Document::parse(xml) else {
        return xml.to_string();
    };
    let keep = keep_seconds as f64;
    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    for parent in document.descendants().filter(|node| node.is_element()) {
        match parent.tag_name().name() {
            "SegmentTemplate" => {
                let Some(timeline) = parent
                    .children()
                    .find(|node| node.is_element() && node.tag_name().name() == "SegmentTimeline")
                else {
                    continue;
                };
                let timescale = parent
                    .attribute("timescale")
                    .and_then(|value| value.parse::<f64>().ok())
                    .unwrap_or(1.0)
                    .max(1.0);
                let spans: Vec<(roxmltree::Node<'_, '_>, f64, usize, f64)> = timeline
                    .children()
                    .filter(|node| node.is_element() && node.tag_name().name() == "S")
                    .filter_map(|node| {
                        let duration = node
                            .attribute("d")
                            .and_then(|value| value.parse::<f64>().ok())
                            .unwrap_or(0.0);
                        let repeat = node
                            .attribute("r")
                            .and_then(|value| value.parse::<usize>().ok())
                            .unwrap_or(0);
                        (duration > 0.0).then_some((node, duration / timescale, repeat + 1, 0.0))
                    })
                    .collect();
                if spans.is_empty() {
                    continue;
                }
                let mut starts = Vec::with_capacity(spans.len());
                let mut cursor = 0.0;
                for (node, duration, repeats, _) in &spans {
                    let start = node
                        .attribute("t")
                        .and_then(|value| value.parse::<f64>().ok())
                        .map(|value| value / timescale)
                        .unwrap_or(cursor);
                    starts.push(start);
                    cursor = start + duration * *repeats as f64;
                }
                let mut spans: Vec<_> = spans
                    .into_iter()
                    .zip(starts)
                    .map(|((node, duration, repeats, _), start)| (node, duration, repeats, start))
                    .collect();
                let total: f64 = spans
                    .iter()
                    .map(|(_, duration, repeats, _)| duration * *repeats as f64)
                    .sum();
                if total <= keep {
                    continue;
                }
                let mut remaining = total;
                let mut removed_segments = 0usize;
                for index in 0..spans.len() {
                    if remaining <= keep {
                        break;
                    }
                    let (node, duration, repeats, start) = spans[index];
                    let span_duration = duration * repeats as f64;
                    if index + 1 < spans.len() && remaining - span_duration >= keep {
                        edits.push((node.range(), String::new()));
                        removed_segments += repeats;
                        remaining -= span_duration;
                        continue;
                    }
                    if repeats <= 1 {
                        if index + 1 < spans.len() {
                            edits.push((node.range(), String::new()));
                            removed_segments += 1;
                            remaining -= span_duration;
                            continue;
                        }
                        break;
                    }
                    let cut =
                        (((remaining - keep) / duration).ceil() as usize).clamp(1, repeats - 1);
                    let new_repeats = repeats - cut;
                    let new_start = start + duration * cut as f64;
                    edits.push((
                        node.range(),
                        rewrite_s_node(&node, new_start * timescale, new_repeats),
                    ));
                    removed_segments += cut;
                    spans[index].2 = new_repeats;
                    break;
                }
                if removed_segments == 0 {
                    continue;
                }
                let media = parent.attribute("media").unwrap_or("");
                if media.contains("$Number$") {
                    let start = parent
                        .attribute("startNumber")
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(1)
                        + removed_segments;
                    match parent.attribute_node("startNumber") {
                        Some(attribute) => {
                            edits.push((attribute.range_value(), start.to_string()));
                        }
                        None => {
                            let start_tag = parent.range().start;
                            if let Some(offset) = xml[start_tag..].find('>') {
                                let at = start_tag + offset;
                                edits.push((at..at, format!(" startNumber=\"{start}\"")));
                            }
                        }
                    }
                }
            }
            "SegmentList" => {
                let timescale = parent
                    .attribute("timescale")
                    .and_then(|value| value.parse::<f64>().ok())
                    .unwrap_or(1.0)
                    .max(1.0);
                let duration = parent
                    .attribute("duration")
                    .and_then(|value| value.parse::<f64>().ok())
                    .unwrap_or(0.0);
                if duration <= 0.0 {
                    continue;
                }
                let segments: Vec<_> = parent
                    .children()
                    .filter(|node| node.is_element() && node.tag_name().name() == "SegmentURL")
                    .collect();
                if segments.len() < 2 {
                    continue;
                }
                let keep_count = ((keep * timescale / duration).ceil() as usize).max(1);
                if keep_count >= segments.len() {
                    continue;
                }
                for segment in &segments[..segments.len() - keep_count] {
                    edits.push((segment.range(), String::new()));
                }
            }
            _ => {}
        }
    }
    if edits.is_empty() {
        return xml.to_string();
    }
    edits.sort_by_key(|(range, _)| range.start);
    let mut output = xml.to_string();
    for (range, replacement) in edits.into_iter().rev() {
        if range.end <= output.len() {
            output.replace_range(range, &replacement);
        }
    }
    output
}

/// 重建 `S` 节点，保留其它属性并覆盖 `t`/`r`。
fn rewrite_s_node(node: &roxmltree::Node<'_, '_>, start: f64, repeats: usize) -> String {
    let mut attrs = Vec::new();
    for attribute in node.attributes() {
        if matches!(attribute.name(), "t" | "r") {
            continue;
        }
        attrs.push(format!(
            "{}=\"{}\"",
            attribute.name(),
            xml_escape(attribute.value())
        ));
    }
    attrs.push(format!("t=\"{}\"", format_mpd_number(start)));
    if repeats > 1 {
        attrs.push(format!("r=\"{}\"", repeats - 1));
    }
    format!("<S {}/>", attrs.join(" "))
}

fn format_mpd_number(value: f64) -> String {
    if (value - value.round()).abs() < f64::EPSILON {
        (value.round() as i64).to_string()
    } else {
        format!("{value}")
    }
}

/// 本地 MPD 反代前缀。`slice` 非空时插在频道段之后。
fn local_mpd_prefix(gid: &str, cid: &str, self_base: &str, slice: &str) -> String {
    let tail = if slice.is_empty() {
        format!("/{gid}/{cid}/mpd/")
    } else {
        format!("/{gid}/{cid}/{slice}/mpd/")
    };
    format!("{}{}", self_base.trim_end_matches('/'), paths::media(&tail))
}

/// 本地 BaseURL 令牌；防止任意改写后的地址直接访问本服务。
fn mpd_base_token(gid: &str, cid: &str, base: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"tv-buddy/mpd-v1\0");
    hasher.update(gid.as_bytes());
    hasher.update([0]);
    hasher.update(cid.as_bytes());
    hasher.update([0]);
    hasher.update(base.as_bytes());
    hex::encode(&hasher.finalize()[..16])
}

/// 把上游 BaseURL 编成本地路径：`mpd/{token}/{base64}/`。
fn local_mpd_base(gid: &str, cid: &str, self_base: &str, base: &Url, slice: &str) -> String {
    let token = mpd_base_token(gid, cid, base.as_str());
    let encoded = URL_SAFE_NO_PAD.encode(base.as_str());
    format!(
        "{}{token}/{encoded}/",
        local_mpd_prefix(gid, cid, self_base, slice)
    )
}

/// 解析一个 `<BaseURL>`：支持绝对、相对与协议相对地址。
fn resolve_mpd_base(mpd_url: &str, value: &str) -> Option<Url> {
    if let Ok(url) = Url::parse(value) {
        return matches!(url.scheme(), "http" | "https").then_some(url);
    }
    let joined = Url::parse(mpd_url).ok()?.join(value).ok()?;
    matches!(joined.scheme(), "http" | "https").then_some(joined)
}

/// MPD 所在目录；用于缺失 `<BaseURL>` 时的默认基准。
fn mpd_directory(mpd_url: &str) -> Option<Url> {
    let mut url = Url::parse(mpd_url).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    let path = url.path().to_string();
    let cut = path.rfind('/').map(|index| index + 1).unwrap_or(1);
    url.set_path(&path[..cut]);
    Some(url)
}

fn rewrite_mpd_base_urls(
    xml: &str,
    gid: &str,
    cid: &str,
    mpd_url: &str,
    self_base: &str,
    slice: &str,
) -> String {
    let Ok(document) = roxmltree::Document::parse(xml) else {
        return xml.to_string();
    };
    let mut replacements = Vec::new();
    for node in document
        .descendants()
        .filter(|node| node.is_element() && node.tag_name().name() == "BaseURL")
    {
        let value = node.text().unwrap_or("").trim();
        let Some(base) = resolve_mpd_base(mpd_url, value) else {
            continue;
        };
        let local = local_mpd_base(gid, cid, self_base, &base, slice);
        replacements.push((
            node.range(),
            format!("<BaseURL>{}</BaseURL>", xml_escape(&local)),
        ));
    }
    if replacements.is_empty() {
        let Some(directory) = mpd_directory(mpd_url) else {
            return xml.to_string();
        };
        let local = local_mpd_base(gid, cid, self_base, &directory, slice);
        let Some(insert_at) = xml
            .find("<MPD")
            .and_then(|start| xml[start..].find('>').map(|end| start + end + 1))
        else {
            return xml.to_string();
        };
        let mut output = String::with_capacity(xml.len() + local.len() + 18);
        output.push_str(&xml[..insert_at]);
        output.push_str(&format!("<BaseURL>{}</BaseURL>", xml_escape(&local)));
        output.push_str(&xml[insert_at..]);
        return output;
    }
    let mut output = xml.to_string();
    for (range, replacement) in replacements.into_iter().rev() {
        output.replace_range(range, &replacement);
    }
    output
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 代理 `proxy` 模式 MPD 的相对切片。路径来自改写后的 `<BaseURL>`。
async fn mpd_segment(
    state: &Arc<AppState>,
    gid: &str,
    cid: &str,
    path: &str,
    query: Option<&str>,
) -> Response {
    let path = path.trim_start_matches('/');
    if path.is_empty() || path.split('/').any(|part| part == "..") {
        return (StatusCode::BAD_REQUEST, "Bad path").into_response();
    }
    let config = state.snapshot();
    let Some(group) = config.group(gid) else {
        return (StatusCode::NOT_FOUND, "Channel not found").into_response();
    };
    let Some(channel) = group.channels.iter().find(|channel| channel.id == cid) else {
        return (StatusCode::NOT_FOUND, "Channel not found").into_response();
    };
    if group.effective_mode(channel) != "proxy" {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }
    let channel_url = match crate::resolver::resolve(state, gid, cid, channel).await {
        Ok(Some(url)) => url,
        Ok(None) => channel.url.clone(),
        Err(error) => {
            tracing::warn!(gid, cid, error = %error, "解析脚本失败");
            return (StatusCode::BAD_GATEWAY, "Upstream Error").into_response();
        }
    };
    let (base, relative, inherited_query) = if let Some((token, rest)) =
        path.split_once('/').filter(|(token, _)| {
            token.len() == 32 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
        let (encoded, relative) = rest.split_once('/').unwrap_or((rest, ""));
        let Some(decoded) = URL_SAFE_NO_PAD
            .decode(encoded)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
        else {
            return (StatusCode::NOT_FOUND, "Not found").into_response();
        };
        if mpd_base_token(gid, cid, &decoded) != token {
            // 目标：本地令牌错误 → 302 error_url（F-022）。
            return redirect_asset(&config, &config.server.error_url);
        }
        let Ok(base) = Url::parse(&decoded) else {
            return (StatusCode::BAD_GATEWAY, "Upstream Error").into_response();
        };
        if !matches!(base.scheme(), "http" | "https") {
            return (StatusCode::BAD_REQUEST, "Bad path").into_response();
        }
        let inherited = base.query().map(str::to_string);
        (base, relative.to_string(), inherited)
    } else {
        let Ok(channel_base) = Url::parse(&channel_url) else {
            return (StatusCode::BAD_GATEWAY, "Upstream Error").into_response();
        };
        (channel_base, path.to_string(), None)
    };
    let target = if let Some(root) = relative.strip_prefix("root/") {
        base.join(&format!("/{root}"))
    } else {
        base.join(&relative)
    };
    let Ok(mut target) = target else {
        return (StatusCode::BAD_REQUEST, "Bad path").into_response();
    };
    if let Some(query) = query.filter(|query| !query.is_empty()) {
        target.set_query(Some(query));
    } else if let Some(query) = inherited_query {
        target.set_query(Some(&query));
    }
    let bytes = match fetch_bytes(state, target.as_str(), gid, cid).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(url = %target, error = %error, "代理 MPD 切片失败");
            state.stats.record_upstream_failure();
            return (StatusCode::BAD_GATEWAY, "Upstream Error").into_response();
        }
    };
    let mime = match target.path().rsplit_once('.').map(|(_, ext)| ext) {
        Some("m4s" | "mp4" | "m4v") => "video/mp4",
        Some("m4a") => "audio/mp4",
        Some("vtt") => "text/vtt",
        Some("ttml" | "xml") => "application/ttml+xml",
        _ => "application/octet-stream",
    };
    let mut response = Response::new(Body::from(bytes));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    insert_header(
        &mut response,
        header::CACHE_CONTROL,
        &segment_cache_control(state, true),
    );
    response
}

/// MPD 正文透传（转封装属 P1）。
fn dash_body(body: String) -> Response {
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(MPD_CONTENT_TYPE),
    );
    insert_header(&mut response, header::CACHE_CONTROL, MPD_CACHE);
    response
}

/// 本服务对外基址。
///
/// `[cdn].enabled` 且配了 `public_base` 时优先用它（CDN 不下发
/// `X-Forwarded-Proto` 时清单会一直是 `http://`）；否则按请求头推导。
fn self_base(config: &Config, headers: &HeaderMap) -> String {
    if config.cdn.enabled {
        if let Some(base) = config.cdn.public_base.as_deref() {
            let base = base.trim().trim_end_matches('/');
            if !base.is_empty() {
                return base.to_string();
            }
        }
    }
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("http");
    match headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    {
        Some(host) if !host.is_empty() => format!("{scheme}://{host}"),
        _ => String::new(),
    }
}

/// 伪装切片：查索引、读缓存或抓上游、按命中改写缓存头。
async fn segment(state: &Arc<AppState>, gid: &str, cid: &str, name: &str) -> Response {
    let config = state.snapshot();
    let Some((group, _url)) = resolve(&config, gid, cid) else {
        // 子路径上的未知分组/频道等价于未知路径（对拍：目标 → `not_found_url`）。
        return placeholder(&config);
    };
    if group.access == "archived" {
        return placeholder(&config);
    }
    let expected = proxy::prefix(&group.id, cid);
    let Some(segment) = proxy::parse_segment(name) else {
        // 文件名不合文法 → 302 error_url（目标实测：错 <P>/<S>、多点、多下划线同此）。
        return redirect_asset(&config, &config.server.error_url);
    };
    if segment.prefix != expected {
        // 前缀错值 → 302 error_url（S-DIS-17）。
        return redirect_asset(&config, &config.server.error_url);
    }
    let (suffix, ext) = (segment.suffix, segment.ext);
    let Some(entry) = state.segments.get(&state.cache_dir, gid, cid, &suffix) else {
        // 目标是 302 error_url，不是 404（2026-10-25 实测：形状合法但未登记的 <S>）。
        return redirect_asset(&config, &config.server.error_url);
    };

    let path = proxy::segment_path(&state.cache_dir, gid, cid, &suffix);
    if let Ok(bytes) = std::fs::read(&path) {
        state.stats.record_segment(true);
        state.estimate.observe_segment(gid, bytes.len() as u64);
        return segment_response(bytes, &ext, &segment_cache_control(state, false));
    }
    state.stats.record_segment(false);
    stream_segment(
        state.clone(),
        gid.to_string(),
        cid.to_string(),
        entry.url,
        path,
        ext,
        true,
    )
    .await
}

/// 边转发边写缓存。
///
/// v0.8.2 实测：上游正文中断时，客户端仍收到 `200` 和已收到的部分字节，日志记
/// `片段下载中断`；只有完整正文才落盘。这里用通道维持背压，并在流结束后写缓存。
async fn stream_segment(
    state: Arc<AppState>,
    gid: String,
    cid: String,
    url: String,
    path: PathBuf,
    ext: String,
    first: bool,
) -> Response {
    let mut request = state.http_for(&gid, &cid).get(&url);
    for (name, value) in channel_headers(&state, &gid, &cid) {
        request = request.header(name, value);
    }
    let cache_control = segment_cache_control(&state, first);
    let config = state.snapshot();
    let mut response = match request.send().await {
        Ok(response) if response.status().is_success() => response,
        Ok(response) => {
            // v0.8.2 实测：上游切片 404 也先回 200，正文为空；日志记片段拉取失败。
            tracing::warn!(url = %url, status = %response.status(), "片段拉取失败");
            state.stats.record_upstream_failure();
            return empty_segment_response(&config, &ext, &cache_control);
        }
        Err(error) => {
            tracing::warn!(url = %url, error = %error, "片段拉取失败");
            state.stats.record_upstream_failure();
            return empty_segment_response(&config, &ext, &cache_control);
        }
    };
    let upstream_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if crate::proxy::modes::is_html_content_type(&upstream_type)
        || upstream_type.contains("json")
        || upstream_type.contains("javascript")
        || upstream_type.contains("xml")
    {
        tracing::warn!(url = %url, content_type = %upstream_type, "片段上游是文本错误页");
        state.stats.record_upstream_failure();
        return empty_segment_response(&config, &ext, &cache_control);
    }
    let declared = response.content_length();
    let mut prefix = Vec::new();
    let mut prefix_eof = false;
    while prefix.len() < crate::proxy::modes::SNIFF_BYTES {
        match response.chunk().await {
            Ok(Some(bytes)) => {
                if bytes.is_empty() {
                    continue;
                }
                prefix.extend_from_slice(&bytes);
            }
            Ok(None) => {
                prefix_eof = true;
                break;
            }
            Err(error) => {
                tracing::warn!(url = %url, error = %error, "片段下载中断");
                let sniff_len = prefix.len().min(crate::proxy::modes::SNIFF_BYTES);
                if sniff_len > 0
                    && (crate::proxy::modes::looks_like_text(&prefix[..sniff_len])
                        || crate::proxy::modes::looks_like_html(&String::from_utf8_lossy(
                            &prefix[..sniff_len],
                        )))
                {
                    state.stats.record_upstream_failure();
                    return empty_segment_response(&config, &ext, &cache_control);
                }
                return segment_response(prefix, &ext, &cache_control);
            }
        }
    }
    let sniff_len = prefix.len().min(crate::proxy::modes::SNIFF_BYTES);
    if sniff_len > 0 {
        let head = &prefix[..sniff_len];
        if crate::proxy::modes::looks_like_text(head)
            || crate::proxy::modes::looks_like_html(&String::from_utf8_lossy(head))
        {
            tracing::warn!(url = %url, "片段上游返回文本错误页");
            state.stats.record_upstream_failure();
            return empty_segment_response(&config, &ext, &cache_control);
        }
    }
    let mime = proxy::segment_content_type(&ext);
    // 被动实测：上游声明长度时立刻采样（早于流结束）；缺失时在流结束时按实收字节补报。
    if let Some(len) = declared {
        state.estimate.observe_segment(&gid, len);
    }
    let estimate_state = state.clone();
    let estimate_gid = gid.clone();
    let (tx, mut rx) = mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(8);
    let log_url = url;
    tokio::spawn(async move {
        let mut response = response;
        let mut cached = Vec::new();
        let mut complete = true;
        if !prefix.is_empty() {
            cached.extend_from_slice(&prefix);
            if tx.send(Ok(axum::body::Bytes::from(prefix))).await.is_err() {
                return;
            }
        }
        loop {
            if prefix_eof {
                break;
            }
            match response.chunk().await {
                Ok(Some(bytes)) => {
                    if bytes.is_empty() {
                        continue;
                    }
                    cached.extend_from_slice(&bytes);
                    if tx.send(Ok(bytes)).await.is_err() {
                        // 客户端已断开；不再继续读上游，也不缓存半包。
                        return;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(url = %log_url, error = %error, "片段下载中断");
                    complete = false;
                    break;
                }
            }
        }
        if complete {
            if declared.is_none() && !cached.is_empty() {
                estimate_state
                    .estimate
                    .observe_segment(&estimate_gid, cached.len() as u64);
            }
            if let Some(parent) = path.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            if let Err(error) = tokio::fs::write(&path, &cached).await {
                tracing::warn!(error = %error, "写切片缓存失败");
            }
        }
    });
    let body = Body::from_stream(futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx)));
    let mut response = Response::new(body);
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    insert_header(&mut response, header::CACHE_CONTROL, &cache_control);
    response
}

/// 解析分组与频道。
fn resolve(config: &Config, gid: &str, cid: &str) -> Option<(Group, String)> {
    let group = config.group(gid)?;
    let channel = group.channels.iter().find(|channel| channel.id == cid)?;
    Some((group.clone(), channel.url.clone()))
}

/// 拆入口文件名。
///
/// 目标实测（2026-10-25，容器 `rea82v09`）：`/api/play/{gid}/<cid>` 后接的扩展名是
/// **白名单** `.m3u8` / `.mpd` / `.txt`，另外**整段扩展名可以不写**；其余
/// （`.ts`、`.mp4`、`.m3u`、`.`、大写 `.M3U8`、`.m3u8.txt`）一律 `302 not_found_url`。
/// 三种后缀给出的清单正文完全相同——即扩展名只做形状门槛，不改变行为。
fn split_entry(file: &str) -> Option<(String, String)> {
    let (cid, ext) = match file.split_once('.') {
        // 有点但扩展名为空（`c1.`）：目标拒绝。
        Some((_, "")) => return None,
        Some((cid, ext)) if !ext.contains('.') => (cid, ext),
        Some(_) => return None,
        None => (file, "m3u8"),
    };
    if cid.is_empty() || !matches!(ext, "m3u8" | "mpd" | "txt") {
        return None;
    }
    Some((cid.to_string(), ext.to_string()))
}

/// 播放入口限流。返回 `Some` 时应直接回给客户端。
///
/// 只计入口请求（换台 / 新建播放），不计切片：切片频率由码率决定，限它等于限画质。
/// 只在 `[auth].ip_guard_enabled = true` 时生效，关闭时不改变任何行为。
fn rate_limit(
    state: &Arc<AppState>,
    config: &Config,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> Option<Response> {
    if !config.auth.ip_guard_enabled {
        return None;
    }
    let ip = client_ip_with_peer(headers, peer);
    if crate::auth::whitelisted(&config.auth.whitelist, &ip) {
        return None;
    }
    let limits = crate::auth::Limits {
        l1_window: Duration::from_secs(config.auth.l1_window_secs.max(1)),
        l1_limit: config.auth.l1_limit,
        l2_window: Duration::from_secs(config.auth.l2_window_secs.max(1)),
        l2_limit: config.auth.l2_limit,
        cooldown: Duration::from_secs(config.auth.cooldown_secs),
        violation_window: Duration::from_secs(config.auth.violation_window_secs.max(1)),
        violation_decay: Duration::from_secs(config.auth.violation_decay_secs),
        ban_threshold: config.auth.ban_threshold.max(1),
    };
    match state.rate_limiter.check(&ip, &limits) {
        Decision::Allow => None,
        Decision::Throttle(secs) => {
            let mut response = (StatusCode::TOO_MANY_REQUESTS, "rate limited").into_response();
            if let Ok(value) = HeaderValue::from_str(&secs.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
            Some(response)
        }
        Decision::Ban => {
            state.ip_guard.ban(&ip, config.auth.ban_duration_secs);
            state.rate_limiter.reset_violations(&ip);
            Some((StatusCode::FORBIDDEN, "banned").into_response())
        }
    }
}

/// 播放会话限制。返回 `Some` 时应直接回给客户端。
///
/// 只在 `[auth].ip_guard_enabled = true` 时生效，关闭时不改变任何行为。
/// 白名单地址豁免。超限时跳 `limit_url`。
fn session_limit(
    state: &Arc<AppState>,
    config: &Config,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    channel: &str,
) -> Option<Response> {
    if !config.auth.ip_guard_enabled {
        return None;
    }
    let ip = client_ip_with_peer(headers, peer);
    if crate::auth::whitelisted(&config.auth.whitelist, &ip) {
        return None;
    }
    let ttl = Duration::from_secs(config.auth.session_ttl_secs.max(1));
    let max = config.auth.max_sessions_per_ip.max(1) as usize;
    match state.play_sessions.check(&ip, channel, ttl, max) {
        Verdict::Allow => None,
        Verdict::Limit => Some(redirect_asset(config, &config.auth.limit_url)),
    }
}

/// 播放令牌校验。只校验入口，切片不校验。
///
/// 令牌来自 `users.db` 的 `access_tokens`，属于某个用户。
/// 校验两件事：令牌有效，且该用户可见这个频道
/// （`docs/design/09-users-and-devices.md` §5）。
fn token_ok(
    state: &AppState,
    config: &Config,
    group: &Group,
    channel: &Channel,
    query: &HashMap<String, String>,
    token: Option<&str>,
    authorized: bool,
) -> bool {
    if authorized || !config.auth.token_enabled {
        return true;
    }
    let token = token
        .filter(|value| !value.is_empty())
        .or_else(|| query.get("token").map(String::as_str))
        .filter(|value| !value.is_empty());
    let Some(token) = token else {
        return false;
    };
    let Some(access) = state.users.find_token(token) else {
        return false;
    };
    let Some(user) = state.users.find_user(&access.user_id) else {
        return false;
    };
    if !user.can_see_channel(&group.id, &channel.id) {
        return false;
    }
    state.users.touch_token(token);
    true
}

/// 未知分组/频道：Token 合法（或未启用 Token）→ 占位视频；否则 → Token 失效视频。
fn unknown_endpoint(
    state: &AppState,
    config: &Config,
    query: &HashMap<String, String>,
    token: Option<&str>,
    authorized: bool,
) -> Response {
    let verified = authorized
        || !config.auth.token_enabled
        || token
            .filter(|value| !value.is_empty())
            .or_else(|| query.get("token").map(String::as_str))
            .is_some_and(|token| state.users.find_token(token).is_some());
    if verified {
        placeholder(config)
    } else {
        redirect_asset(config, &config.auth.token_failure_url)
    }
}

/// 302 占位视频（未知频道、归档组、错前缀）。
fn placeholder(config: &Config) -> Response {
    redirect_asset(config, &config.server.not_found_url)
}

fn redirect_asset(config: &Config, url: &str) -> Response {
    let target = config.asset_local(url).unwrap_or_else(|| url.to_string());
    redirect(&target)
}

/// 手写 302（axum 的 `Redirect::temporary` 是 307）。
fn redirect(url: &str) -> Response {
    if url.trim().is_empty() {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }
    match HeaderValue::from_str(url) {
        Ok(value) => {
            let mut response = StatusCode::FOUND.into_response();
            response.headers_mut().insert(header::LOCATION, value);
            response
        }
        Err(_) => (StatusCode::NOT_FOUND, "Not found").into_response(),
    }
}

/// 切片响应：按伪装扩展名给类型（S-DIS-13 的 5 项白名单）；忽略 `Range`，总是返回全量（S-DIS-07）。
fn segment_response(bytes: Vec<u8>, ext: &str, cache_control: &str) -> Response {
    segment_response_with_status(StatusCode::OK, bytes, ext, cache_control)
}

/// 带状态码的切片响应。
fn segment_response_with_status(
    status: StatusCode,
    bytes: Vec<u8>,
    ext: &str,
    cache_control: &str,
) -> Response {
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(proxy::segment_content_type(ext)),
    );
    insert_header(&mut response, header::CACHE_CONTROL, cache_control);
    response
}

/// 上游没给出正文时的响应。
///
/// 默认维持目标实测的 `200` + 空体（播放器自行判断）。`[cdn].enabled` 时可以：
/// `empty_status` 为 4xx/5xx → 直接返回该状态码 + `no-store`（强制 TTL 的 CDN 会
/// 忽略 `no-store`，只有状态码能阻止它缓存一个周期的坏片）；否则 `dont_cache_empty`
/// 为真时加 `no-store`（CDN 跟随源站头时有效）。
fn empty_segment_response(config: &Config, ext: &str, cache_control: &str) -> Response {
    let cdn = &config.cdn;
    if cdn.enabled {
        if let Ok(status) = StatusCode::from_u16(cdn.empty_status) {
            if status.is_client_error() || status.is_server_error() {
                return segment_response_with_status(status, Vec::new(), ext, "no-store");
            }
        }
    }
    let cache_control = if cdn.enabled && cdn.dont_cache_empty {
        "no-store"
    } else {
        cache_control
    };
    segment_response(Vec::new(), ext, cache_control)
}

fn insert_header(response: &mut Response, name: header::HeaderName, value: &str) {
    if let Ok(parsed) = HeaderValue::from_str(value) {
        response.headers_mut().insert(name, parsed);
    }
}

/// 上游自定义头：分组头与频道头合并，频道覆盖同名分组头。
///
/// `headers` 的每项是 `{name, value}` 对象。`user_agent` 是独立字段，显式同名头优先。
pub(crate) fn channel_headers(state: &AppState, gid: &str, cid: &str) -> Vec<(String, String)> {
    let config = state.snapshot();
    let Some((group, _)) = resolve(&config, gid, cid) else {
        return Vec::new();
    };
    let Some(channel) = group.channels.iter().find(|channel| channel.id == cid) else {
        return Vec::new();
    };
    merge_upstream_headers(
        &group.headers,
        user_agent(&group.extra),
        &channel.headers,
        user_agent(&channel.extra),
    )
}

pub(crate) fn user_agent(extra: &crate::config::model::Extra) -> Option<&str> {
    extra
        .get("user_agent")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// 纯函数形式，便于单测。
pub(crate) fn merge_upstream_headers(
    group_headers: &[serde_json::Value],
    group_agent: Option<&str>,
    channel_headers: &[serde_json::Value],
    channel_agent: Option<&str>,
) -> Vec<(String, String)> {
    let mut merged = Vec::new();
    for header in group_headers {
        if let Some((name, value)) = header_pair(header) {
            push_header(&mut merged, &name, &value);
        }
    }
    // 目标先取频道 UA、其次分组 UA；但分组显式 User-Agent 头优先。
    if let Some(agent) = channel_agent.or(group_agent) {
        push_header_if_absent(&mut merged, "User-Agent", agent);
    }
    for header in channel_headers {
        if let Some((name, value)) = header_pair(header) {
            push_header(&mut merged, &name, &value);
        }
    }
    merged
}

fn header_pair(value: &serde_json::Value) -> Option<(String, String)> {
    let table = value.as_object()?;
    let name = table.get("name")?.as_str()?.trim();
    let value = table.get("value")?.as_str()?.trim();
    (!name.is_empty()).then(|| (name.to_string(), value.to_string()))
}

fn push_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if let Some(existing) = headers
        .iter_mut()
        .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
    {
        existing.0 = name.to_string();
        existing.1 = value.to_string();
    } else {
        headers.push((name.to_string(), value.to_string()));
    }
}

fn push_header_if_absent(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if !headers
        .iter()
        .any(|(existing, _)| existing.eq_ignore_ascii_case(name))
    {
        headers.push((name.to_string(), value.to_string()));
    }
}

/// HLS 清单拉取重试次数（含首次请求）。v0.8.2 日志为 `第 1/4…3/4 次重试`。
const PLAYLIST_RETRY_MAX: usize = 4;

/// 抓上游清单；传输错误、正文解码错误与 5xx 按指数退避重试。
///
/// v0.8.2 实测：404 等 4xx 不重试，直接转 `error_url`；超时/正文中断最多 4 次。
/// 抓上游清单，并返回跟随重定向后的最终地址。
pub(crate) async fn fetch_playlist_with_url(
    state: &AppState,
    url: &str,
    gid: &str,
    cid: &str,
) -> Result<(String, String), reqwest::Error> {
    let mut attempt = 1usize;
    loop {
        match fetch_with_url(state, url, gid, cid).await {
            Ok(result) => return Ok(result),
            Err(error) => {
                if attempt >= PLAYLIST_RETRY_MAX || !retryable_playlist_error(&error) {
                    return Err(error);
                }
                let wait = std::time::Duration::from_millis(1_000u64 << (attempt - 1));
                tracing::debug!(
                    url = %url,
                    attempt,
                    total = PLAYLIST_RETRY_MAX,
                    wait_ms = wait.as_millis(),
                    "M3U8 拉取重试"
                );
                tokio::time::sleep(wait).await;
                attempt += 1;
            }
        }
    }
}

fn retryable_playlist_error(error: &reqwest::Error) -> bool {
    match error.status() {
        Some(status) => status.is_server_error() || matches!(status.as_u16(), 408 | 429),
        None => true,
    }
}

/// 抓上游文本，并返回跟随重定向后的最终地址。
pub(crate) async fn fetch_with_url(
    state: &AppState,
    url: &str,
    gid: &str,
    cid: &str,
) -> Result<(String, String), reqwest::Error> {
    let mut request = state.http_for(gid, cid).get(url);
    for (name, value) in channel_headers(state, gid, cid) {
        request = request.header(name, value);
    }
    let response = request.send().await?.error_for_status()?;
    let final_url = response.url().to_string();
    let text = response.text().await?;
    Ok((text, final_url))
}

/// 抓上游文本。
pub(crate) async fn fetch(
    state: &AppState,
    url: &str,
    gid: &str,
    cid: &str,
) -> Result<String, reqwest::Error> {
    Ok(fetch_with_url(state, url, gid, cid).await?.0)
}

/// 抓上游字节。
pub(crate) async fn fetch_bytes(
    state: &AppState,
    url: &str,
    gid: &str,
    cid: &str,
) -> Result<Vec<u8>, reqwest::Error> {
    let mut request = state.http_for(gid, cid).get(url);
    for (name, value) in channel_headers(state, gid, cid) {
        request = request.header(name, value);
    }
    let response = request.send().await?.error_for_status()?;
    Ok(response.bytes().await?.to_vec())
}

#[cfg(test)]
mod tests {
    use super::{
        format_utc, local_mpd_prefix, media_cache_control, merge_upstream_headers, mpd_base_token,
        placement_allows, rewrite_minimum_update_period, rewrite_mpd_base_urls,
        rewrite_publish_time, trim_mpd_window, Placement,
    };
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

    #[test]
    fn local_mpd_prefix_inserts_slice_before_mpd() {
        assert_eq!(
            local_mpd_prefix("g", "c", "http://h", "l/1/sig"),
            "http://h/media/g/c/l/1/sig/mpd/"
        );
        assert_eq!(
            local_mpd_prefix("g", "c", "http://h/", ""),
            "http://h/media/g/c/mpd/"
        );
        assert_eq!(local_mpd_prefix("g", "c", "", ""), "/media/g/c/mpd/");
    }

    #[test]
    fn placement_rejects_manifests_under_media_and_segments_under_play() {
        assert!(!placement_allows(Placement::Media, "index.m3u8"));
        assert!(!placement_allows(Placement::Play, "seg_000000000000.png"));
        assert!(placement_allows(Placement::Play, "video/index.txt"));
        assert!(placement_allows(Placement::Media, "timeshift/a.ts"));
    }

    #[test]
    fn media_cache_control_matches_vod_and_live_targets() {
        assert_eq!(
            media_cache_control("#EXTM3U\n#EXT-X-TARGETDURATION:11\n#EXT-X-PLAYLIST-TYPE:VOD\n"),
            "public, max-age=11, s-maxage=11"
        );
        assert_eq!(
            media_cache_control("#EXTM3U\n#EXT-X-TARGETDURATION:8\n#EXTINF:8,\nseg.ts\n"),
            "no-cache, no-store"
        );
        assert_eq!(
            media_cache_control("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-ENDLIST\n"),
            "public, max-age=4, s-maxage=4"
        );
    }

    fn header(name: &str, value: &str) -> serde_json::Value {
        serde_json::Value::Object(
            [
                ("name".to_string(), serde_json::Value::String(name.into())),
                ("value".to_string(), serde_json::Value::String(value.into())),
            ]
            .into_iter()
            .collect(),
        )
    }

    #[test]
    fn merges_group_and_channel_headers_with_channel_winning() {
        let merged = merge_upstream_headers(
            &[header("X-Group", "g"), header("X-Both", "group")],
            None,
            &[header("X-Channel", "c"), header("X-Both", "channel")],
            None,
        );
        assert_eq!(
            merged,
            vec![
                ("X-Group".into(), "g".into()),
                ("X-Both".into(), "channel".into()),
                ("X-Channel".into(), "c".into()),
            ]
        );
    }

    #[test]
    fn user_agent_precedence_matches_target() {
        let group = [header("User-Agent", "GroupHeader")];
        let merged = merge_upstream_headers(&group, Some("GroupField"), &[], Some("ChannelField"));
        assert_eq!(merged, vec![("User-Agent".into(), "GroupHeader".into())]);

        let merged = merge_upstream_headers(&[], Some("GroupField"), &[], Some("ChannelField"));
        assert_eq!(merged, vec![("User-Agent".into(), "ChannelField".into())]);

        let merged = merge_upstream_headers(
            &[],
            Some("GroupField"),
            &[header("User-Agent", "ChannelHeader")],
            Some("ChannelField"),
        );
        assert_eq!(merged, vec![("User-Agent".into(), "ChannelHeader".into())]);
    }

    #[test]
    fn ignores_malformed_header_entries() {
        let merged = merge_upstream_headers(
            &[
                serde_json::Value::String("X-Token: abc".into()),
                serde_json::json!({ "name": "Referer", "value": "http://ref/" }),
            ],
            None,
            &[],
            None,
        );
        assert_eq!(merged, vec![("Referer".into(), "http://ref/".into())]);
    }

    fn template_mpd() -> &'static str {
        r#"<MPD><Period><AdaptationSet><SegmentTemplate timescale="1000" startNumber="10" media="seg-$Number$.m4s"><SegmentTimeline><S t="0" d="2000"/><S t="2000" d="2000"/><S t="4000" d="2000"/><S t="6000" d="2000"/></SegmentTimeline></SegmentTemplate></AdaptationSet></Period></MPD>"#
    }

    #[test]
    fn rewrites_minimum_update_period_to_one_second() {
        let xml = r#"<MPD minimumUpdatePeriod="PT2.0S" type="dynamic"><Period/></MPD>"#;
        let output = rewrite_minimum_update_period(xml);
        assert_eq!(
            output,
            r#"<MPD minimumUpdatePeriod="PT1S" type="dynamic"><Period/></MPD>"#
        );
        let single = r#"<MPD minimumUpdatePeriod='PT4S'><Period/></MPD>"#;
        assert!(rewrite_minimum_update_period(single).contains("minimumUpdatePeriod='PT1S'"));
        let absent = r#"<MPD type="dynamic"><Period/></MPD>"#;
        assert_eq!(rewrite_minimum_update_period(absent), absent);
    }

    #[test]
    fn publish_time_uses_utc_and_keeps_absence() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(1_700_000_000), "2023-11-14T22:13:20Z");
        let xml = r#"<MPD publishTime="2020-01-01T00:00:00Z"><Period/></MPD>"#;
        let output = rewrite_publish_time(xml);
        assert!(!output.contains("2020-01-01"), "{output}");
        assert!(output.contains("publishTime=\""));
        let absent = r#"<MPD type="dynamic"><Period/></MPD>"#;
        assert_eq!(rewrite_publish_time(absent), absent);
    }

    #[test]
    fn trim_mpd_keeps_tail_and_advances_number() {
        let output = trim_mpd_window(template_mpd(), 5);
        assert!(!output.contains("t=\"0\""));
        assert!(!output.contains("t=\"2000\""));
        assert!(output.contains("t=\"4000\""));
        assert!(output.contains("t=\"6000\""));
        assert!(output.contains("startNumber=\"12\""), "{output}");
    }

    #[test]
    fn trim_mpd_handles_repeat_and_missing_start_number() {
        let xml = r#"<MPD><Period><AdaptationSet><SegmentTemplate timescale="1" media="s-$Number$.m4s"><SegmentTimeline><S t="0" d="1" r="4"/><S t="5" d="5"/></SegmentTimeline></SegmentTemplate></AdaptationSet></Period></MPD>"#;
        let output = trim_mpd_window(xml, 7);
        assert!(!output.contains("d=\"1\" r=\"4\""), "{output}");
        assert!(output.contains("startNumber=\"4\""), "{output}");
        assert!(output.contains("t=\"5\""));
    }

    #[test]
    fn trim_mpd_handles_segment_list_and_limits() {
        let xml = r#"<MPD><Period><AdaptationSet><SegmentList timescale="1" duration="2"><SegmentURL media="a.m4s"/><SegmentURL media="b.m4s"/><SegmentURL media="c.m4s"/><SegmentURL media="d.m4s"/></SegmentList></AdaptationSet></Period></MPD>"#;
        let output = trim_mpd_window(xml, 3);
        assert!(!output.contains("a.m4s"));
        assert!(!output.contains("b.m4s"));
        assert!(output.contains("c.m4s"));
        assert!(output.contains("d.m4s"));
        assert_eq!(trim_mpd_window(xml, 0), xml);
        assert_eq!(trim_mpd_window(xml, 100), xml);
        assert_eq!(trim_mpd_window("not xml", 5), "not xml");
    }

    fn decode_local(xml: &str) -> (String, String) {
        let start = xml.find("<BaseURL>").expect("BaseURL") + "<BaseURL>".len();
        let end = xml[start..].find("</BaseURL>").expect("end") + start;
        let local = &xml[start..end];
        let rest = local
            .strip_prefix("http://self/media/g/c/mpd/")
            .expect("local prefix");
        let (token, rest) = rest.split_once('/').expect("token");
        let (encoded, _) = rest.split_once('/').unwrap_or((rest, ""));
        let decoded = URL_SAFE_NO_PAD
            .decode(encoded)
            .expect("base64")
            .into_iter()
            .map(char::from)
            .collect();
        (token.to_string(), decoded)
    }

    #[test]
    fn rewrites_absolute_base_url_through_local_token() {
        let xml = r#"<MPD><BaseURL>http://cdn.example/a/</BaseURL><Period/></MPD>"#;
        let output = rewrite_mpd_base_urls(
            xml,
            "g",
            "c",
            "http://origin.example/dash/live.mpd",
            "http://self",
            "",
        );
        assert!(!output.contains("http://cdn.example/a/"), "{output}");
        let (token, decoded) = decode_local(&output);
        assert_eq!(decoded, "http://cdn.example/a/");
        assert_eq!(mpd_base_token("g", "c", &decoded), token);
    }

    #[test]
    fn resolves_relative_and_missing_base_urls() {
        let relative = r#"<MPD><BaseURL>sub/</BaseURL><Period/></MPD>"#;
        let output = rewrite_mpd_base_urls(
            relative,
            "g",
            "c",
            "http://origin.example/dash/live.mpd",
            "http://self",
            "",
        );
        assert_eq!(decode_local(&output).1, "http://origin.example/dash/sub/");

        let missing = r#"<MPD><Period/></MPD>"#;
        let output = rewrite_mpd_base_urls(
            missing,
            "g",
            "c",
            "http://origin.example/dash/live.mpd",
            "http://self",
            "",
        );
        assert_eq!(decode_local(&output).1, "http://origin.example/dash/");
    }
}

//! 面板接口。全部需要会话（登录端点除外）。

use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    config,
    http::{error::ApiError, ext::client_ip_with_peer, ext::PanelAuth},
    state::AppState,
};

/// 未知面板接口：`404` JSON（S-EP-08）。
///
/// 注册在 `/api/play/{gid}/{cid}/*path` 之前，避免面板路径被播放通配路由吞掉。
pub async fn api_missing() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "接口不存在" })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub struct LoginReq {
    pub username: String,
    pub password: String,
}

/// `POST /api/panel/login` → `{"token":"<uuid>"}`（S-AUTH-01）。
///
/// 失败次数超过窗口配额后返回 `429`，并带 `locked_for_secs`（S-AUTH-04、F-010 §4）。
pub async fn login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<LoginReq>,
) -> Result<Json<Value>, ApiError> {
    let cfg = state.snapshot();
    let ip = client_ip_with_peer(&headers, Some(peer));
    let window = Duration::from_secs(cfg.auth.auth_fail_window_secs.max(1));
    let lock = Duration::from_secs(cfg.auth.auth_fail_lock_secs.max(1));
    // 升级阶梯只在「IP 管控」打开时启用。关闭时锁定时长仍是固定的
    // `auth_fail_lock_secs`，与改动前一致。
    let checked = if cfg.auth.ip_guard_enabled {
        state.login_guard.check_escalating(
            &ip,
            window,
            cfg.auth.auth_fail_free_per_window,
            cfg.auth.auth_fail_ban_threshold,
            lock,
            Duration::from_secs(cfg.auth.auth_fail_ban_duration_secs.max(1)),
            Duration::from_secs(cfg.auth.auth_fail_ban_repeat_duration_secs.max(1)),
            Duration::from_secs(cfg.auth.auth_fail_ban_escalate_window_secs.max(1)),
        )
    } else {
        state.login_guard.check(
            &ip,
            window,
            cfg.auth.auth_fail_free_per_window,
            cfg.auth.auth_fail_ban_threshold,
            lock,
        )
    };
    if let Some(secs) = checked {
        return Err(login_locked(secs));
    }
    if !cfg.panel.enabled {
        return Err(ApiError::Forbidden("面板未启用".into()));
    }

    // 账号每次从数据库重读。管理 CLI 是独立进程，可能刚改过口令；
    // 只读内存会继续接受旧口令。
    let user = match state.users.find_by_username_fresh(req.username.trim()) {
        Ok(Some(user)) => user,
        Ok(None) => {
            state.login_guard.failure(&ip, window);
            return Err(ApiError::Unauthorized(
                json!({ "error": "用户名或密码错误" }),
            ));
        }
        Err(error) => {
            tracing::error!(%error, "读取用户失败");
            return Err(ApiError::internal("读取用户失败"));
        }
    };
    if !crate::users::password::verify(&req.password, &user.password_hash) {
        state.login_guard.failure(&ip, window);
        return Err(ApiError::Unauthorized(
            json!({ "error": "用户名或密码错误" }),
        ));
    }
    if !user.web_ui_access && !user.role.is_admin() {
        return Err(ApiError::Forbidden("该账号不允许登录面板".into()));
    }
    state.login_guard.success(&ip);
    let token = state
        .sessions
        .issue(&user.id, &user.username, user.role.is_admin());
    tracing::info!(user = %user.username, "面板登录成功");
    Ok(Json(json!({
        "token": token,
        "username": user.username,
        "role": user.role.as_str(),
    })))
}

/// 构造登录锁定的 `429` 响应。
fn login_locked(secs: u64) -> ApiError {
    ApiError::too_many(json!({
        "error": format!("登录失败次数过多，请 {secs}s 后再试"),
        "locked_for_secs": secs,
    }))
}

/// `POST /api/panel/logout`。
pub async fn logout(
    PanelAuth(token): PanelAuth,
    State(state): State<Arc<AppState>>,
) -> Json<Value> {
    state.sessions.revoke(&token);
    Json(json!({ "ok": true }))
}

/// `GET /api/panel/status`。
///
/// 字段面按目标 v0.8.2 实测（F-021 §6）。要点：
/// - `traffic_in_bytes` 目标恒为 0（S-BUG-01），本实现固定输出 0。
/// - `online_viewers` 只统计窗口内带播放 Token 的请求。
/// - `entry_exts` 是 `gid → ".m3u8" | ".mpd"` 的映射，不是固定两项。
pub async fn status(PanelAuth(_): PanelAuth, State(state): State<Arc<AppState>>) -> Json<Value> {
    let cfg = state.snapshot();
    let channels: usize = cfg.groups.iter().map(|group| group.channels.len()).sum();
    let disk = state.metrics.disk(&state.cache_dir);
    let (disk_total_mb, disk_free_mb) = crate::metrics::disk_space_mb(&state.cache_dir);
    let (net_rx_bytes, net_tx_bytes) = crate::metrics::net_bytes();
    // 分组模式分布：概览页的频道分布卡直接用，避免前端再拉整份分组。
    let mut group_modes: serde_json::Map<String, Value> = serde_json::Map::new();
    for group in &cfg.groups {
        let count = group_modes
            .entry(group.mode.clone())
            .or_insert_with(|| json!(0));
        *count = json!(count.as_u64().unwrap_or(0) + 1);
    }
    let mut channel_modes: serde_json::Map<String, Value> = serde_json::Map::new();
    for group in &cfg.groups {
        for channel in &group.channels {
            let mode = group.effective_mode(channel);
            let count = channel_modes
                .entry(mode.to_string())
                .or_insert_with(|| json!(0));
            *count = json!(count.as_u64().unwrap_or(0) + 1);
        }
    }
    let entry_exts: serde_json::Map<String, Value> = cfg
        .groups
        .iter()
        .map(|group| {
            let ext = if group.format == "mpd" {
                ".mpd"
            } else {
                ".m3u8"
            };
            (group.id.clone(), json!(ext))
        })
        .collect();

    Json(json!({
        "uptime_secs": state.uptime_secs(),
        "active_sessions": state.sessions.len(),
        "online_viewers": state.metrics.online(cfg.stats.online_window_secs),
        "group_count": cfg.groups.len(),
        "channel_count": channels,
        "version": state.version(),
        "mem_rss_mb": crate::metrics::rss_mb(),
        "cpu_seconds": crate::metrics::cpu_seconds(),
        "host_cpu_percent": state.metrics.host_cpu_percent(),
        "mem_total_mb": crate::metrics::mem_total_mb(),
        "load_avg": crate::metrics::load_avg(),
        "disk_cache_mb": disk.cache_mb,
        "recording_mb": disk.recording_mb,
        "disk_total_mb": disk_total_mb,
        "disk_free_mb": disk_free_mb,
        "host_net_rx_bytes": net_rx_bytes,
        "host_net_tx_bytes": net_tx_bytes,
        "group_modes": group_modes,
        "channel_modes": channel_modes,
        "low_resource_mode": cfg.server.low_resource_mode,
        // 目标没有对应配置键，固定 10。
        "poll_interval_secs": 10,
        // 目标缺陷：回源流量恒 0，不修（S-BUG-01）。
        "traffic_in_bytes": 0,
        "traffic_out_bytes": state.metrics.out_bytes(),
        // 整文件缓存未实现，计数恒 0；预算按配置换算。
        "whole_file_committed": 0,
        "whole_file_budget": crate::metrics::whole_file_budget(
            cfg.cache.dash.whole_file_budget_mb,
        ),
        "whole_file_peak": 0,
        "whole_file_hits": 0,
        "whole_file_fallbacks": 0,
        "entry_exts": entry_exts,
        "cpu_cores": crate::metrics::cpu_cores(),
        // 面板功能开关。侧栏按它渲染，中间件按它拦截接口。
        // 节目指南与频道热度复用已有配置，避免同一个功能两套开关。
        "features": {
            "recording": cfg.features.recording,
            "livestream": cfg.features.livestream,
            "logo": cfg.features.logo,
            "playlist": cfg.features.playlist,
            "assets": cfg.features.assets,
            "users": cfg.features.users,
            "epg": cfg.epg.enabled,
            "stats": cfg.stats.enabled,
        },
        // 以下为本实现附加字段，目标没有。便于本地面板排障。
        "name": "tv-buddy",
        "bind": cfg.server.bind,
        "log_level": cfg.server.log_level,
        "timezone_offset_hours": cfg.server.timezone_offset_hours,
        "cache_disk_path": cfg.cache.disk_path,
    }))
}

/// `GET /api/panel/config`——全量配置。
pub async fn get_config(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
) -> Json<Value> {
    let cfg = state.snapshot();
    Json(serde_json::to_value(&*cfg).unwrap_or(Value::Null))
}

/// `PUT /api/panel/config`——全量保存（S-CFG-01）。
pub async fn put_config(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let expected = body.get("revision").and_then(Value::as_u64);
    let mut config: config::Config = serde_json::from_value(body)
        .map_err(|err| ApiError::bad_request(format!("配置格式错误: {err}")))?;
    // 全量保存是管理员操作：模式或上游地址真正变化的频道转入手工来源。
    let previous = state.snapshot();
    crate::config::model::Config::mark_manual_mode_changes(&previous, &mut config);
    // 关闭质量校验、关闭安全阀或调整安全阀参数后，旧的暂停提示不再成立。
    let reset_guard = previous.quality.enabled != config.quality.enabled
        || previous.quality.guard_enabled != config.quality.guard_enabled
        || previous.quality.max_remove_ratio != config.quality.max_remove_ratio
        || previous.quality.min_remove_count != config.quality.min_remove_count;
    // 先校验原始输入。`normalize` 是安全网，不能把本应拒绝的组合静默修复。
    if let Err(err) = config::validate(&config) {
        return Err(ApiError::bad_request(format!("配置不合法: {err}")));
    }

    let revision = match state.save_config(config, expected).await {
        Ok(revision) => revision,
        Err(err) => {
            if let Some(stale) = err.downcast_ref::<config::StaleRevision>() {
                return Err(ApiError::conflict_body(json!({
                    "error": format!("配置已被更新，当前版本 {}", stale.0),
                    "code": "stale_revision",
                    "revision": stale.0,
                })));
            }
            return Err(ApiError::internal(format!("保存失败: {err}")));
        }
    };

    if reset_guard {
        let _ = state.quality_store.meta_set("guard_tripped_at", "");
        let _ = state
            .quality_store
            .meta_set(crate::quality::GUARD_TRIPPED_KIND, "");
        state.sources.clear_guard_pause();
    }
    cleanup_exempt_transitions(&state, &previous, &state.snapshot());

    tracing::info!("配置已保存并生效");
    Ok(Json(json!({ "ok": true, "revision": revision })))
}

/// 全量保存后清理「参与 → 免检」频道的旧结果与内存状态。
fn cleanup_exempt_transitions(
    state: &AppState,
    previous: &config::Config,
    current: &config::Config,
) {
    for group in &previous.groups {
        for channel in &group.channels {
            if crate::quality::exempt::channel(previous, group, channel).is_some() {
                continue;
            }
            let Some(new_group) = current.group(&group.id) else {
                continue;
            };
            let Some(new_channel) = new_group.channels.iter().find(|item| item.id == channel.id)
            else {
                continue;
            };
            if crate::quality::exempt::channel(current, new_group, new_channel).is_none() {
                continue;
            }
            state.quality.forget(&group.id, &channel.id);
            let key = if channel.source_id.is_empty() {
                format!("channel:{}/{}", group.id, channel.id)
            } else {
                format!("sync:{}:{}", channel.source_id, channel.source_key)
            };
            let _ = state.quality_store.delete(&key);
        }
    }
}

/// `POST /api/panel/reload`——从数据库重读配置。
///
/// 管理 CLI 直接改库后调用它生效。
pub async fn reload(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, ApiError> {
    match crate::reload::reload(&state).await {
        Ok(true) => Ok(Json(json!({ "ok": true }))),
        Ok(false) => Err(ApiError::internal("数据库里没有配置")),
        Err(error) => Err(ApiError::internal(format!("重载失败: {error:#}"))),
    }
}

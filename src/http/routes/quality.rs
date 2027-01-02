//! 质量校验接口：状态、结果、来源、规则、手动运行与预览。
//!
//! 契约见 [`docs/design/16-quality-admission-system.md`](../../../../docs/design/16-quality-admission-system.md)。

use std::{collections::HashMap, sync::Arc};

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use serde_json::{json, Value};

use crate::{
    config::model::{Channel, Group},
    http::{error::ApiError, ext::PanelAuth},
    quality::{
        admission::source_layer,
        queue::{ChildSnapshot, ParentSnapshot, SlotKey},
        rules::effective_rules,
        schedule::{
            enqueue_manual_run, measure_only_for, run_now, scope_exists, scope_has_active,
            ManualEnqueue, ManualRunError,
        },
        state::{
            current_run, run_state_from_snapshot, CurrentRun, RunError, RunMode, RunScope, RunState,
        },
        store::{QualityFilter, QualityResult},
    },
    state::AppState,
};

/// 旧范围字段长度上限（字符数）。保持旧行为。
const MAX_FIELD_CHARS: usize = 256;
/// 源分组与源频道范围字段长度上限（字符数）。
const MAX_SCOPE_FIELD_CHARS: usize = 512;

/// 手动校验请求。
#[derive(Debug, Clone, PartialEq)]
struct RunRequest {
    scope: RunScope,
    mode: RunMode,
    bypass_cache: bool,
}

fn clean_field(value: &str, name: &str) -> Result<String, ApiError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request(format!("字段 {name} 不能为空")));
    }
    if trimmed.contains('\0') {
        return Err(ApiError::bad_request(format!("字段 {name} 不能包含 NUL")));
    }
    if trimmed.chars().count() > MAX_FIELD_CHARS {
        return Err(ApiError::bad_request(format!(
            "字段 {name} 超过 {MAX_FIELD_CHARS} 字符"
        )));
    }
    Ok(trimmed.to_string())
}

/// 校验源分组与源频道范围字段：trim 后不得为空、含 NUL 或超过 512 字符。
fn validate_scope_field(label: &str, value: &str) -> Result<String, ApiError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request(format!("字段 {label} 不能为空")));
    }
    if trimmed.contains('\0') {
        return Err(ApiError::bad_request(format!("字段 {label} 不能包含 NUL")));
    }
    if trimmed.chars().count() > MAX_SCOPE_FIELD_CHARS {
        return Err(ApiError::bad_request(format!(
            "字段 {label} 超过 {MAX_SCOPE_FIELD_CHARS} 字符"
        )));
    }
    Ok(trimmed.to_string())
}

fn optional_string(body: &Value, name: &str) -> Result<Option<String>, ApiError> {
    match body.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => clean_field(raw, name).map(Some),
        Some(_) => Err(ApiError::bad_request(format!("字段 {name} 需为字符串"))),
    }
}

fn optional_scope_string(body: &Value, name: &str) -> Result<Option<String>, ApiError> {
    match body.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => validate_scope_field(name, raw).map(Some),
        Some(_) => Err(ApiError::bad_request(format!("字段 {name} 需为字符串"))),
    }
}

fn required_scope_field(body: &Value, scope: &str, name: &str) -> Result<String, ApiError> {
    optional_scope_string(body, name)?
        .ok_or_else(|| ApiError::bad_request(format!("scope={scope} 需要 {name}")))
}

fn reject_scope_field(body: &Value, scope: &str, name: &str) -> Result<(), ApiError> {
    if body.get(name).is_some() {
        return Err(ApiError::bad_request(format!(
            "scope={scope} 不得使用 {name}"
        )));
    }
    Ok(())
}

impl RunRequest {
    /// 从 JSON 请求体解析。`scope` 缺省为 `all`，`run_mode` 缺省为 `quick`，
    /// `bypass_cache` 缺省为 `true`。所有字段先 trim，空值、NUL 与超长返回 400。
    fn from_json(body: &Value) -> Result<Self, ApiError> {
        let scope_name = optional_string(body, "scope")?.unwrap_or_else(|| "all".to_string());
        let scope = match scope_name.as_str() {
            "all" | "source" | "group" | "channel" => {
                // 旧范围字段沿用原 256 字符上限与统一校验。
                let _ = optional_string(body, "source")?;
                let _ = optional_string(body, "group")?;
                let _ = optional_string(body, "key")?;
                match scope_name.as_str() {
                    "all" => RunScope::All,
                    "source" => RunScope::Source(required_id(body, "source")?),
                    "group" => RunScope::Group(required_id(body, "group")?),
                    _ => {
                        let id = required_id(body, "channel")?;
                        let Some((gid, cid)) = id.split_once('/') else {
                            return Err(ApiError::bad_request("scope=channel 的 id 需为 gid/cid"));
                        };
                        let gid = clean_field(gid, "id")?;
                        let cid = clean_field(cid, "id")?;
                        RunScope::Channel(gid, cid)
                    }
                }
            }
            "source_group" => {
                reject_scope_field(body, "source_group", "id")?;
                reject_scope_field(body, "source_group", "key")?;
                let source_id = required_scope_field(body, "source_group", "source")?;
                let name = required_scope_field(body, "source_group", "group")?;
                RunScope::UpstreamGroup { source_id, name }
            }
            "source_channel" => {
                reject_scope_field(body, "source_channel", "id")?;
                reject_scope_field(body, "source_channel", "group")?;
                let source_id = required_scope_field(body, "source_channel", "source")?;
                let key = required_scope_field(body, "source_channel", "key")?;
                RunScope::SourceKey { source_id, key }
            }
            other => return Err(ApiError::bad_request(format!("未知 scope: {other}"))),
        };
        let mode = match optional_string(body, "run_mode")?
            .as_deref()
            .unwrap_or("quick")
        {
            "quick" => RunMode::Quick,
            "full" => RunMode::Full,
            other => return Err(ApiError::bad_request(format!("未知 run_mode: {other}"))),
        };
        let bypass_cache = match body.get("bypass_cache") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(value)) => *value,
            Some(_) => return Err(ApiError::bad_request("bypass_cache 需为布尔值")),
        };
        Ok(Self {
            scope,
            mode,
            bypass_cache,
        })
    }
}

fn required_id(body: &Value, scope: &str) -> Result<String, ApiError> {
    optional_string(body, "id")?
        .ok_or_else(|| ApiError::bad_request(format!("scope={scope} 需要 id")))
}

/// 取消校验请求。`run_id` 可选；缺省取消当前活动或暂停的手动父运行。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CancelRequest {
    run_id: Option<String>,
}

impl CancelRequest {
    fn from_json(body: &Value) -> Result<Self, ApiError> {
        if body.is_null() {
            return Ok(Self::default());
        }
        let Some(object) = body.as_object() else {
            return Err(ApiError::bad_request("请求体需为 JSON 对象"));
        };
        if let Some(value) = object.get("run_id") {
            if !value.is_string() && !value.is_null() {
                return Err(ApiError::bad_request("字段 run_id 需为字符串"));
            }
        }
        let run_id = optional_string(body, "run_id")?;
        Ok(Self { run_id })
    }

    fn from_body(body: &[u8]) -> Result<Self, ApiError> {
        if body.iter().all(|byte| byte.is_ascii_whitespace()) {
            return Ok(Self::default());
        }
        let value: Value = serde_json::from_slice(body)
            .map_err(|_| ApiError::bad_request("请求体不是有效的 JSON"))?;
        Self::from_json(&value)
    }
}

fn run_state_label(run: &RunState) -> &str {
    if !run.phase.is_empty() {
        return &run.phase;
    }
    if run.cancelled {
        "cancelled"
    } else if run.finished {
        "done"
    } else if run.tested == 0 {
        "queued"
    } else {
        "probing"
    }
}

fn legacy_run_state(run: &RunState) -> &'static str {
    if run.cancelled || run.phase == "cancelled" {
        "cancelled"
    } else if run.phase == "failed" || run.error.is_some() {
        "failed"
    } else if !run.finished {
        if run.phase == "queued" || (run.phase.is_empty() && run.tested == 0) {
            "queued"
        } else {
            "active"
        }
    } else if run.paused_by_guard || run.phase == "paused_by_guard" {
        "paused"
    } else {
        "done"
    }
}

fn run_json(run: &RunState) -> Value {
    json!({
        "run_id": run.run_id,
        "trigger": run.trigger,
        "phase": run.phase,
        "started_at": run.started_at,
        "total": run.total,
        "tested": run.tested,
        "valid": run.valid,
        "admitted": run.admitted,
        "removed": run.removed,
        "rejected": run.rejected,
        "skipped": run.skipped,
        "hidden": run.hidden,
        "bytes": run.bytes,
        "cancelled": run.cancelled,
        "finished": run.finished,
        "paused_by_guard": run.paused_by_guard,
        "measure_only": run.measure_only,
        "truncated": run.truncated,
        "remaining": run.remaining,
        "truncate_reason": run.truncate_reason,
        "status": run_state_label(run),
        "error": run.error,
        "state": legacy_run_state(run),
        "children": [],
        "queue_position": 0,
        "queued_secs": 0,
        "real_probes": 0,
        "cache_reused": 0,
        "host_reused": 0,
    })
}

fn slot_label(slot: &SlotKey) -> String {
    match slot {
        SlotKey::Source(source_id) => format!("source:{source_id}"),
        SlotKey::ManualChannel { gid, cid } => format!("manual:{gid}/{cid}"),
    }
}

fn children_json(children: &[ChildSnapshot]) -> Vec<Value> {
    children
        .iter()
        .map(|child| {
            json!({
                "slot": slot_label(&child.slot),
                "state": child.state.as_str(),
                "task_id": child.task_id,
            })
        })
        .collect()
}

fn snapshot_json(snapshot: &ParentSnapshot) -> Value {
    let run = run_state_from_snapshot(snapshot);
    let mut body = run_json(&run);
    if let Some(object) = body.as_object_mut() {
        object.insert("state".into(), json!(snapshot.state.as_str()));
        object.insert("children".into(), json!(children_json(&snapshot.children)));
        object.insert("queue_position".into(), json!(snapshot.queue_position));
        object.insert("queued_secs".into(), json!(snapshot.queued_secs));
        object.insert("real_probes".into(), json!(snapshot.stats.real_probes));
        object.insert("cache_reused".into(), json!(snapshot.stats.cache_reused));
        object.insert("host_reused".into(), json!(snapshot.stats.host_reused));
    }
    body
}

/// 手动检测入队响应。
///
/// 接口 `queued` 为前方等待数，0 表示立即作为活动运行。
/// `ManualEnqueue.queued` 只统计排队中的手动运行，不含活动父运行；
/// 因此非活动时把活动父运行计入（`queued + 1`，等同于 `position`）。
fn manual_run_response(enqueued: &ManualEnqueue) -> Value {
    let queued = if enqueued.position == 0 {
        0
    } else {
        enqueued.queued + 1
    };
    json!({
        "ok": true,
        "run_id": enqueued.run_id,
        "queued": queued,
        "position": enqueued.position,
        "parent_run_id": enqueued.parent_run_id,
        "measure_only": enqueued.measure_only,
        "bypass_cache": enqueued.bypass_cache,
    })
}

/// 周期校验触发的安全阀是否仍然有效。
///
/// `guard_tripped_kind` 是唯一判据。旧版本没有该键，升级后旧提示不显示。
fn quality_guard_tripped(state: &AppState) -> bool {
    state
        .quality_store
        .meta_get(crate::quality::GUARD_TRIPPED_KIND)
        .ok()
        .flatten()
        .is_some_and(|value| value == crate::quality::GUARD_TRIPPED_QUALITY)
}

/// 构造质量校验状态 JSON。`ready` 为 ffprobe 是否可用。
fn status_json(state: &AppState, ready: bool) -> Value {
    let config = state.snapshot();
    let now = crate::schedule::now_epoch();
    state.quality_queue.prune_terminal_runs(now);
    let current = current_run(
        Some(state.quality_queue.as_ref()),
        state.quality.legacy_run_status(),
        now,
    );
    let running = match &current {
        Some(CurrentRun::Queue(snapshot)) => !snapshot.state.is_terminal(),
        Some(CurrentRun::Legacy(run)) => !run.finished,
        None => false,
    };
    let run_value = match &current {
        Some(CurrentRun::Queue(snapshot)) => snapshot_json(snapshot),
        Some(CurrentRun::Legacy(run)) => run_json(run),
        None => Value::Null,
    };
    let counts = state
        .quality_store
        .counts(now.saturating_sub(7 * 86_400))
        .unwrap_or_default();
    let next_run_at = state
        .quality_store
        .meta_get("next_run_at")
        .ok()
        .flatten()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    let statuses = state.sources.statuses();
    let source_errors: Vec<Value> = config
        .playlist
        .sources
        .iter()
        .filter(|source| source.mode == "sync" && source.enabled)
        .filter_map(|source| {
            let error = statuses.get(&source.id)?.error.as_ref()?;
            Some(json!({ "id": source.id, "name": source.name, "error": error }))
        })
        .collect();
    // 同步门控的暂停记在源状态。周期校验的触发记在 quality_meta。
    let sync_guard_paused = config
        .playlist
        .sources
        .iter()
        .filter(|source| source.mode == "sync" && source.enabled)
        .any(|source| {
            statuses
                .get(&source.id)
                .is_some_and(|status| status.gate_paused && status.gate_pause_reason == "guard")
        });
    // 关闭质量校验或安全阀后，旧触发记录不再提示。
    let quality_tripped =
        config.quality.enabled && config.quality.guard_enabled && quality_guard_tripped(state);
    let sync_tripped = config.quality.enabled && config.quality.guard_enabled && sync_guard_paused;
    let tripped = quality_tripped || sync_tripped;
    json!({
        "enabled": config.quality.enabled,
        "quality_enabled": config.quality.enabled,
        "running": running,
        "run": run_value,
        "schedule": {
            "mode": config.quality.schedule,
            "interval_hours": config.quality.interval_hours,
            "cron": config.quality.cron,
            "daily_times": config.quality.daily_times,
            "next_run_at": next_run_at,
        },
        "counts": {
            "admitted": counts.admitted,
            "removed_7d": counts.removed_7d,
            "probe_errors_7d": counts.probe_errors_7d,
            "exempt": exempt_count(&config),
            "sources": config.playlist.sources.iter().filter(|source| source.mode == "sync").count(),
        },
        "cache": state.probe_cache.stats(),
        "source_errors": source_errors,
        "ffprobe": {
            "installed": ready,
            "enabled": config.quality.ffprobe,
            "ready": config.quality.ffprobe && ready,
            "note": if ready {
                ""
            } else {
                "未安装 ffprobe；分辨率识别不可用"
            },
        },
        "guard": {
            "enabled": config.quality.guard_enabled,
            "max_remove_ratio": config.quality.max_remove_ratio,
            "min_remove_count": config.quality.min_remove_count,
            "tripped": tripped,
            "quality_tripped": quality_tripped,
            "sync_tripped": sync_tripped,
        },
    })
}

/// `GET /api/panel/quality/status`。
pub async fn status(PanelAuth(_): PanelAuth, State(state): State<Arc<AppState>>) -> Json<Value> {
    // 只检测一次。ffprobe 相关字段共用同一结果。
    let ready = state.ffprobe_ready().await;
    Json(status_json(&state, ready))
}

/// 结果查询参数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ResultsQuery {
    filter: QualityFilter,
}

impl ResultsQuery {
    fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        let mut filter = QualityFilter::default();
        for (key, value) in pairs {
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            match *key {
                "source_id" => filter.source_id = Some(value.into()),
                "gid" => filter.gid = Some(value.into()),
                "cid" => filter.cid = Some(value.into()),
                "action" => filter.action = Some(value.into()),
                "reason" => filter.reason = Some(value.into()),
                "q" => filter.q = Some(value.into()),
                "limit" => filter.limit = value.parse().unwrap_or(0),
                "offset" => filter.offset = value.parse().unwrap_or(0),
                _ => {}
            }
        }
        if filter.limit == 0 {
            filter.limit = 50;
        }
        Self { filter }
    }
}

pub(crate) fn result_json(item: &QualityResult) -> Value {
    let resolution = match (item.width, item.height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => format!("{width}x{height}"),
        _ => String::new(),
    };
    json!({
        "key": item.key,
        "scope": item.scope,
        "source_id": item.source_id,
        "source_key": item.source_key,
        "gid": item.gid,
        "cid": item.cid,
        "name": item.name,
        "target_group": item.target_group,
        "url_hash": item.url_hash,
        "url": item.url,
        "action": item.action,
        "reason": item.reason,
        "ok": item.ok,
        "delay_ms": item.delay_ms,
        "speed_mib": item.speed_kib.map(|speed| (f64::from(speed) / 1024.0 * 100.0).round() / 100.0),
        "resolution": resolution,
        "http_status": item.http_status,
        "checked_at": item.checked_at,
        "measured_at": item.measured_at,
        "cached": item.cached,
        "attempts": item.attempts,
        "source_generation": item.source_generation,
        "guard_scope": item.guard_scope,
        "next_check_at": item.next_check_at,
        "first_fail_at": item.first_fail_at,
        "rule_hash": item.rule_hash,
        "run_id": item.run_id,
    })
}

/// 附带当前频道是否跟随来源的结果 JSON。
fn result_json_with_sync_follow(item: &QualityResult, config: &crate::config::Config) -> Value {
    let mut body = result_json(item);
    if let Some(channel) = config
        .group(&item.gid)
        .and_then(|group| group.channels.iter().find(|channel| channel.id == item.cid))
    {
        body["sync_follow"] = json!(channel.sync_follow);
    }
    body
}

/// `GET /api/panel/quality/results`。
pub async fn results(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
    let pairs: Vec<(&str, &str)> = query
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let query = ResultsQuery::from_pairs(&pairs);
    let config = state.snapshot();
    match state.quality_store.list(&query.filter) {
        Ok((total, items)) => {
            let last_run_id = state
                .quality_store
                .meta_get("last_run_id")
                .ok()
                .flatten()
                .unwrap_or_default();
            Json(json!({
                "total": total,
                "last_run_id": last_run_id,
                "items": items
                    .iter()
                    .map(|item| result_json_with_sync_follow(item, &config))
                    .collect::<Vec<_>>(),
            }))
        }
        Err(_) => Json(json!({ "total": 0, "last_run_id": "", "items": [] })),
    }
}

/// `GET /api/panel/quality/sources`。
pub async fn sources(PanelAuth(_): PanelAuth, State(state): State<Arc<AppState>>) -> Json<Value> {
    let config = state.snapshot();
    let statuses = state.sources.statuses();
    let items: Vec<Value> = config
        .playlist
        .sources
        .iter()
        .filter(|source| source.mode == "sync")
        .map(|source| {
            let status = statuses.get(&source.id).cloned().unwrap_or_default();
            json!({
                "id": source.id,
                "name": source.name,
                "enabled": source.enabled,
                "channels": config
                    .groups
                    .iter()
                    .flat_map(|group| group.channels.iter())
                    .filter(|channel| channel.source_id == source.id)
                    .count(),
                "gate_enabled": source.quality.as_ref().and_then(|quality| quality.enabled).unwrap_or(true),
                "phase": status.gate_phase,
                "error": status.error,
                "tested": status.gate_tested,
                "admitted": status.gate_admitted,
                "rejected": status.gate_rejected,
                "removed": status.gate_removed,
                "paused": status.gate_paused,
                "pause_reason": status.gate_pause_reason,
                "truncated": status.gate_truncated,
                "cursor": status.gate_cursor,
                "remaining": status.gate_remaining,
                "last_at": status.gate_last_at,
            })
        })
        .collect();
    Json(json!({ "items": items }))
}

/// `GET /api/panel/quality/effective`。
pub async fn effective(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let config = state.snapshot();
    let value = effective_value(
        &config,
        query.get("gid").map(String::as_str),
        query.get("cid").map(String::as_str),
    );
    Ok(Json(value))
}

/// 生效质量设置 JSON。供 `/quality/effective` 与频道详情共用。
pub(crate) fn effective_value(
    config: &crate::config::Config,
    gid: Option<&str>,
    cid: Option<&str>,
) -> Value {
    let group = gid.and_then(|gid| config.group(gid));
    let channel = group.and_then(|group| {
        cid.and_then(|cid| group.channels.iter().find(|channel| channel.id == cid))
    });

    let (group, channel, exempt) = match (group, channel) {
        (Some(group), Some(channel)) => (
            group,
            channel.clone(),
            crate::quality::exempt::channel(config, group, channel).map(|layer| layer.as_str()),
        ),
        (Some(group), None) => {
            let source_id = if group.source_id.is_empty() {
                "\u{0}group".to_string()
            } else {
                group.source_id.clone()
            };
            (
                group,
                Channel {
                    source_id,
                    ..Channel::default()
                },
                None,
            )
        }
        (None, _) => (
            &Group::default(),
            Channel {
                source_id: "\u{0}global".into(),
                ..Channel::default()
            },
            None,
        ),
    };
    let mut rules = effective_rules(config, group, &channel);
    let mut layer = source_layer(config, group, &channel);
    // 只有 gid 时只报告分组层结论。合成频道不能套用源级免检，
    // 否则会把「组继承源免检」说成组本身的结论。
    if gid.is_some() && cid.is_none() {
        if let Some(real_group) = gid.and_then(|gid| config.group(gid)) {
            rules.enabled = config.quality.enabled
                && real_group
                    .quality
                    .as_ref()
                    .and_then(|quality| quality.enabled)
                    .unwrap_or(true);
            layer = if real_group.quality.is_some() {
                "group"
            } else {
                "global"
            };
        }
    }
    json!({
        "rules": {
            "enabled": rules.enabled,
            "min_speed_mib": rules.min_speed_mib,
            "fallback_speed_mib": rules.fallback_speed_mib,
            "max_delay_ms": rules.max_delay_ms,
            "min_resolution_px": rules.min_resolution_px,
            "max_resolution_px": rules.max_resolution_px,
            "host_cache": rules.host_cache,
        },
        "source_layer": layer,
        "exempt": exempt.map(|_| true),
        "exempt_layer": exempt,
    })
}

/// 免检频道的统计口径与 `exemptions` 一致：跳过归档组。
fn exempt_count(config: &crate::config::Config) -> usize {
    config
        .groups
        .iter()
        .filter(|group| group.access != "archived")
        .flat_map(|group| {
            group
                .channels
                .iter()
                .filter(|channel| crate::quality::exempt::channel(config, group, channel).is_some())
        })
        .count()
}

/// `GET /api/panel/quality/exemptions`——当前免检频道。
pub async fn exemptions(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, ApiError> {
    let config = state.snapshot();
    let cfg: &crate::config::Config = &config;
    let items: Vec<Value> = config
        .groups
        .iter()
        .filter(|group| group.access != "archived")
        .flat_map(|group| {
            group.channels.iter().filter_map(move |channel| {
                crate::quality::exempt::channel(cfg, group, channel).map(|layer| {
                    json!({
                        "gid": group.id,
                        "cid": channel.id,
                        "layer": layer.as_str(),
                    })
                })
            })
        })
        .collect();
    Ok(Json(json!({ "items": items })))
}

/// `POST /api/panel/quality/run`。
pub async fn run(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let request = RunRequest::from_json(&body)?;
    match enqueue_manual_run(&state, request.scope.clone(), request.bypass_cache) {
        Ok(enqueued) => Ok((StatusCode::ACCEPTED, Json(manual_run_response(&enqueued)))),
        Err(ManualRunError::QueueDisabled) => legacy_run(&state, request).await,
        Err(ManualRunError::InvalidScope) => Err(ApiError::bad_request("范围内没有可校验的频道")),
        Err(ManualRunError::ScopeMissing) => Err(ApiError::not_found("范围内没有可校验的频道")),
        Err(ManualRunError::Disabled) => Err(ApiError::bad_request("质量校验未启用")),
        Err(ManualRunError::NoActive) => Err(ApiError::bad_request("范围内频道已全部免检")),
    }
}

/// 回滚路径（`queue_enabled=false`）沿用旧同步运行入口。
async fn legacy_run(
    state: &Arc<AppState>,
    request: RunRequest,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let config = state.snapshot();
    if !scope_exists(&config, &state.task_store, &request.scope) {
        return Err(ApiError::bad_request("范围内没有可校验的频道"));
    }
    if !scope_has_active(&config, &state.task_store, &request.scope) {
        return Err(ApiError::bad_request("范围内频道已全部免检"));
    }
    let measure_only = measure_only_for(&config);
    match run_now(state.clone(), request.scope, request.mode).await {
        Ok((run_id, queued)) => {
            let parent_run_id = run_id.clone();
            Ok((
                StatusCode::ACCEPTED,
                Json(json!({
                    "ok": true,
                    "run_id": run_id,
                    "queued": queued,
                    "position": 0,
                    "parent_run_id": parent_run_id,
                    "measure_only": measure_only,
                    "bypass_cache": request.bypass_cache,
                })),
            ))
        }
        Err(RunError::Busy) => Err(ApiError::conflict_code("run_active", "已有质量校验在运行")),
        Err(RunError::Disabled) => Err(ApiError::bad_request("质量校验未启用")),
        Err(RunError::InvalidScope) => Err(ApiError::bad_request("范围内没有可校验的频道")),
    }
}

fn run_status_json(state: &AppState, run_id: &str, now: i64) -> Result<Value, ApiError> {
    state.quality_queue.prune_terminal_runs(now);
    if let Some(snapshot) = state.quality_queue.parent_snapshot(run_id, now) {
        return Ok(snapshot_json(&snapshot));
    }
    state
        .quality
        .legacy_run_status()
        .filter(|run| run.run_id == run_id)
        .map(|run| run_json(&run))
        .ok_or_else(|| ApiError::not_found("未找到该次校验"))
}

/// `GET /api/panel/quality/runs/:run_id`。
pub async fn run_status(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let now = crate::schedule::now_epoch();
    run_status_json(&state, &run_id, now).map(Json)
}

/// 取消父运行。调用方不得先持有 `admission_lock`。
async fn cancel_runs(
    state: &Arc<AppState>,
    request: &CancelRequest,
    now: i64,
) -> (Vec<String>, bool) {
    let cancelled = {
        let _guard = state.admission_lock.lock().await;
        state
            .quality_queue
            .cancel_parent(request.run_id.as_deref(), now)
    };
    let mut cancelled_ids = cancelled.unwrap_or_default();
    let mut running = !cancelled_ids.is_empty();
    if cancelled_ids.is_empty() {
        let legacy_run = state.quality.legacy_run_status().filter(|run| {
            !run.finished
                && request
                    .run_id
                    .as_deref()
                    .is_none_or(|run_id| run.run_id == run_id)
        });
        if let Some(run) = legacy_run {
            state.quality.cancel_run();
            cancelled_ids.push(run.run_id);
            running = true;
        }
    }
    (cancelled_ids, running)
}

/// `POST /api/panel/quality/cancel`。请求体可选 `{ "run_id": "..." }`。
pub async fn cancel(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let request = CancelRequest::from_body(&body)?;
    let now = crate::schedule::now_epoch();
    let (cancelled, running) = cancel_runs(&state, &request, now).await;
    Ok(Json(json!({
        "ok": true,
        "running": running,
        "cancelled": cancelled,
    })))
}

/// `POST /api/panel/quality/preview`。按最近结果预览将移出的频道。不写状态。
pub async fn preview(PanelAuth(_): PanelAuth, State(state): State<Arc<AppState>>) -> Json<Value> {
    let config = state.snapshot();
    let filter = QualityFilter {
        limit: 500,
        ..QualityFilter::default()
    };
    let items = state
        .quality_store
        .list(&filter)
        .map(|(_, items)| items)
        .unwrap_or_default();
    let mut would_remove = Vec::new();
    for item in items {
        if item.ok || item.reason == "probe_error" {
            continue;
        }
        if !matches!(item.action.as_str(), "admitted" | "removal_paused") {
            continue;
        }
        let Some(group) = config.group(&item.gid) else {
            continue;
        };
        let Some(channel) = group.channels.iter().find(|channel| channel.id == item.cid) else {
            continue;
        };
        let source_enabled = config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == item.source_id)
            .is_none_or(|source| source.enabled);
        if source_enabled && effective_rules(&config, group, channel).enabled {
            would_remove.push(result_json(&item));
        }
    }
    let total = would_remove.len();
    Json(json!({ "would_remove": would_remove, "total": total }))
}

/// 调度预览请求。
#[derive(Debug, Clone, PartialEq)]
struct SchedulePreviewRequest {
    mode: String,
    interval_hours: u64,
    cron: String,
    daily_times: Vec<String>,
}

impl SchedulePreviewRequest {
    fn from_json(body: &Value) -> Result<Self, ApiError> {
        let mode = body
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("interval")
            .to_string();
        if mode != "interval" && mode != "cron" && mode != "daily" {
            return Err(ApiError::bad_request("mode 只能是 interval、cron 或 daily"));
        }
        let interval_hours = body
            .get("interval_hours")
            .and_then(Value::as_u64)
            .unwrap_or(6);
        let cron = body
            .get("cron")
            .and_then(Value::as_str)
            .unwrap_or("0 */6 * * *")
            .to_string();
        if mode == "cron" && crate::cron::parse_cron(&cron).is_err() {
            return Err(ApiError::bad_request("cron 不是有效的 5 段表达式"));
        }
        let daily_times = match body.get("daily_times") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => {
                let mut times = Vec::with_capacity(items.len());
                for item in items {
                    let Some(text) = item.as_str() else {
                        return Err(ApiError::bad_request("daily_times 只能包含字符串"));
                    };
                    times.push(text.trim().to_string());
                }
                times
            }
            Some(_) => return Err(ApiError::bad_request("daily_times 必须是数组")),
        };
        if mode == "daily" && !crate::config::valid_daily_times(&daily_times) {
            return Err(ApiError::bad_request(
                "daily_times 必须是 HH:MM，且 1–24 个",
            ));
        }
        Ok(Self {
            mode,
            interval_hours,
            cron,
            daily_times,
        })
    }
}

/// `POST /api/panel/quality/schedule/preview`。
pub async fn schedule_preview(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let request = SchedulePreviewRequest::from_json(&body)?;
    let config = state.snapshot();
    let now = crate::schedule::now_epoch();
    let offset = config.server.timezone_offset_hours as i64;
    let times = match request.mode.as_str() {
        "cron" => crate::cron::cron_preview(&request.cron, now, offset, 3)
            .map_err(|error| ApiError::bad_request(format!("{error:#}")))?,
        "daily" => {
            let minutes = crate::quality::schedule::daily_minutes(&request.daily_times);
            let mut out = Vec::with_capacity(3);
            let mut cursor = now.max(0) as u64;
            for _ in 0..3 {
                let next = crate::subscription::next_daily_after(
                    cursor,
                    config.server.timezone_offset_hours,
                    &minutes,
                );
                out.push(next as i64);
                cursor = next;
            }
            out
        }
        _ => (1..=3)
            .map(|index| now + (request.interval_hours * index) as i64 * 3_600)
            .collect(),
    };
    Ok(Json(json!({ "times": times })))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

    use crate::{
        config::model::{Channel, Config, Group, PlaylistSource},
        quality::{
            engine::RunTrigger,
            queue::{
                CancelFlag, ChildSnapshot, ChildState, ChildTaskState, ParentKind, ParentRun,
                ParentSnapshot, ParentState, QualityQueue, SlotKey, Task, TaskKind, TaskStats,
            },
        },
        state::AppState,
    };

    use super::*;

    struct RouteFixture {
        state: Arc<AppState>,
        dir: PathBuf,
    }

    impl RouteFixture {
        fn new(config: Config) -> Self {
            let dir =
                std::env::temp_dir().join(format!("tvb-quality-routes-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("建临时目录");
            let mut config = config;
            config.cache.disk_path = dir.join("cache").to_string_lossy().into_owned();
            let state = Arc::new(
                AppState::new(
                    dir.join("tvb.db"),
                    config,
                    Arc::new(crate::logging::RingBuffer::default()),
                )
                .expect("创建测试状态"),
            );
            Self { state, dir }
        }
    }

    impl Drop for RouteFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn quality_config() -> Config {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.queue_enabled = true;
        config
    }

    fn sync_source(id: &str) -> PlaylistSource {
        PlaylistSource {
            id: id.into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        }
    }

    fn sync_channel(id: &str, source_id: &str, source_key: &str, url: &str) -> Channel {
        Channel {
            id: id.into(),
            name: id.into(),
            url: url.into(),
            source_id: source_id.into(),
            source_key: source_key.into(),
            sync_follow: true,
            ..Channel::default()
        }
    }

    fn group(id: &str, channels: Vec<Channel>) -> Group {
        Group {
            id: id.into(),
            name: id.into(),
            channels,
            ..Group::default()
        }
    }

    fn parent_run(
        run_id: &str,
        kind: ParentKind,
        trigger: RunTrigger,
        scope: RunScope,
        slots: &[SlotKey],
        now: i64,
    ) -> ParentRun {
        let mut children = BTreeMap::new();
        for slot in slots {
            children.insert(
                slot.clone(),
                ChildState {
                    task_id: None,
                    state: ChildTaskState::Pending,
                    samples: Vec::new(),
                    retries: 0,
                    stats: TaskStats::default(),
                },
            );
        }
        let manual = kind == ParentKind::Manual;
        ParentRun {
            run_id: run_id.into(),
            trigger,
            scope,
            kind,
            state: ParentState::Queued,
            cancel: CancelFlag::new(),
            created_at: now,
            started_at: None,
            finished_at: None,
            children,
            stats: TaskStats::default(),
            bypass_cache: manual,
            include_not_due: manual,
            measure_only: false,
        }
    }

    fn finish_terminal(queue: &QualityQueue, run_id: &str, finished_at: i64) {
        let parent = parent_run(
            run_id,
            ParentKind::Periodic,
            RunTrigger::Schedule,
            RunScope::All,
            &[],
            finished_at,
        );
        queue.register_parent(parent, Vec::new(), finished_at);
        assert!(queue.finish_parent(run_id, ParentState::Done, TaskStats::default(), finished_at,));
    }

    #[test]
    fn run_request_parses_scope_and_mode() {
        let body = serde_json::json!({ "scope": "channel", "id": "g1/c1", "run_mode": "quick" });
        let request = RunRequest::from_json(&body).expect("parse");
        assert_eq!(request.scope, RunScope::Channel("g1".into(), "c1".into()));
        assert_eq!(request.mode, RunMode::Quick);
    }

    #[test]
    fn run_request_rejects_missing_id() {
        let body = serde_json::json!({ "scope": "group" });
        assert!(RunRequest::from_json(&body).is_err());
    }

    #[test]
    fn results_query_parses_filters_and_default_limit() {
        let query = ResultsQuery::from_pairs(&[
            ("source_id", "s1"),
            ("action", "removed"),
            ("limit", "50"),
            ("offset", "100"),
        ]);
        assert_eq!(query.filter.source_id.as_deref(), Some("s1"));
        assert_eq!(query.filter.action.as_deref(), Some("removed"));
        assert_eq!(query.filter.limit, 50);
        assert_eq!(query.filter.offset, 100);

        let empty = ResultsQuery::from_pairs(&[]);
        assert_eq!(empty.filter.limit, 50);
    }

    #[test]
    fn schedule_preview_rejects_bad_cron() {
        let body = serde_json::json!({ "mode": "cron", "cron": "bad" });
        assert!(SchedulePreviewRequest::from_json(&body).is_err());
    }

    #[test]
    fn schedule_preview_accepts_daily_times() {
        let body = serde_json::json!({ "mode": "daily", "daily_times": ["03:30", "18:00"] });
        let request = SchedulePreviewRequest::from_json(&body).expect("parse");
        assert_eq!(request.mode, "daily");
        assert_eq!(request.daily_times, vec!["03:30", "18:00"]);
    }

    #[test]
    fn schedule_preview_rejects_bad_daily_times() {
        let empty = serde_json::json!({ "mode": "daily", "daily_times": [] });
        assert!(SchedulePreviewRequest::from_json(&empty).is_err());
        let missing = serde_json::json!({ "mode": "daily" });
        assert!(SchedulePreviewRequest::from_json(&missing).is_err());
        let bad = serde_json::json!({ "mode": "daily", "daily_times": ["3:30"] });
        assert!(SchedulePreviewRequest::from_json(&bad).is_err());
    }

    #[test]
    fn status_exposes_daily_schedule_times() {
        let mut config = quality_config();
        config.quality.schedule = "daily".into();
        config.quality.daily_times = vec!["03:30".into(), "18:00".into()];
        let fixture = RouteFixture::new(config);
        let body = status_json(&fixture.state, false);
        assert_eq!(body["schedule"]["mode"], "daily");
        assert_eq!(
            body["schedule"]["daily_times"],
            serde_json::json!(["03:30", "18:00"])
        );
    }

    #[test]
    fn run_json_reports_derived_status() {
        let mut run = RunState {
            run_id: "q-1".into(),
            trigger: "manual".into(),
            phase: "queued".into(),
            started_at: 1,
            total: 3,
            tested: 0,
            valid: 0,
            admitted: 0,
            removed: 0,
            rejected: 0,
            skipped: 0,
            hidden: 0,
            bytes: 0,
            cancelled: false,
            finished: false,
            paused_by_guard: false,
            measure_only: false,
            truncated: false,
            remaining: 0,
            truncate_reason: String::new(),
            error: None,
        };
        assert_eq!(run_json(&run)["status"], "queued");
        run.phase = "probing".into();
        run.tested = 1;
        assert_eq!(run_json(&run)["status"], "probing");
        run.phase = "done".into();
        run.finished = true;
        assert_eq!(run_json(&run)["status"], "done");
        run.phase = "truncated".into();
        run.truncated = true;
        run.remaining = 5;
        run.truncate_reason = "budget".into();
        let body = run_json(&run);
        assert_eq!(body["status"], "truncated");
        assert_eq!(body["truncated"], true);
        assert_eq!(body["remaining"], 5);
        assert_eq!(body["truncate_reason"], "budget");
    }

    #[test]
    fn run_request_bypass_cache_defaults_true_and_scope_fields_parse() {
        let request =
            RunRequest::from_json(&serde_json::json!({ "scope": "source", "id": " s1 " }))
                .expect("parse");
        assert_eq!(request.scope, RunScope::Source("s1".into()));
        assert_eq!(request.mode, RunMode::Quick);
        assert!(request.bypass_cache, "缺省绕过缓存");

        let request = RunRequest::from_json(&serde_json::json!({
            "scope": "channel",
            "id": " g1/c1 ",
            "run_mode": "full",
            "bypass_cache": false,
        }))
        .expect("parse");
        assert_eq!(request.scope, RunScope::Channel("g1".into(), "c1".into()));
        assert_eq!(request.mode, RunMode::Full);
        assert!(!request.bypass_cache);

        let request = RunRequest::from_json(&serde_json::json!({ "scope": "group", "id": "g1" }))
            .expect("parse");
        assert_eq!(request.scope, RunScope::Group("g1".into()));
        assert!(request.bypass_cache);

        let request = RunRequest::from_json(&serde_json::json!({ "scope": "all" })).expect("parse");
        assert_eq!(request.scope, RunScope::All);
        assert!(request.bypass_cache);
    }

    #[test]
    fn run_request_rejects_empty_nul_and_overlong_fields() {
        assert!(
            RunRequest::from_json(&serde_json::json!({ "scope": "source", "id": "   " })).is_err(),
            "空字段"
        );
        assert!(
            RunRequest::from_json(&serde_json::json!({ "scope": "source", "id": "s\u{0}1" }))
                .is_err(),
            "NUL 字段"
        );
        let overlong = "a".repeat(257);
        assert!(
            RunRequest::from_json(&serde_json::json!({ "scope": "source", "id": overlong }))
                .is_err(),
            "超长字段"
        );
        let limit = "a".repeat(256);
        assert!(
            RunRequest::from_json(&serde_json::json!({ "scope": "source", "id": limit })).is_ok(),
            "上限内字段合法"
        );
        assert!(
            RunRequest::from_json(&serde_json::json!({
                "scope": "all",
                "bypass_cache": "no",
            }))
            .is_err(),
            "bypass_cache 需为布尔值"
        );
    }

    #[test]
    fn parse_source_group_and_source_channel_requests() {
        let request = RunRequest::from_json(&serde_json::json!({
            "scope": "source_group",
            "source": " s1 ",
            "group": " 新闻 ",
        }))
        .expect("解析源分组请求");
        assert_eq!(
            request.scope,
            RunScope::UpstreamGroup {
                source_id: "s1".into(),
                name: "新闻".into(),
            }
        );
        assert_eq!(request.mode, RunMode::Quick);
        assert!(request.bypass_cache);

        let request = RunRequest::from_json(&serde_json::json!({
            "scope": "source_channel",
            "source": " s1 ",
            "key": " k1 ",
            "bypass_cache": false,
        }))
        .expect("解析源频道请求");
        assert_eq!(
            request.scope,
            RunScope::SourceKey {
                source_id: "s1".into(),
                key: "k1".into(),
            }
        );
        assert_eq!(request.mode, RunMode::Quick);
        assert!(!request.bypass_cache);
    }

    #[test]
    fn parse_rejects_mixed_or_invalid_scope_fields() {
        for body in [
            serde_json::json!({
                "scope": "source_group",
                "source": "s1",
                "group": "新闻",
                "id": "g1",
            }),
            serde_json::json!({
                "scope": "source_group",
                "source": "s1",
                "group": "新闻",
                "key": "k1",
            }),
            serde_json::json!({
                "scope": "source_group",
                "source": "s1",
            }),
            serde_json::json!({
                "scope": "source_group",
                "group": "新闻",
            }),
            serde_json::json!({
                "scope": "source_channel",
                "source": "s1",
                "key": "k1",
                "id": "g1",
            }),
            serde_json::json!({
                "scope": "source_channel",
                "source": "s1",
                "key": "k1",
                "group": "新闻",
            }),
            serde_json::json!({
                "scope": "source_channel",
                "source": "s1",
            }),
            serde_json::json!({
                "scope": "source_channel",
                "key": "k1",
            }),
        ] {
            assert!(
                RunRequest::from_json(&body).is_err(),
                "混用或缺少必填字段应返回 400: {body}"
            );
        }

        for body in [
            serde_json::json!({ "scope": "source_group", "source": " ", "group": "新闻" }),
            serde_json::json!({ "scope": "source_group", "source": "s1", "group": "  " }),
            serde_json::json!({ "scope": "source_group", "source": "s\u{0}1", "group": "新闻" }),
            serde_json::json!({ "scope": "source_group", "source": "s1", "group": "新\u{0}闻" }),
            serde_json::json!({ "scope": "source_channel", "source": "s1", "key": " " }),
            serde_json::json!({ "scope": "source_channel", "source": "s1", "key": "k\u{0}1" }),
            serde_json::json!({ "scope": "source_channel", "source": 1, "key": "k1" }),
            serde_json::json!({
                "scope": "source_group",
                "source": "s".repeat(513),
                "group": "新闻",
            }),
            serde_json::json!({
                "scope": "source_group",
                "source": "s1",
                "group": "新".repeat(513),
            }),
            serde_json::json!({
                "scope": "source_channel",
                "source": "s1",
                "key": "k".repeat(513),
            }),
        ] {
            assert!(
                RunRequest::from_json(&body).is_err(),
                "空值、NUL、超长或非字符串应返回 400: {body}"
            );
        }

        let limit = "新".repeat(512);
        let request = RunRequest::from_json(&serde_json::json!({
            "scope": "source_group",
            "source": "s1",
            "group": limit,
        }))
        .expect("512 字符上限内合法");
        assert_eq!(
            request.scope,
            RunScope::UpstreamGroup {
                source_id: "s1".into(),
                name: limit,
            }
        );

        let request = RunRequest::from_json(&serde_json::json!({
            "scope": "source_channel",
            "source": "s1",
            "key": "k".repeat(512),
        }))
        .expect("512 字符上限内合法");
        assert_eq!(
            request.scope,
            RunScope::SourceKey {
                source_id: "s1".into(),
                key: "k".repeat(512),
            }
        );

        // 旧 scope 保持原行为与原 256 字符上限。
        let old = RunRequest::from_json(&serde_json::json!({ "scope": "group", "id": "g1" }))
            .expect("旧分组范围");
        assert_eq!(old.scope, RunScope::Group("g1".into()));
        assert!(
            RunRequest::from_json(&serde_json::json!({
                "scope": "source",
                "id": "a".repeat(257),
            }))
            .is_err(),
            "旧 scope 字段仍为 256 字符上限"
        );
        assert!(
            RunRequest::from_json(&serde_json::json!({
                "scope": "all",
                "group": "a".repeat(257),
            }))
            .is_err(),
            "旧 scope 统一字段校验保持不变"
        );
        assert!(
            RunRequest::from_json(&serde_json::json!({
                "scope": "unknown",
                "source": "s1",
            }))
            .is_err(),
            "未知 scope 返回 400"
        );
    }

    #[test]
    fn run_response_includes_position_parent_and_queued() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1"));
        config.playlist.sources.push(sync_source("s2"));
        config.groups.push(group(
            "g1",
            vec![sync_channel("c1", "s1", "k1", "http://up/c1.m3u8")],
        ));
        config.groups.push(group(
            "g2",
            vec![sync_channel("c2", "s2", "k2", "http://up/c2.m3u8")],
        ));
        let fixture = RouteFixture::new(config);
        let state = &fixture.state;

        let request = RunRequest::from_json(&serde_json::json!({ "scope": "source", "id": "s1" }))
            .expect("解析请求");
        let first = enqueue_manual_run(state, request.scope.clone(), request.bypass_cache)
            .expect("首次手动入队");
        let first_body = manual_run_response(&first);
        assert_eq!(first_body["ok"], true);
        assert_eq!(first_body["run_id"], first.run_id);
        assert_eq!(first_body["parent_run_id"], first.run_id);
        assert_eq!(first_body["queued"], 0);
        assert_eq!(first_body["position"], 0);
        assert_eq!(first_body["measure_only"], false);
        assert_eq!(first_body["bypass_cache"], true);

        let request = RunRequest::from_json(&serde_json::json!({
            "scope": "source",
            "id": "s2",
            "bypass_cache": false,
        }))
        .expect("解析请求");
        let second = enqueue_manual_run(state, request.scope.clone(), request.bypass_cache)
            .expect("排队手动入队");
        let second_body = manual_run_response(&second);
        assert_eq!(second_body["run_id"], second.run_id);
        assert_eq!(second_body["parent_run_id"], second.run_id);
        assert_eq!(second_body["position"], 1);
        assert_eq!(second_body["queued"], 1);
        assert_eq!(second_body["measure_only"], false);
        assert_eq!(second_body["bypass_cache"], false);
    }

    #[tokio::test]
    async fn cancel_without_run_id_targets_active_manual_parent_only() {
        let fixture = RouteFixture::new(Config::default());
        let state = &fixture.state;
        let queue = &state.quality_queue;
        let s0 = SlotKey::Source("s0".into());
        let s1 = SlotKey::Source("s1".into());
        let s2 = SlotKey::Source("s2".into());
        queue.register_parent(
            parent_run(
                "periodic",
                ParentKind::Periodic,
                RunTrigger::Schedule,
                RunScope::All,
                std::slice::from_ref(&s0),
                1000,
            ),
            vec![s0.clone()],
            1000,
        );
        queue.register_parent(
            parent_run(
                "manual-active",
                ParentKind::Manual,
                RunTrigger::Manual,
                RunScope::Source("s1".into()),
                std::slice::from_ref(&s1),
                1001,
            ),
            vec![s1.clone()],
            1001,
        );
        queue.register_parent(
            parent_run(
                "manual-queued",
                ParentKind::Manual,
                RunTrigger::Manual,
                RunScope::Source("s2".into()),
                std::slice::from_ref(&s2),
                1002,
            ),
            vec![s2.clone()],
            1002,
        );
        assert_eq!(
            queue
                .parent_snapshot("periodic", 1002)
                .expect("周期父运行")
                .state,
            ParentState::Paused
        );
        assert_eq!(
            queue
                .parent_snapshot("manual-active", 1002)
                .expect("活动手动")
                .state,
            ParentState::Active
        );
        let queued = queue
            .parent_snapshot("manual-queued", 1002)
            .expect("排队手动");
        assert_eq!(queued.state, ParentState::Queued);
        assert_eq!(queued.queue_position, 1);

        let (cancelled, running) = cancel_runs(state, &CancelRequest::default(), 1003).await;
        assert_eq!(cancelled, vec!["manual-active".to_string()]);
        assert!(running);
        assert_eq!(
            queue
                .parent_snapshot("manual-active", 1003)
                .expect("活动手动")
                .state,
            ParentState::Cancelled
        );
        assert_eq!(
            queue
                .parent_snapshot("periodic", 1003)
                .expect("周期父运行")
                .state,
            ParentState::Active,
            "周期父运行保留并恢复"
        );
        assert_eq!(
            queue
                .parent_snapshot("manual-queued", 1003)
                .expect("排队手动")
                .state,
            ParentState::Queued,
            "排队手动只在显式 run_id 时取消"
        );

        let (cancelled, running) = cancel_runs(state, &CancelRequest::default(), 1004).await;
        assert!(
            cancelled.is_empty(),
            "无活动或暂停手动父运行时不取消周期运行"
        );
        assert!(!running);
        assert_eq!(
            queue
                .parent_snapshot("periodic", 1004)
                .expect("周期父运行")
                .state,
            ParentState::Active
        );
        assert_eq!(
            queue
                .parent_snapshot("manual-queued", 1004)
                .expect("排队手动")
                .state,
            ParentState::Queued
        );
    }

    #[tokio::test]
    async fn cancel_with_run_id_cancels_queued_manual_and_keeps_admission_tasks() {
        let fixture = RouteFixture::new(Config::default());
        let state = &fixture.state;
        let queue = &state.quality_queue;
        let s0 = SlotKey::Source("s0".into());
        let s1 = SlotKey::Source("s1".into());
        let sync_task = Task::admission_sync(s1.clone(), "s1", "inc", 1, None, false, 1000);
        queue.enqueue(sync_task.clone(), 1000);
        let running_sync = queue.try_dispatch(1000).expect("派发同步任务");
        assert_eq!(running_sync.task.task_id, sync_task.task_id);
        let retry = Task::admission_retry(s1.clone(), "s1", "inc", 1, 1000);
        queue.enqueue(retry.clone(), 1000);

        queue.register_parent(
            parent_run(
                "manual-active",
                ParentKind::Manual,
                RunTrigger::Manual,
                RunScope::Source("s0".into()),
                std::slice::from_ref(&s0),
                1010,
            ),
            vec![s0.clone()],
            1010,
        );
        queue.register_parent(
            parent_run(
                "manual-queued",
                ParentKind::Manual,
                RunTrigger::Manual,
                RunScope::Source("s1".into()),
                std::slice::from_ref(&s1),
                1011,
            ),
            vec![s1.clone()],
            1011,
        );
        assert_eq!(
            queue
                .parent_snapshot("manual-queued", 1011)
                .expect("排队手动")
                .state,
            ParentState::Queued
        );

        let request = CancelRequest::from_json(&serde_json::json!({ "run_id": " manual-queued " }))
            .expect("解析取消请求");
        let (cancelled, running) = cancel_runs(state, &request, 1020).await;
        assert_eq!(cancelled, vec!["manual-queued".to_string()]);
        assert!(running);
        assert_eq!(
            queue
                .parent_snapshot("manual-queued", 1020)
                .expect("排队手动")
                .state,
            ParentState::Cancelled
        );
        assert!(
            !running_sync.task.cancel.is_cancelled(),
            "不取消运行中的 admission_sync"
        );
        assert!(!retry.cancel.is_cancelled(), "不取消排队的 admission_retry");
        let snapshot = queue.snapshot(1020);
        assert_eq!(snapshot.running, 1);
        assert_eq!(snapshot.queued, 2, "活动手动子任务与同槽重试仍在");
        let slot = snapshot
            .slots
            .iter()
            .find(|slot| slot.slot == s1)
            .expect("s1 槽仍在");
        assert_eq!(slot.queued_kinds, vec![TaskKind::AdmissionRetry]);
        assert!(queue.slot_busy(&s1));
    }

    #[tokio::test]
    async fn cancel_with_explicit_run_id_cancels_legacy_run() {
        let fixture = RouteFixture::new(Config::default());
        let state = &fixture.state;
        assert!(state
            .quality
            .try_start_run("legacy-run", "manual", 1, false));

        let request = CancelRequest {
            run_id: Some("legacy-run".into()),
        };
        let (cancelled, running) = cancel_runs(state, &request, 1000).await;
        assert!(running, "显式 run_id 命中旧引擎运行也应报告运行中取消");
        assert_eq!(cancelled, vec!["legacy-run".to_string()]);
        let run = state.quality.legacy_run_status().expect("旧引擎运行状态");
        assert!(run.cancelled, "旧引擎运行必须收到取消信号");
        assert!(!run.finished);

        let mismatch = CancelRequest {
            run_id: Some("other-run".into()),
        };
        let (cancelled, running) = cancel_runs(state, &mismatch, 1001).await;
        assert!(
            cancelled.is_empty() && !running,
            "不匹配的 run_id 不得取消旧引擎运行"
        );

        state.quality.finish_run();
        let (cancelled, running) = cancel_runs(state, &CancelRequest::default(), 1002).await;
        assert!(cancelled.is_empty() && !running, "已结束的旧运行不可取消");
    }

    #[test]
    fn run_status_keeps_legacy_fields_and_adds_queue_fields() {
        let snapshot = ParentSnapshot {
            run_id: "run-1".into(),
            trigger: RunTrigger::Manual,
            scope: RunScope::All,
            kind: ParentKind::Manual,
            state: ParentState::Active,
            children: vec![
                ChildSnapshot {
                    slot: SlotKey::Source("s1".into()),
                    state: ChildTaskState::Running,
                    task_id: Some("task-1".into()),
                    retries: 0,
                },
                ChildSnapshot {
                    slot: SlotKey::ManualChannel {
                        gid: "g".into(),
                        cid: "c".into(),
                    },
                    state: ChildTaskState::Done,
                    task_id: Some("task-2".into()),
                    retries: 0,
                },
            ],
            stats: TaskStats {
                real_probes: 3,
                cache_reused: 2,
                host_reused: 1,
                tested: 5,
                admitted: 4,
                removed: 1,
                rejected: 2,
                skipped: 3,
                hidden: 1,
                bytes: 2048,
                duration_ms: 90,
            },
            queued_secs: 12,
            queue_position: 2,
            bypass_cache: true,
            include_not_due: true,
            measure_only: false,
            created_at: 100,
            started_at: Some(112),
            finished_at: None,
        };
        let body = snapshot_json(&snapshot);
        assert_eq!(body["run_id"], "run-1");
        assert_eq!(body["trigger"], "manual");
        assert_eq!(body["phase"], "active");
        assert_eq!(body["state"], "active");
        assert_eq!(body["started_at"], 112);
        assert_eq!(body["tested"], 5);
        assert_eq!(body["admitted"], 4);
        assert_eq!(body["removed"], 1);
        assert_eq!(body["rejected"], 2);
        assert_eq!(body["skipped"], 3);
        assert_eq!(body["hidden"], 1);
        assert_eq!(body["bytes"], 2048);
        assert_eq!(body["measure_only"], false);
        assert_eq!(body["cancelled"], false);
        assert_eq!(body["finished"], false);
        assert_eq!(body["children"].as_array().expect("children").len(), 2);
        assert_eq!(body["children"][0]["slot"], "source:s1");
        assert_eq!(body["children"][0]["state"], "running");
        assert_eq!(body["children"][0]["task_id"], "task-1");
        assert_eq!(body["children"][1]["slot"], "manual:g/c");
        assert_eq!(body["children"][1]["state"], "done");
        assert_eq!(body["children"][1]["task_id"], "task-2");
        assert_eq!(body["queue_position"], 2);
        assert_eq!(body["queued_secs"], 12);
        assert_eq!(body["real_probes"], 3);
        assert_eq!(body["cache_reused"], 2);
        assert_eq!(body["host_reused"], 1);
    }

    #[test]
    fn terminal_run_status_retained_for_one_hour_or_last_64() {
        let fixture = RouteFixture::new(Config::default());
        let queue = &fixture.state.quality_queue;
        let now = 1_000_000;
        for index in 0..65 {
            finish_terminal(queue, &format!("old-{index}"), now - 7_200 + index);
        }
        assert!(
            matches!(
                run_status_json(&fixture.state, "old-0", now),
                Err(ApiError::NotFound(_))
            ),
            "最旧终态超过保留范围返回 404"
        );
        assert!(
            run_status_json(&fixture.state, "old-1", now).is_ok(),
            "最近 64 个终态可查"
        );
        assert!(run_status_json(&fixture.state, "old-64", now).is_ok());

        for index in 0..64 {
            finish_terminal(queue, &format!("fresh-{index}"), now - 500 - index);
        }
        finish_terminal(queue, "boundary-fresh", now - 3_600);
        finish_terminal(queue, "boundary-stale", now - 3_601);
        assert!(
            run_status_json(&fixture.state, "boundary-fresh", now).is_ok(),
            "1 小时内即使不在最近 64 个也保留"
        );
        assert!(
            matches!(
                run_status_json(&fixture.state, "boundary-stale", now),
                Err(ApiError::NotFound(_))
            ),
            "超过 1 小时且不在最近 64 个返回 404"
        );
    }

    #[test]
    fn cancel_request_accepts_empty_and_optional_run_id() {
        assert_eq!(
            CancelRequest::from_body(b"").expect("空请求体"),
            CancelRequest::default()
        );
        assert_eq!(
            CancelRequest::from_body(b"  \n").expect("空白请求体"),
            CancelRequest::default()
        );
        assert_eq!(
            CancelRequest::from_body(b"{}").expect("空对象"),
            CancelRequest::default()
        );
        assert_eq!(
            CancelRequest::from_body(br#"{"run_id":" r1 "}"#)
                .expect("指定 run_id")
                .run_id
                .as_deref(),
            Some("r1")
        );
        assert!(CancelRequest::from_body(b"not json").is_err());
        assert!(CancelRequest::from_body(br#"{"run_id":"   "}"#).is_err());
        assert!(CancelRequest::from_body(br#"{"run_id":1}"#).is_err());
    }

    #[test]
    fn results_json_expose_measured_at_cached_attempts_source_generation() {
        let item = QualityResult {
            key: "sync:s1:k1".into(),
            measured_at: 1234,
            cached: true,
            attempts: 3,
            source_generation: 7,
            guard_scope: "all".into(),
            ..QualityResult::default()
        };
        let body = result_json(&item);
        assert_eq!(body["measured_at"], 1234);
        assert_eq!(body["cached"], true);
        assert_eq!(body["attempts"], 3);
        assert_eq!(body["source_generation"], 7);
        assert_eq!(body["guard_scope"], "all");
    }

    #[test]
    fn quality_status_exposes_cache_stats_fields() {
        let fixture = RouteFixture::new(quality_config());
        let cache = &fixture.state.probe_cache;
        assert!(!cache.configure(true, 120, 16));
        let limits = crate::quality::probe::ProbeLimits::for_test();
        let key_for = |url: &str| {
            crate::quality::cache::probe_cache_key(&crate::quality::cache::ProbeKeyInputs {
                actual_url: url,
                resolver_fingerprint: "r0",
                mode: crate::quality::probe::ProbeMode::Speed,
                ffprobe_executed: false,
                ffprobe_ready: false,
                max_resolution_px: None,
                limits: &limits,
                headers: &[],
                proxy_identity: "direct",
            })
        };
        let key = key_for("http://up/live.m3u8");
        let now = std::time::Instant::now();
        let probe = crate::quality::cache::CachedProbe {
            measurement: crate::quality::task_store::StoredMeasurement {
                reachable: true,
                probe_error: false,
                error: None,
                http_status: Some(200),
                delay_ms: Some(10),
                speed_mib: Some(5.0),
                width: None,
                height: None,
                bytes: 512,
                complete: true,
            },
            mode: crate::quality::probe::ProbeMode::Speed,
            capabilities: crate::quality::cache::Capabilities::required(
                crate::quality::probe::ProbeMode::Speed,
                false,
            ),
            measured_at: 1,
            complete: true,
        };
        assert!(cache.put(key.clone(), probe, now, cache.epoch()));
        assert!(matches!(
            cache.get(&key, now, cache.epoch()),
            crate::quality::cache::CacheLookup::Hit(_)
        ));
        assert!(matches!(
            cache.get(&key_for("http://up/other.m3u8"), now, cache.epoch()),
            crate::quality::cache::CacheLookup::Miss
        ));
        let _ = cache.join_flight(
            key,
            crate::quality::cache::Capabilities::required(
                crate::quality::probe::ProbeMode::Speed,
                false,
            ),
            true,
            now,
        );
        let stats = cache.stats();

        let body = status_json(&fixture.state, false);
        let cache_json = body.get("cache").expect("状态含 cache 对象");
        for field in [
            "entries",
            "hits",
            "misses",
            "expired",
            "evicted",
            "single_flight_merged",
            "bypassed",
            "epoch",
        ] {
            let value = cache_json
                .get(field)
                .unwrap_or_else(|| panic!("cache 缺少字段 {field}"));
            assert!(value.is_number(), "cache.{field} 应为数字");
        }
        assert_eq!(cache_json["entries"], stats.entries);
        assert_eq!(cache_json["hits"], stats.hits);
        assert_eq!(cache_json["misses"], stats.misses);
        assert_eq!(cache_json["expired"], stats.expired);
        assert_eq!(cache_json["evicted"], stats.evicted);
        assert_eq!(
            cache_json["single_flight_merged"],
            stats.single_flight_merged
        );
        assert_eq!(cache_json["bypassed"], stats.bypassed);
        assert_eq!(cache_json["epoch"], stats.epoch);
    }

    #[test]
    fn run_summary_exposes_real_and_reused_counts() {
        let fixture = RouteFixture::new(quality_config());
        let queue = &fixture.state.quality_queue;
        let slot = SlotKey::Source("s1".into());
        let mut parent = parent_run(
            "run-stats",
            ParentKind::Periodic,
            RunTrigger::Schedule,
            RunScope::All,
            std::slice::from_ref(&slot),
            1,
        );
        parent.stats = TaskStats {
            real_probes: 7,
            cache_reused: 5,
            host_reused: 3,
            ..TaskStats::default()
        };
        queue.register_parent(parent, vec![slot], 1);

        let body = status_json(&fixture.state, false);
        let run = body.get("run").expect("状态含 run");
        for (field, expected) in [("real_probes", 7), ("cache_reused", 5), ("host_reused", 3)] {
            let value = run
                .get(field)
                .unwrap_or_else(|| panic!("run 缺少字段 {field}"));
            assert!(value.is_number(), "run.{field} 应为数字");
            assert_eq!(value, &serde_json::json!(expected));
        }
    }
}

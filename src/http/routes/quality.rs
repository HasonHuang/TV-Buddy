//! 质量校验接口：状态、结果、来源、规则、手动运行与预览。
//!
//! 契约见 [`docs/design/16-quality-admission-system.md`](../../../../docs/design/16-quality-admission-system.md)。

use std::{collections::HashMap, sync::Arc};

use axum::{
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
        rules::effective_rules,
        schedule::{measure_only_for, run_now, scope_exists},
        state::{RunError, RunMode, RunScope, RunState},
        store::{QualityFilter, QualityResult},
    },
    state::AppState,
};

/// 手动校验请求。
#[derive(Debug, Clone, PartialEq)]
struct RunRequest {
    scope: RunScope,
    mode: RunMode,
}

impl RunRequest {
    /// 从 JSON 请求体解析。`scope` 缺省为 `all`，`run_mode` 缺省为 `quick`。
    fn from_json(body: &Value) -> Result<Self, ApiError> {
        let scope = match body.get("scope").and_then(Value::as_str).unwrap_or("all") {
            "all" => RunScope::All,
            "source" => RunScope::Source(required_id(body, "source")?),
            "group" => RunScope::Group(required_id(body, "group")?),
            "channel" => {
                let id = required_id(body, "channel")?;
                let Some((gid, cid)) = id.split_once('/') else {
                    return Err(ApiError::bad_request("scope=channel 的 id 需为 gid/cid"));
                };
                if gid.is_empty() || cid.is_empty() {
                    return Err(ApiError::bad_request("scope=channel 的 id 需为 gid/cid"));
                }
                RunScope::Channel(gid.to_string(), cid.to_string())
            }
            other => return Err(ApiError::bad_request(format!("未知 scope: {other}"))),
        };
        let mode = match body
            .get("run_mode")
            .and_then(Value::as_str)
            .unwrap_or("quick")
        {
            "quick" => RunMode::Quick,
            "full" => RunMode::Full,
            other => return Err(ApiError::bad_request(format!("未知 run_mode: {other}"))),
        };
        Ok(Self { scope, mode })
    }
}

fn required_id(body: &Value, scope: &str) -> Result<String, ApiError> {
    body.get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ApiError::bad_request(format!("scope={scope} 需要 id")))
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

/// `GET /api/panel/quality/status`。
pub async fn status(PanelAuth(_): PanelAuth, State(state): State<Arc<AppState>>) -> Json<Value> {
    let config = state.snapshot();
    let run = state.quality.run_status();
    let now = crate::schedule::now_epoch();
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
    // 只检测一次。三个字段共用同一结果。
    let ready = state.ffprobe_ready().await;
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
        config.quality.enabled && config.quality.guard_enabled && quality_guard_tripped(&state);
    let sync_tripped = config.quality.enabled && config.quality.guard_enabled && sync_guard_paused;
    let tripped = quality_tripped || sync_tripped;
    Json(json!({
        "enabled": config.quality.enabled,
        "quality_enabled": config.quality.enabled,
        "running": run.as_ref().is_some_and(|run| !run.finished),
        "run": run.as_ref().map(run_json),
        "schedule": {
            "mode": config.quality.schedule,
            "interval_hours": config.quality.interval_hours,
            "cron": config.quality.cron,
            "next_run_at": next_run_at,
        },
        "counts": {
            "admitted": counts.admitted,
            "removed_7d": counts.removed_7d,
            "probe_errors_7d": counts.probe_errors_7d,
            "exempt": exempt_count(&config),
            "sources": config.playlist.sources.iter().filter(|source| source.mode == "sync").count(),
        },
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
    }))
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

fn result_json(item: &QualityResult) -> Value {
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
        "next_check_at": item.next_check_at,
        "first_fail_at": item.first_fail_at,
        "rule_hash": item.rule_hash,
        "run_id": item.run_id,
    })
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
                "items": items.iter().map(result_json).collect::<Vec<_>>(),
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
    let gid = query.get("gid").map(String::as_str);
    let cid = query.get("cid").map(String::as_str);
    let group = gid.and_then(|gid| config.group(gid));
    let channel = group.and_then(|group| {
        cid.and_then(|cid| group.channels.iter().find(|channel| channel.id == cid))
    });

    let (group, channel, exempt) = match (group, channel) {
        (Some(group), Some(channel)) => (
            group,
            channel.clone(),
            crate::quality::exempt::channel(&config, group, channel).map(|layer| layer.as_str()),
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
    let mut rules = effective_rules(&config, group, &channel);
    let mut layer = source_layer(&config, group, &channel);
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
    Ok(Json(json!({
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
    })))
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
    let config = state.snapshot();
    if !scope_exists(&config, &state.task_store, &request.scope) {
        return Err(ApiError::bad_request("范围内没有可校验的频道"));
    }
    if !crate::quality::schedule::scope_has_active(&config, &state.task_store, &request.scope) {
        return Err(ApiError::bad_request("范围内频道已全部免检"));
    }
    let measure_only = measure_only_for(&config);
    match run_now(state.clone(), request.scope, request.mode).await {
        Ok((run_id, queued)) => Ok((
            StatusCode::ACCEPTED,
            Json(json!({
                "ok": true,
                "run_id": run_id,
                "queued": queued,
                "measure_only": measure_only,
            })),
        )),
        Err(RunError::Busy) => Err(ApiError::conflict_code("run_active", "已有质量校验在运行")),
        Err(RunError::Disabled) => Err(ApiError::bad_request("质量校验未启用")),
        Err(RunError::InvalidScope) => Err(ApiError::bad_request("范围内没有可校验的频道")),
    }
}

/// `GET /api/panel/quality/runs/:run_id`。
pub async fn run_status(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let run = state
        .quality
        .run_status()
        .filter(|run| run.run_id == run_id)
        .ok_or_else(|| ApiError::not_found("未找到该次校验"))?;
    Ok(Json(run_json(&run)))
}

/// `POST /api/panel/quality/cancel`。
pub async fn cancel(PanelAuth(_): PanelAuth, State(state): State<Arc<AppState>>) -> Json<Value> {
    let running = state.quality.run_status().is_some_and(|run| !run.finished);
    if running {
        state.quality.cancel_run();
    }
    Json(json!({ "ok": true, "running": running }))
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
}

impl SchedulePreviewRequest {
    fn from_json(body: &Value) -> Result<Self, ApiError> {
        let mode = body
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("interval")
            .to_string();
        if mode != "interval" && mode != "cron" {
            return Err(ApiError::bad_request("mode 只能是 interval 或 cron"));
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
        Ok(Self {
            mode,
            interval_hours,
            cron,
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
    let times = if request.mode == "cron" {
        crate::cron::cron_preview(&request.cron, now, offset, 3)
            .map_err(|error| ApiError::bad_request(format!("{error:#}")))?
    } else {
        (1..=3)
            .map(|index| now + (request.interval_hours * index) as i64 * 3_600)
            .collect()
    };
    Ok(Json(json!({ "times": times })))
}

#[cfg(test)]
mod tests {
    use crate::quality::state::{RunMode, RunScope};

    use super::*;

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
}

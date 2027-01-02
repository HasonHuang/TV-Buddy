//! 分组实际输出：按用户展示订阅会拿到的频道与排除原因。
//!
//! 与订阅渲染调用同一份 [`crate::output`] 裁决，不复制规则。

use std::{collections::HashMap, sync::Arc};

use axum::{
    extract::{Path, Query, State},
    Json,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{
    config::model::{Channel, Config},
    http::{error::ApiError, ext::PanelUser},
    output::{self, ExcludedChannel, GroupPlan, OutputChannel},
    quality::metrics::Metric,
    state::AppState,
};

const DEFAULT_PAGE: usize = 100;
const MAX_PAGE: usize = 200;

fn parse_offset(raw: Option<&String>, label: &str) -> Result<usize, ApiError> {
    match raw
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        None => Ok(0),
        Some(value) => value
            .parse::<usize>()
            .map_err(|_| ApiError::bad_request(format!("{label}偏移量必须是整数"))),
    }
}

fn parse_limit(raw: Option<&String>, label: &str) -> Result<usize, ApiError> {
    match raw
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        None => Ok(DEFAULT_PAGE),
        Some(value) => {
            let limit = value
                .parse::<usize>()
                .map_err(|_| ApiError::bad_request(format!("{label}每页数量必须是整数")))?;
            Ok(if limit == 0 {
                DEFAULT_PAGE
            } else {
                limit.min(MAX_PAGE)
            })
        }
    }
}

fn slice<T>(items: &[T], offset: usize, limit: usize) -> &[T] {
    items
        .get(offset.min(items.len())..)
        .and_then(|rest| rest.get(..limit.min(rest.len())))
        .unwrap_or(&[])
}

fn source_label(config: &Config, channel: &Channel) -> Value {
    if channel.source_id.is_empty() {
        return Value::Null;
    }
    let label = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == channel.source_id)
        .map(|source| {
            if source.name.trim().is_empty() {
                source.id.as_str()
            } else {
                source.name.as_str()
            }
        })
        .unwrap_or(channel.source_id.as_str());
    json!({ "id": channel.source_id, "label": label })
}

fn metric_json(metric: Option<&Metric>) -> Value {
    let Some(metric) = metric else {
        return Value::Null;
    };
    let resolution = metric.resolution;
    json!({
        "speed_kib": metric.speed_kib,
        "width": resolution.map(|item| item.width),
        "height": resolution.map(|item| item.height),
        "pixels": resolution.map(|item| item.pixels()),
        "measured_at": metric.measured_at,
    })
}

fn same_name_json(info: Option<&output::SameNameInfo>) -> Value {
    let Some(info) = info else {
        return Value::Null;
    };
    json!({
        "key": info.key,
        "order": info.order.as_str(),
        "limit": info.limit,
        "rank": info.rank,
        "candidates": info.candidates,
    })
}

fn included_json(config: &Config, entry: &OutputChannel<'_>, position: usize) -> Value {
    json!({
        "position": position,
        "channel_id": entry.channel.id,
        "name": entry.channel.name,
        "upstream_name": entry.channel.source_name,
        "source": source_label(config, entry.channel),
        "same_name": same_name_json(entry.same_name.as_ref()),
        "metric": metric_json(entry.metric.as_ref()),
    })
}

fn excluded_json(config: &Config, entry: &ExcludedChannel<'_>) -> Value {
    json!({
        "channel_id": entry.channel.id,
        "name": entry.channel.name,
        "upstream_name": entry.channel.source_name,
        "source": source_label(config, entry.channel),
        "reason": entry.reason.as_str(),
        "same_name": same_name_json(entry.same_name.as_ref()),
        "metric": metric_json(entry.metric.as_ref()),
    })
}

fn fingerprint(config: &Config, plan: &GroupPlan<'_>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(config.revision.to_le_bytes());
    hasher.update(plan.group.id.as_bytes());
    for entry in &plan.included {
        hasher.update(b"i");
        hasher.update(entry.channel.id.as_bytes());
        if let Some(info) = &entry.same_name {
            hasher.update(info.order.as_str().as_bytes());
            hasher.update(info.limit.to_le_bytes());
            hasher.update(info.rank.to_le_bytes());
            hasher.update(info.candidates.to_le_bytes());
        }
        if let Some(metric) = &entry.metric {
            if let Some(speed) = metric.speed_kib {
                hasher.update(speed.to_le_bytes());
            }
            if let Some(resolution) = metric.resolution {
                hasher.update(resolution.width.to_le_bytes());
                hasher.update(resolution.height.to_le_bytes());
            }
        }
    }
    for entry in &plan.excluded {
        hasher.update(b"x");
        hasher.update(entry.channel.id.as_bytes());
        hasher.update(entry.reason.as_str().as_bytes());
        if let Some(info) = &entry.same_name {
            hasher.update(info.order.as_str().as_bytes());
            hasher.update(info.limit.to_le_bytes());
            hasher.update(info.rank.to_le_bytes());
            hasher.update(info.candidates.to_le_bytes());
        }
        if let Some(metric) = &entry.metric {
            if let Some(speed) = metric.speed_kib {
                hasher.update(speed.to_le_bytes());
            }
            if let Some(resolution) = metric.resolution {
                hasher.update(resolution.width.to_le_bytes());
                hasher.update(resolution.height.to_le_bytes());
            }
        }
    }
    hex::encode(hasher.finalize())
}

/// `GET /api/panel/groups/{gid}/output`。
pub async fn output_view(
    actor: PanelUser,
    State(state): State<Arc<AppState>>,
    Path(gid): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    if !actor.is_admin {
        return Err(ApiError::Forbidden("需要管理员权限".into()));
    }
    let included_offset = parse_offset(params.get("included_offset"), "进入列表")?;
    let excluded_offset = parse_offset(params.get("excluded_offset"), "排除列表")?;
    let included_limit = parse_limit(params.get("included_limit"), "进入列表")?;
    let excluded_limit = parse_limit(params.get("excluded_limit"), "排除列表")?;

    let target = match params
        .get("user_id")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        Some(id) => state
            .users
            .find_user(id)
            .ok_or_else(|| ApiError::not_found("用户不存在或已删除"))?,
        None => state
            .users
            .find_user(&actor.user_id)
            .ok_or_else(ApiError::need_login)?,
    };

    let config = state.snapshot();
    let group = config
        .group(&gid)
        .ok_or_else(|| ApiError::not_found("Group not found"))?;

    let requests = output::metric_requests_group(
        &config,
        group,
        &target,
        Some(&state.health),
        Some(&state.quality),
    );
    let had_requests = !requests.is_empty();
    let (metrics, metrics_warning) = output::load_metrics(state.conn.clone(), requests).await;
    let metrics_found = !metrics.is_empty();
    let plan = output::plan_group(
        &config,
        group,
        &target,
        Some(&state.health),
        Some(&state.quality),
        &metrics,
    );
    let metrics_requested = had_requests
        || plan
            .included
            .iter()
            .map(|entry| &entry.same_name)
            .chain(plan.excluded.iter().map(|entry| &entry.same_name))
            .any(|info| {
                info.as_ref()
                    .is_some_and(|info| info.order != crate::same_name::Order::Base)
            });

    let mut reason_counts: HashMap<&'static str, usize> = HashMap::new();
    for entry in &plan.excluded {
        *reason_counts.entry(entry.reason.as_str()).or_insert(0) += 1;
    }
    let included_page = slice(&plan.included, included_offset, included_limit);
    let excluded_page = slice(&plan.excluded, excluded_offset, excluded_limit);
    let included_json: Vec<Value> = included_page
        .iter()
        .enumerate()
        .map(|(index, entry)| included_json(config.as_ref(), entry, included_offset + index + 1))
        .collect();
    let excluded_json: Vec<Value> = excluded_page
        .iter()
        .map(|entry| excluded_json(config.as_ref(), entry))
        .collect();

    Ok(Json(json!({
        "ok": true,
        "group": {
            "id": group.id,
            "name": if group.name.trim().is_empty() { group.id.clone() } else { group.name.clone() },
        },
        "user": { "id": target.id, "username": target.username, "role": target.role.as_str() },
        "config_revision": config.revision,
        "calculated_at": crate::schedule::now_epoch(),
        "decision_fingerprint": fingerprint(&config, &plan),
        "archived": plan.archived,
        "group_visible": plan.group_visible,
        "included_total": plan.included.len(),
        "excluded_total": plan.excluded.len(),
        "reason_counts": reason_counts,
        "included": included_json,
        "excluded": excluded_json,
        "included_offset": included_offset,
        "included_limit": included_limit,
        "excluded_offset": excluded_offset,
        "excluded_limit": excluded_limit,
        "metrics_requested": metrics_requested,
        "metrics_found": metrics_found,
        "metrics_warning": metrics_warning,
        "same_name_summary": crate::same_name::summary(group),
    })))
}

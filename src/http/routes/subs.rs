//! 订阅源端点：状态、分组、预检、同步与内容清理。
//!
//! 证据：S-GAP-07。响应形状自定，字段保留目标的 `trace` 结构。
//! 所有端点都需要管理员会话；只接受 `http`/`https` 源地址。

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use axum::{
    extract::{Query, State},
    http::StatusCode,
    Json,
};
use serde_json::{json, Value};

use crate::{
    http::{error::ApiError, ext::PanelAuth},
    m3u,
    state::AppState,
    subs::{self, PreviewSource},
    subscription,
};

/// `GET /api/panel/subs/status`——列出源最近一次抓取与同步状态。需要管理员会话。
pub async fn status(PanelAuth(_): PanelAuth, State(state): State<Arc<AppState>>) -> Json<Value> {
    status_body(state).await
}

async fn status_body(state: Arc<AppState>) -> Json<Value> {
    let config = state.snapshot();
    let statuses = state.sources.statuses();
    let sources: Vec<Value> = config
        .playlist
        .sources
        .iter()
        .map(|source| {
            let status = subscription::status_of(&statuses, &source.id, &source.mode);
            let next_sync = if source.mode == "sync" {
                subscription::next_run_at(
                    &config.playlist,
                    source,
                    status.last_try,
                    config.server.timezone_offset_hours,
                )
            } else {
                0
            };
            json!({
                "id": source.id,
                "name": source.name,
                "url": source.url,
                "enabled": source.enabled,
                "mode": status.mode,
                "error": status.error,
                "channels": status.channels,
                "groups": status.groups,
                "last_ok": status.last_ok,
                "last_try": status.last_try,
                "last_sync": status.last_sync,
                "added": status.added,
                "updated": status.updated,
                "removed": status.removed,
                "skipped_removals": status.skipped_removals,
                "needs_review": status.needs_review,
                "zero_blocked": status.zero_blocked,
                "shrink_permille": status.shrink_permille,
                "duration_ms": status.duration_ms,
                "syncing": status.syncing,
                "queued": status.queued,
                "next_sync": next_sync,
                "gate_phase": status.gate_phase,
                "gate_tested": status.gate_tested,
                "gate_remaining": status.gate_remaining,
                "gate_paused": status.gate_paused,
                "gate_pause_reason": status.gate_pause_reason,
                "ttl": crate::subs::effective_ttl_secs(source.ttl_secs),
                "backfill_count": subscription::backfill_count(&config, &source.id),
            })
        })
        .collect();
    Json(json!({
        "sources": sources,
        "sync": {
            "enabled": config.playlist.sync_enabled,
            "schedule": config.playlist.sync_schedule,
            "interval_secs": config.playlist.sync_interval_secs,
            "daily_times": config.playlist.sync_daily_times,
        },
    }))
}

/// `POST /api/panel/subs/groups`——抓取源并列出分组。需要管理员会话。
pub async fn groups(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    groups_body(state, body).await
}

async fn groups_body(state: Arc<AppState>, body: Value) -> Result<Json<Value>, ApiError> {
    let config = state.snapshot();
    let url = body
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| ApiError::bad_request("缺少 url"))?;
    validate_url(url)?;
    let configured = body
        .get("id")
        .and_then(Value::as_str)
        .and_then(|id| config.playlist.sources.iter().find(|item| item.id == id));
    // 草稿可带请求头与代理。读取分组要和同步使用同一套抓取参数。
    let mut draft = configured.cloned().unwrap_or_default();
    draft.url = url.to_string();
    if let Some(headers) = body.get("headers") {
        draft.headers = headers
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
    }
    if let Some(proxy) = body.get("proxy") {
        if let Ok(parsed) =
            serde_json::from_value::<Option<crate::config::model::ProxyCfg>>(proxy.clone())
        {
            draft.proxy = parsed;
        }
    }
    if let Some(mode) = body.get("mode").and_then(Value::as_str) {
        draft.mode = mode.to_string();
    }
    draft.normalize();
    let text = fetch_for(&state, &draft, &config.playlist).await?;
    let entries = m3u::parse_auto(&text);
    let total = entries.len();
    let groups: Vec<Value> = subs::group_counts(&entries)
        .into_iter()
        .map(|count| json!({ "name": count.name, "count": count.count }))
        .collect();
    Ok(Json(json!({ "groups": groups, "total": total })))
}

/// `POST /api/panel/subs/preview`——按映射与过滤规则预检源。需要管理员会话。
pub async fn preview(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    preview_body(state, body).await
}

async fn preview_body(state: Arc<AppState>, body: Value) -> Result<Json<Value>, ApiError> {
    let input = body.get("source").cloned().unwrap_or_else(|| body.clone());
    let config = state.snapshot();

    // `id` 命中已配置源时，用配置补齐空字段。
    let configured = input
        .get("id")
        .and_then(Value::as_str)
        .and_then(|id| config.playlist.sources.iter().find(|item| item.id == id));

    let url = input
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .or_else(|| configured.map(|source| source.url.trim()))
        .filter(|url| !url.is_empty())
        .ok_or_else(|| ApiError::bad_request("缺少 url"))?;
    validate_url(url)?;

    let mut source = configured
        .map(|configured| PreviewSource {
            group_map: configured
                .group_map
                .iter()
                .map(|(from, to)| (from.clone(), to.clone()))
                .collect(),
            group_mode: configured.group_mode.clone(),
            merge_group: configured.merge_group.clone(),
            merge_into: configured.merge_into.clone(),
            merge_new: configured.merge_new.clone(),
            unlisted_groups: configured.unlisted_groups.clone(),
            include: configured.include.clone(),
            exclude: configured.exclude.clone(),
            group_include: configured.group_include.clone(),
            name_rules: configured.name_rules.clone(),
            global_name_rules: Vec::new(),
            channel_overrides: configured.channel_overrides.clone(),
            existing_groups: config
                .groups
                .iter()
                .map(|group| (group.id.clone(), group.name.clone()))
                .collect(),
            manual_groups: config
                .groups
                .iter()
                .filter(|group| group.origin != "sync")
                .map(|group| (group.id.clone(), group.name.clone()))
                .collect(),
            source_id: configured.id.clone(),
            source_mode: configured.mode.clone(),
            source_enabled: configured.enabled,
            global_group_matches: config.playlist.group_matches.clone(),
            fixed_keys: config
                .groups
                .iter()
                .flat_map(|group| group.channels.iter())
                .filter(|channel| channel.source_id == configured.id && !channel.sync_follow)
                .map(crate::naming::channel_rule_key)
                .collect(),
        })
        .unwrap_or_else(|| PreviewSource {
            group_mode: "keep".into(),
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        });

    if let Some(value) = input.get("unlisted_groups").and_then(Value::as_str) {
        source.unlisted_groups = value.to_string();
    }
    if let Some(value) = input.get("group_mode").and_then(Value::as_str) {
        source.group_mode = value.to_string();
    }
    if let Some(value) = input.get("merge_group").and_then(Value::as_str) {
        source.merge_group = value.to_string();
    }
    if input.get("include").is_some() {
        source.include = strings(&input, "include");
    }
    if input.get("exclude").is_some() {
        source.exclude = strings(&input, "exclude");
    }
    if let Some(map) = input.get("group_include") {
        let map = map
            .as_object()
            .ok_or_else(|| ApiError::bad_request("source.group_include 必须是对象"))?;
        source.group_include.clear();
        for (group, value) in map {
            let patterns = value.as_array().ok_or_else(|| {
                ApiError::bad_request("source.group_include 的值必须是字符串数组")
            })?;
            let mut list = Vec::with_capacity(patterns.len());
            for pattern in patterns {
                let pattern = pattern.as_str().ok_or_else(|| {
                    ApiError::bad_request("source.group_include 的值必须是字符串数组")
                })?;
                list.push(pattern.to_string());
            }
            source.group_include.insert(group.clone(), list);
        }
    }
    if let Some(map) = input.get("group_map") {
        let map = map
            .as_object()
            .ok_or_else(|| ApiError::bad_request("source.group_map 必须是对象"))?;
        source.group_map.clear();
        for (from, value) in map {
            let to = value
                .as_str()
                .ok_or_else(|| ApiError::bad_request("source.group_map 的值必须是字符串"))?;
            source.group_map.insert(from.clone(), to.to_string());
        }
    }
    if let Some(map) = input.get("merge_into") {
        let map = map
            .as_object()
            .ok_or_else(|| ApiError::bad_request("source.merge_into 必须是对象"))?;
        source.merge_into.clear();
        for (from, value) in map {
            let to = value
                .as_str()
                .ok_or_else(|| ApiError::bad_request("source.merge_into 的值必须是字符串"))?;
            source.merge_into.insert(from.clone(), to.to_string());
        }
    }
    if let Some(map) = input.get("merge_new") {
        let map = map
            .as_object()
            .ok_or_else(|| ApiError::bad_request("source.merge_new 必须是对象"))?;
        source.merge_new.clear();
        for (from, value) in map {
            let to = value
                .as_str()
                .ok_or_else(|| ApiError::bad_request("source.merge_new 的值必须是字符串"))?;
            source.merge_new.insert(from.clone(), to.to_string());
        }
    }

    // 托管源使用草稿源抓取，应用请求头、代理与超时。聚合源沿用轻量抓取。
    let mut candidate = configured.cloned().unwrap_or_default();
    if let Some(object) = input.as_object() {
        let mut base = serde_json::to_value(&candidate).unwrap_or_else(|_| json!({}));
        if let Some(map) = base.as_object_mut() {
            for (key, value) in object {
                if key != "id" {
                    map.insert(key.clone(), value.clone());
                }
            }
        }
        candidate = serde_json::from_value(base).unwrap_or(candidate);
    }
    // 未配置的草稿保留请求里的 id，供快照绑定。已配置源以配置 id 为准。
    if configured.is_none() {
        if let Some(id) = input.get("id").and_then(Value::as_str) {
            candidate.id = id.trim().to_string();
        }
    }
    candidate.url = url.to_string();
    candidate.group_map = source.group_map.clone();
    candidate.group_mode = source.group_mode.clone();
    candidate.merge_group = source.merge_group.clone();
    candidate.merge_into = source.merge_into.clone();
    candidate.merge_new = source.merge_new.clone();
    candidate.unlisted_groups = source.unlisted_groups.clone();
    candidate.include = source.include.clone();
    candidate.exclude = source.exclude.clone();
    candidate.group_include = source.group_include.clone();

    // 聚合输出不读取显式目标。先清空，再归一，
    // 避免残留目标让 unlisted_groups=drop 保留下来。预检与聚合清单一致。
    if candidate.mode != "sync" {
        source.merge_into.clear();
        source.merge_new.clear();
        candidate.merge_into.clear();
        candidate.merge_new.clear();
    }
    // 与保存时一致：空值按 keep；空映射、非 map 模式的 drop 归一为 keep。
    source.normalize();
    candidate.normalize();
    source.name_rules = candidate.name_rules.clone();
    source.channel_overrides = candidate.channel_overrides.clone();
    source.group_include = candidate.group_include.clone();
    source.existing_groups = config
        .groups
        .iter()
        .map(|group| (group.id.clone(), group.name.clone()))
        .collect();
    // 全局改名规则只认服务端配置；客户端字段被忽略。
    source.global_name_rules = config.playlist.name_rules.clone();
    source.source_id = candidate.id.clone();
    source.source_mode = candidate.mode.clone();
    source.source_enabled = candidate.enabled;
    source.manual_groups = config
        .groups
        .iter()
        .filter(|group| group.origin != "sync")
        .map(|group| (group.id.clone(), group.name.clone()))
        .collect();
    source.global_group_matches = config.playlist.group_matches.clone();
    source.fixed_keys = config
        .groups
        .iter()
        .flat_map(|group| group.channels.iter())
        .filter(|channel| channel.source_id == candidate.id && !channel.sync_follow)
        .map(crate::naming::channel_rule_key)
        .collect();
    if let Err(error) = crate::naming::validate_source(&candidate) {
        return Err(ApiError::bad_request(format!("{error:#}")));
    }
    if let Err(error) = crate::config::validate_group_include(&candidate) {
        return Err(ApiError::bad_request(format!("{error:#}")));
    }

    // 与「读取分组」同一套抓取参数：请求头、代理、按模式选超时。
    let snapshot_id = body
        .get("snapshot_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let original_group = body
        .get("original_group")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|group| !group.is_empty());
    let scope = original_group.map(str::to_string);
    let source_id = candidate.id.trim();
    let source_id = (!source_id.is_empty()).then_some(source_id);
    let fingerprint = crate::preview_snapshot::fingerprint(&candidate);
    let mut snapshot_meta = None;
    let text: Arc<str> = if let Some(id) = snapshot_id {
        match state.preview_snapshots.get(id, source_id, &fingerprint) {
            Ok((body, meta)) => {
                snapshot_meta = Some(meta);
                body
            }
            Err(crate::preview_snapshot::SnapshotError::Stale) => {
                return Err(ApiError::conflict_code(
                    "snapshot_stale",
                    "抓取参数或源已变化，请重新读取频道",
                ));
            }
            Err(crate::preview_snapshot::SnapshotError::Expired) => {
                return Err(ApiError::conflict_code(
                    "snapshot_expired",
                    "频道快照已过期，请重新读取",
                ));
            }
        }
    } else {
        Arc::from(fetch_for(&state, &candidate, &config.playlist).await?)
    };
    let want_channels = body
        .get("want_channels")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let row_limit = if want_channels {
        subs::PREVIEW_ROW_LIMIT
    } else {
        0
    };
    let whitelist_groups: Vec<String> = source.group_include.keys().cloned().collect();
    let (entries, result) = compute_preview(
        text.clone(),
        source,
        config.playlist.global_exclude.clone(),
        SAMPLE_LIMIT,
        row_limit,
        scope.clone(),
    )
    .await?;
    if want_channels && snapshot_id.is_none() {
        snapshot_meta = state
            .preview_snapshots
            .insert(source_id, &fingerprint, &text);
    }

    let sample: Vec<Value> = result
        .sample
        .iter()
        .map(|item| {
            json!({
                "name": item.name,
                "group": item.group,
                "tvg_id": item.tvg_id,
            })
        })
        .collect();
    let out_groups: Vec<Value> = result
        .out_groups
        .iter()
        .map(|count| json!({ "name": count.name, "count": count.count }))
        .collect();
    let name_sample: Vec<Value> = result
        .name_sample
        .iter()
        .map(|item| {
            json!({
                "name": item.name,
                "final_name": item.final_name,
                "rule": item.rule,
                "value_index": item.value_index,
                "rule_scope": item.rule_scope,
                "group": item.group,
                "tvg_id": item.tvg_id,
                "from_override": item.from_override,
            })
        })
        .collect();
    let groups: Vec<Value> = result
        .groups
        .iter()
        .map(|group| {
            json!({
                "original": group.original,
                "target": group.target,
                "target_kind": group.target_kind.as_str(),
                "total": group.total,
                "members": group.members,
                "visible": group.visible,
                "output_excluded": group.output_excluded,
                "kept_rescued": group.kept_rescued,
                "group_dropped": group.group_dropped,
                "global_excluded": group.global_excluded,
                "not_in_include": group.not_in_include,
                "source_excluded": group.source_excluded,
                "group_not_in_include": group.group_not_in_include,
                "after_group_include": group.after_group_include,
                "filtered": group.filtered,
                "ambiguous": group.ambiguous,
                "channel_targets": group.channel_targets,
                "channel_target_groups": group
                    .channel_target_groups
                    .iter()
                    .map(|target| {
                        json!({
                            "name": target.name,
                            "mode": target.mode,
                            "inherit": target.inherit,
                            "count": target.count,
                        })
                    })
                    .collect::<Vec<_>>(),
                "global_matches": group.global_matches,
                "global_match_groups": group
                    .global_match_groups
                    .iter()
                    .map(|item| {
                        json!({
                            "rule_id": item.rule_id,
                            "rule_index": item.rule_index,
                            "target_group": item.target_group,
                            "target_name": item.target_name,
                            "count": item.count,
                        })
                    })
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    let rule_stats: Vec<Value> = result
        .rule_stats
        .iter()
        .map(|stat| {
            let samples: Vec<Value> = stat
                .samples
                .iter()
                .map(|sample| {
                    json!({
                        "raw_name": sample.raw_name,
                        "final_name": sample.final_name,
                        "group": sample.group,
                        "from_override": sample.from_override,
                        "value_index": sample.value_index,
                    })
                })
                .collect();
            json!({
                "index": stat.index,
                "hits": stat.hits,
                "changed": stat.changed,
                "empty": stat.empty,
                "value_stats": stat
                    .value_stats
                    .iter()
                    .map(|value| {
                        json!({
                            "index": value.index,
                            "hits": value.hits,
                            "changed": value.changed,
                            "empty": value.empty,
                        })
                    })
                    .collect::<Vec<_>>(),
                "samples": samples,
            })
        })
        .collect();

    let global_rule_stats: Vec<Value> = result
        .global_rule_stats
        .iter()
        .map(|stat| {
            let samples: Vec<Value> = stat
                .samples
                .iter()
                .map(|sample| {
                    json!({
                        "raw_name": sample.raw_name,
                        "final_name": sample.final_name,
                        "group": sample.group,
                        "from_override": sample.from_override,
                        "value_index": sample.value_index,
                    })
                })
                .collect();
            json!({
                "index": stat.index,
                "hits": stat.hits,
                "changed": stat.changed,
                "empty": stat.empty,
                "value_stats": stat
                    .value_stats
                    .iter()
                    .map(|value| {
                        json!({
                            "index": value.index,
                            "hits": value.hits,
                            "changed": value.changed,
                            "empty": value.empty,
                        })
                    })
                    .collect::<Vec<_>>(),
                "samples": samples,
            })
        })
        .collect();

    let existing_channels: HashMap<String, &crate::config::model::Channel> =
        if candidate.mode == "sync" {
            config
                .groups
                .iter()
                .flat_map(|group| group.channels.iter())
                .filter(|channel| channel.source_id == candidate.id)
                .map(|channel| (crate::naming::channel_rule_key(channel), channel))
                .collect()
        } else {
            HashMap::new()
        };
    let channels: Vec<Value> = result
        .rows
        .iter()
        .map(|row| {
            let existing = existing_channels.get(&row.key).copied();
            let fixed = existing.is_some_and(|channel| !channel.sync_follow);
            let current_name = existing.map(|channel| channel.name.clone());
            json!({
                "key": row.key,
                "raw_name": row.raw_name,
                "base_name": row.base_name,
                "final_name": row.final_name,
                "group": row.group,
                "original_group": row.original_group,
                "tvg_id": row.tvg_id,
                "url": row.url,
                "url_hash": row.url_hash,
                "address_hash": row.address_hash,
                "base_state": row.base_state,
                "state": row.state,
                "action": row.action,
                "rule": row.rule,
                "value_index": row.value_index,
                "rule_scope": row.rule_scope,
                "name_from_channel": row.name_from_channel,
                "empty_name": row.empty_name,
                "fixed": fixed,
                "current_name": current_name,
                "channel_target": row.channel_target.as_ref().map(|target| {
                    json!({
                        "mode": target.mode,
                        "value": target.value,
                    })
                }),
                "override_key": row.override_key,
                "global_match": row.global_match.as_ref().map(|hit| {
                    json!({
                        "rule_id": hit.rule_id,
                        "rule_index": hit.rule_index,
                        "target_group": hit.target_group,
                        "target_name": hit.target_name,
                    })
                }),
            })
        })
        .collect();

    let present_groups: HashSet<&str> = result
        .groups
        .iter()
        .map(|group| group.original.as_str())
        .collect();
    let missing_whitelist_groups: Vec<&str> = whitelist_groups
        .iter()
        .map(String::as_str)
        .filter(|group| !present_groups.contains(group))
        .collect();

    let mut warnings = Vec::new();
    if !missing_whitelist_groups.is_empty() {
        let mut names = missing_whitelist_groups;
        names.sort_unstable();
        warnings.push(format!("组内白名单分组在上游不存在：{}", names.join("、")));
    }
    if result.orphan > 0 {
        warnings.push(format!(
            "有 {} 条频道设置未匹配当前源，上游可能已改名或删除",
            result.orphan
        ));
    }
    if result.ambiguous > 0 {
        warnings.push(format!(
            "有 {} 个频道存在多条匹配设置，未应用",
            result.ambiguous
        ));
    }
    if result.empty_name > 0 {
        warnings.push(format!(
            "有 {} 条名称规则结果为空，已回退原名",
            result.empty_name
        ));
    }
    if scope.is_none() && result.channel_total > subs::PREVIEW_ROW_LIMIT {
        warnings.push(format!(
            "源里共 {} 条频道，只显示前 {} 条；请用分组或文本过滤缩小范围",
            result.channel_total,
            subs::PREVIEW_ROW_LIMIT
        ));
    }
    if scope.is_some() && result.scope_total > subs::PREVIEW_ROW_LIMIT {
        warnings.push(format!(
            "当前分组共 {} 条频道，只显示前 {} 条；请用搜索或状态筛选缩小范围",
            result.scope_total,
            subs::PREVIEW_ROW_LIMIT
        ));
    }

    // 托管源：用同一份抓取结果给出同步差异。不写配置，不写状态。
    let sync = if candidate.mode == "sync" {
        let plan = subscription::plan(&config, &candidate, &entries);
        let diff = subscription::diff(&config, &candidate, &plan);
        let max_channels = if candidate.max_channels > 0 {
            candidate.max_channels
        } else {
            config.playlist.sync_max_channels
        };
        let existing = subscription::content_count(&config, &candidate.id);
        Some(json!({
            "add": diff.add,
            "update": diff.update,
            "remove": diff.remove,
            "groups_add": diff.groups_add,
            "groups_remove": diff.groups_remove,
            "groups_rename": diff.groups_rename,
            "skipped_duplicates": diff.skipped_duplicates,
            "guard": {
                "over_limit": max_channels > 0 && plan.channels.len() as u64 > max_channels,
                "empty": plan.channels.is_empty()
                    && existing > 0
                    && !config.playlist.sync_allow_empty,
                "max_channels": max_channels,
                "allow_empty": config.playlist.sync_allow_empty,
            },
        }))
    } else {
        None
    };

    let mut payload = json!({
        "kept": result.kept,
        "members": result.members,
        "visible": result.visible,
        "output_excluded": result.output_excluded,
        "kept_rescued": result.channel_kept,
        "sample": sample,
        "name_sample": name_sample,
        "snapshot": snapshot_meta,
        "groups": groups,
        "rule_stats": rule_stats,
        "global_rule_stats": global_rule_stats,
        "counts": {
            "total": result.trace.total,
            "after_group": result.trace.after_group,
            "after_global_exclude": result.trace.after_global_exclude,
            "after_include": result.trace.after_include,
            "after_exclude": result.trace.after_exclude,
            "after_group_include": result.trace.after_group_include,
            "members": result.members,
            "visible": result.visible,
            "output_excluded": result.output_excluded,
            "kept_rescued": result.channel_kept,
            "name_changed": result.name_changed,
            "rule_name_changed": result.rule_name_changed,
            "global_rule_name_changed": result.global_rule_name_changed,
            "channel_name_changed": result.channel_name_changed,
            "empty_name": result.empty_name,
            "ambiguous": result.ambiguous,
            "orphan": result.orphan,
            "rule_hits": result.rule_hits,
            "global_rule_hits": result.global_rule_hits,
            "group_not_in_include": result
                .groups
                .iter()
                .map(|group| group.group_not_in_include)
                .sum::<usize>(),
        },
        "warnings": warnings,
        "channel_total": result.channel_total,
        "channels_truncated": result.truncated,
        "channels_scope_total": result.scope_total,
        "channels_scope_truncated": result.scope_truncated,
        "sync": sync,
        "trace": {
            "total": result.trace.total,
            "after_group": result.trace.after_group,
            "after_global_exclude": result.trace.after_global_exclude,
            "after_include": result.trace.after_include,
            "after_exclude": result.trace.after_exclude,
            "after_group_include": result.trace.after_group_include,
            "dropped_groups": result.dropped_groups,
            "out_groups": out_groups,
        },
    });
    if want_channels {
        payload["channels"] = json!(channels);
    }
    Ok(Json(payload))
}

/// `GET /api/panel/subs/status`——目标面板路径，需要会话。
pub async fn panel_status(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
) -> Json<Value> {
    status_body(state).await
}

/// `POST /api/panel/subs/groups`——目标面板路径，需要会话。
pub async fn panel_groups(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    groups_body(state, body).await
}

/// `POST /api/panel/subs/preview`——目标面板路径，需要会话。
pub async fn panel_preview(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    preview_body(state, body).await
}

/// `POST /api/panel/subs/sync`——异步触发同步。返回 202。
///
/// `{ "id": "可选", "force": false }`。省略 `id` 时同步全部启用的托管源。
///
/// 同步任务串行执行。已有任务在运行时，手动请求排队等待，不返回 409。
/// 同一源已在队列中时不重复排队。
pub async fn panel_sync(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
    let requested = body
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let config = state.snapshot();
    let ids: Vec<String> = match requested {
        Some(id) => {
            let Some(source) = config
                .playlist
                .sources
                .iter()
                .find(|source| source.id == id)
            else {
                return Err(ApiError::not_found("订阅源不存在"));
            };
            if source.mode != "sync" {
                return Err(ApiError::bad_request("该源不是托管模式"));
            }
            vec![id]
        }
        None => config
            .playlist
            .sources
            .iter()
            .filter(|source| source.mode == "sync" && source.enabled)
            .map(|source| source.id.clone())
            .collect(),
    };
    if ids.is_empty() {
        return Err(ApiError::bad_request("没有可同步的托管源"));
    }

    // 去重后排队。已在队列或运行中的源不重复加入。
    let queued: Vec<String> = {
        let mut pending = state
            .sync_pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        ids.into_iter()
            .filter(|id| pending.insert(id.clone()))
            .collect()
    };
    if queued.is_empty() {
        return Ok((
            StatusCode::ACCEPTED,
            Json(json!({ "ok": true, "queued": 0, "message": "已在同步队列中" })),
        ));
    }
    for id in &queued {
        state
            .sources
            .update_status(id, |status| status.queued = true);
    }

    let count = queued.len();
    let st = state.clone();
    tokio::spawn(async move {
        // 已有同步任务时在这里等待。请求已返回 202，队列状态由 `queued` 展示。
        let _guard = st.sync_lock.lock().await;
        for id in &queued {
            if let Err(error) = subscription::sync_locked(&st, id, force).await {
                tracing::warn!(source = %id, %error, "手动同步失败");
            }
            st.sync_pending
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(id);
            st.sources.update_status(id, |status| status.queued = false);
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "ok": true, "queued": count })),
    ))
}

/// `DELETE /api/panel/subs/:id/content?to_manual=1`——清理物化内容。
///
/// 默认转为手工；`to_manual=0` 删除。
pub async fn panel_content(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let to_manual = params
        .get("to_manual")
        .map(|value| value != "0" && value != "false")
        .unwrap_or(true);
    let mut count = 0;
    state
        .mutate_admission_full(&[], |config| {
            let delete_keys = subscription::source_result_keys(config, &id);
            count = if to_manual {
                subscription::detach_source(config, &id)
            } else {
                subscription::remove_source_content(config, &id)
            };
            Ok((Vec::new(), delete_keys))
        })
        .await
        .map_err(|error| ApiError::internal(format!("{error:#}")))?;
    tracing::info!(source = %id, channels = count, to_manual, "订阅内容已清理");
    Ok(Json(json!({
        "ok": true,
        "channels": count,
        "to_manual": to_manual,
    })))
}

/// `POST /api/panel/subs/:id/backfill-mode`——按源默认回填未设置模式的同步频道。
pub async fn panel_backfill_mode(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<Value>, ApiError> {
    let source = state
        .snapshot()
        .playlist
        .sources
        .iter()
        .find(|source| source.id == id)
        .cloned()
        .ok_or_else(|| ApiError::not_found("Source not found"))?;
    if source.mode != "sync" {
        return Err(ApiError::bad_request("只有托管源可以回填频道模式"));
    }

    let mut updated = 0;
    let mut modes = std::collections::BTreeMap::new();
    state
        .mutate(|config| {
            let result = subscription::backfill_modes(config, &id);
            updated = result.0;
            modes = result.1;
            Ok(())
        })
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;

    Ok(Json(json!({
        "ok": true,
        "updated": updated,
        "modes": modes,
    })))
}

/// 抽样条数上限。
const SAMPLE_LIMIT: usize = 5;

fn strings(input: &Value, key: &str) -> Vec<String> {
    input
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn validate_url(url: &str) -> Result<(), ApiError> {
    if url.starts_with("http://") || url.starts_with("https://") {
        Ok(())
    } else {
        Err(ApiError::bad_request("url 必须是 http(s) 地址"))
    }
}

/// 按源模式抓取：托管源用同步超时，聚合源用固定短超时。
///
/// 请求头与代理都生效。「读取分组」与「预检」共用，避免同一源两个按钮
/// 拿到不同结果。
pub(crate) async fn fetch_for(
    state: &Arc<AppState>,
    source: &crate::config::model::PlaylistSource,
    playlist: &crate::config::model::PlaylistCfg,
) -> Result<String, ApiError> {
    let result = if source.mode == "sync" {
        subscription::fetch(state, source, playlist).await
    } else {
        subscription::fetch_bounded(
            state,
            source,
            Duration::from_secs(subscription::AGGREGATE_FETCH_TIMEOUT_SECS),
            subscription::MAX_BODY_BYTES,
        )
        .await
    };
    result.map_err(|error| ApiError::bad_gateway(format!("{error:#}")))
}

/// 在阻塞线程解析并计算预检。大源重算不占异步运行时。
async fn compute_preview(
    text: Arc<str>,
    source: PreviewSource,
    global_exclude: Vec<String>,
    sample_limit: usize,
    row_limit: usize,
    original_group: Option<String>,
) -> Result<(Vec<m3u::Entry>, subs::PreviewResult), ApiError> {
    tokio::task::spawn_blocking(move || {
        let entries = m3u::parse_auto(&text);
        let result = subs::preview_with_scope(
            &entries,
            &source,
            &global_exclude,
            sample_limit,
            row_limit,
            original_group.as_deref(),
        );
        (entries, result)
    })
    .await
    .map_err(|error| ApiError::internal(format!("预览计算失败：{error}")))
}

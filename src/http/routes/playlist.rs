//! 订阅聚合配置：读写 `[playlist]`。
//!
//! 聚合清单本身由 `GET /playlist.m3u` 提供；本模块只管理源与过滤规则。
//! 单源增删改只改 `config.playlist`，不读取或回写整份 `config.groups`。

use std::{collections::HashMap, sync::Arc};

use axum::{
    extract::{Path, Query, State},
    Json,
};
use serde_json::{json, Value};

use crate::{
    config::model::{Config, PlaylistCfg, PlaylistSource},
    http::{error::ApiError, ext::PanelAuth},
    source_profile,
    state::AppState,
    subscription,
};

/// `GET /api/panel/playlist`。
pub async fn get(PanelAuth(_): PanelAuth, State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!(state.snapshot().playlist))
}

/// `PUT /api/panel/playlist`——全量替换。
pub async fn update(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let has_group_matches = body.get("group_matches").is_some();
    let mut cfg: PlaylistCfg = serde_json::from_value(body)
        .map_err(|error| ApiError::bad_request(format!("配置字段不合法：{error}")))?;
    crate::config::validate_group_matches_elements(&cfg.group_matches)
        .map_err(|issue| ApiError::bad_request_json(issue.to_json()))?;
    if !has_group_matches {
        cfg.group_matches = state.snapshot().playlist.group_matches.clone();
    }
    for rule in &mut cfg.group_matches {
        rule.normalize();
    }
    crate::config::validate_group_matches_detailed(&cfg.group_matches)
        .map_err(|issue| ApiError::bad_request_json(issue.to_json()))?;
    cfg.merge_ttl_secs = cfg.merge_ttl_secs.clamp(30, 86_400);
    if cfg.merge_position != "top" && cfg.merge_position != "bottom" {
        return Err(ApiError::bad_request("merge_position 只能是 top 或 bottom"));
    }
    for source in &mut cfg.sources {
        normalize_source(source)?;
    }
    // 先校验候选配置。失败返回 400，不能走到保存阶段变成 500。
    // 与 `mutate`/`store.save` 一致：先补默认值再校验，空字符串不算错误。
    let mut candidate = (*state.snapshot()).clone();
    candidate.playlist = cfg.clone();
    candidate.normalize();
    crate::config::validate(&candidate)
        .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
    // 全量替换同样遵守「进入托管后立即同步」：清掉旧计时。
    let previous: HashMap<String, String> = state
        .snapshot()
        .playlist
        .sources
        .iter()
        .map(|source| (source.id.clone(), source.mode.clone()))
        .collect();
    let entered_sync: Vec<String> = candidate
        .playlist
        .sources
        .iter()
        .filter(|source| source.mode == "sync")
        .filter(|source| previous.get(&source.id).map(String::as_str) != Some("sync"))
        .map(|source| source.id.clone())
        .collect();
    state
        .mutate(|config| {
            config.playlist = cfg.clone();
            Ok(())
        })
        .await
        .map_err(|error| ApiError::internal(format!("{error:#}")))?;
    for id in entered_sync {
        state.sources.update_status(&id, |status| {
            status.last_try = 0;
            status.error = None;
        });
    }
    Ok(Json(json!({ "ok": true })))
}

/// `PUT /api/panel/playlist/settings`——只保存全局设置，保留源列表。
pub async fn update_settings(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let has_group_matches = body.get("group_matches").is_some();
    let mut cfg: PlaylistCfg = serde_json::from_value(body)
        .map_err(|error| ApiError::bad_request(format!("配置字段不合法：{error}")))?;
    crate::config::validate_group_matches_elements(&cfg.group_matches)
        .map_err(|issue| ApiError::bad_request_json(issue.to_json()))?;
    if !has_group_matches {
        cfg.group_matches = state.snapshot().playlist.group_matches.clone();
    }
    for rule in &mut cfg.group_matches {
        rule.normalize();
    }
    crate::config::validate_group_matches_detailed(&cfg.group_matches)
        .map_err(|issue| ApiError::bad_request_json(issue.to_json()))?;
    if cfg.merge_position != "top" && cfg.merge_position != "bottom" {
        return Err(ApiError::bad_request("merge_position 只能是 top 或 bottom"));
    }
    // 先校验候选配置。失败返回 400，不能走到保存阶段变成 500。
    let mut candidate = (*state.snapshot()).clone();
    source_profile::apply_global_settings(&mut candidate.playlist, &cfg);
    candidate.normalize();
    crate::config::validate(&candidate)
        .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;

    state
        .mutate(|config| {
            // 只改全局字段。并发修改的其他字段（如源列表）保持不动。
            source_profile::apply_global_settings(&mut config.playlist, &cfg);
            Ok(())
        })
        .await
        .map_err(map_internal)?;
    Ok(Json(json!({ "ok": true })))
}

/// `POST /api/panel/playlist/sources`——新建一个源。
pub async fn create_source(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(mut source): Json<PlaylistSource>,
) -> Result<Json<Value>, ApiError> {
    if source.id.trim().is_empty() {
        source.id = uuid::Uuid::new_v4().to_string();
    }
    normalize_source(&mut source)?;
    let id = source.id.clone();
    let mut candidate = (*state.snapshot()).clone();
    if candidate.playlist.sources.iter().any(|item| item.id == id) {
        return Err(ApiError::bad_request(format!("订阅源 id 重复: {id}")));
    }
    candidate.playlist.sources.push(source.clone());
    candidate.normalize();
    crate::config::validate(&candidate)
        .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
    let source = candidate
        .playlist
        .sources
        .iter()
        .find(|item| item.id == id)
        .cloned()
        .unwrap_or(source);
    state
        .mutate(|config| {
            config.playlist.sources.push(source.clone());
            Ok(())
        })
        .await
        .map_err(map_internal)?;
    Ok(Json(json!({ "ok": true, "source": source })))
}

/// `GET /api/panel/playlist/profile/export`——导出订阅源配置档案。
pub async fn export_profile(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Query(params): Query<Vec<(String, String)>>,
) -> Result<Json<Value>, ApiError> {
    let ids: Vec<String> = params
        .into_iter()
        .filter(|(key, _)| key == "ids")
        .map(|(_, value)| value)
        .collect();
    let config = state.snapshot();
    let profile = source_profile::export(&config, (!ids.is_empty()).then_some(ids.as_slice()))
        .map_err(|message| ApiError::not_found(message))?;
    serde_json::to_value(profile)
        .map(Json)
        .map_err(|error| ApiError::internal(format!("序列化配置档案失败：{error}")))
}

/// `POST /api/panel/playlist/profile/inspect`——预检配置档案。
pub async fn inspect_profile(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let config = state.snapshot();
    let profile = source_profile::parse_and_validate(&config, &body)
        .map_err(|message| ApiError::bad_request(message))?;
    let report = source_profile::inspect(&config, &profile);
    serde_json::to_value(report)
        .map(Json)
        .map_err(|error| ApiError::internal(format!("序列化预检结果失败：{error}")))
}

/// `POST /api/panel/playlist/profile/import`——按决策导入配置档案。
pub async fn import_profile(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let request: source_profile::ImportRequest = serde_json::from_value(body)
        .map_err(|error| ApiError::bad_request(format!("导入请求字段不合法：{error}")))?;
    let Some(profile_value) = request.profile.clone() else {
        return Err(ApiError::bad_request("缺少 profile"));
    };
    // 与删除源一致：启用 ffprobe 时在取锁前预热可用性缓存。
    let initial = state.snapshot();
    if initial.quality.ffprobe {
        state.ffprobe_ready().await;
    }
    drop(initial);
    let _admission = state.admission_lock.lock().await;
    let snapshot = state.snapshot();
    let profile = source_profile::parse_and_validate(&snapshot, &profile_value)
        .map_err(|message| ApiError::bad_request(message))?;
    let plan =
        source_profile::plan_import(&snapshot, &profile, &request).map_err(
            |error| match error {
                source_profile::PlanError::BadRequest(message) => ApiError::bad_request(message),
                source_profile::PlanError::Conflict(message) => ApiError::conflict(message),
            },
        )?;
    // 先校验候选配置。失败返回 400，不进入写入。
    let mut candidate = (*snapshot).clone();
    if let Some(globals) = &plan.profile {
        source_profile::apply_global_settings(&mut candidate.playlist, globals);
    }
    for op in &plan.operations {
        match op {
            source_profile::ImportOp::Skip { .. } => {}
            source_profile::ImportOp::Create { source, .. } => {
                candidate.playlist.sources.push(source.clone());
            }
            source_profile::ImportOp::Overwrite { id, source, .. } => {
                if let Some(slot) = candidate
                    .playlist
                    .sources
                    .iter_mut()
                    .find(|item| &item.id == id)
                {
                    *slot = source.clone();
                }
            }
        }
    }
    candidate.normalize();
    crate::config::validate(&candidate)
        .map_err(|error| ApiError::bad_request(format!("导入后的配置不合法：{error:#}")))?;

    let mut detached = 0usize;
    let mut forget_channels: Vec<(String, String)> = Vec::new();
    let profile_for_mutation = plan.profile.clone();
    let ops_for_mutation = plan.operations.clone();
    state
        .mutate_admission_full_locked(&[], |config| {
            if let Some(globals) = &profile_for_mutation {
                source_profile::apply_global_settings(&mut config.playlist, globals);
            }
            let mut delete_keys = Vec::new();
            for op in &ops_for_mutation {
                match op {
                    source_profile::ImportOp::Skip { .. } => {}
                    source_profile::ImportOp::Create { source, .. } => {
                        config.playlist.sources.push(source.clone());
                    }
                    source_profile::ImportOp::Overwrite {
                        id,
                        source,
                        keep_content,
                        ..
                    } => {
                        let effects =
                            replace_source_with_effects(config, id, source.clone(), *keep_content)?;
                        delete_keys.extend(effects.delete_keys);
                        forget_channels.extend(effects.forget_channels);
                        detached += effects.detached;
                    }
                }
            }
            Ok((Vec::new(), delete_keys))
        })
        .map_err(map_internal)?;
    for (gid, cid) in forget_channels {
        state.quality.forget(&gid, &cid);
    }
    let current = state.snapshot();
    for op in &plan.operations {
        let source_profile::ImportOp::Overwrite { id, source, .. } = op else {
            continue;
        };
        let Some(old) = snapshot.playlist.sources.iter().find(|item| &item.id == id) else {
            continue;
        };
        if old.mode != source.mode {
            let mode = source.mode.clone();
            state.sources.update_status(id, |status| {
                *status = crate::subs::SourceStatus {
                    mode,
                    ..Default::default()
                };
            });
            if source.mode == "sync" {
                state
                    .sources
                    .update_status(id, |status| status.last_try = 0);
            }
        }
        let still_active = current.groups.iter().any(|group| {
            group.channels.iter().any(|channel| {
                channel.source_id == *id
                    && crate::quality::rules::effective_rules(&current, group, channel).enabled
            })
        });
        if !still_active {
            state.sources.update_status(id, clear_gate);
        }
        if old.url.trim() != source.url.trim()
            || old.headers != source.headers
            || old.proxy != source.proxy
            || old.mode != source.mode
        {
            let fingerprint = crate::preview_snapshot::fingerprint(source);
            state
                .preview_snapshots
                .clear_source_changed(id, &fingerprint);
        }
    }
    let mut imported = 0usize;
    let mut overwritten = 0usize;
    let mut skipped = 0usize;
    for op in &plan.operations {
        match op {
            source_profile::ImportOp::Skip { .. } => skipped += 1,
            source_profile::ImportOp::Create { .. } => imported += 1,
            source_profile::ImportOp::Overwrite { .. } => overwritten += 1,
        }
    }
    Ok(Json(json!({
        "ok": true,
        "imported": imported,
        "overwritten": overwritten,
        "skipped": skipped,
        "new_ids": plan.remapped,
        "applied_profile": plan.profile.is_some(),
        "disabled_rules": plan.disabled_rules,
        "mapped_groups": plan.mapped_groups,
        "detached_channels": detached,
    })))
}

/// 一个源替换带来的质量副作用。
struct SourceEffects {
    delete_keys: Vec<String>,
    forget_channels: Vec<(String, String)>,
    detached: usize,
}

/// 用新配置替换已有源，并返回需要清理的质量键与内容变化。
///
/// 单源保存与配置档案导入共用。调用方持有配置写锁。
fn replace_source_with_effects(
    config: &mut Config,
    id: &str,
    source: PlaylistSource,
    keep_content: bool,
) -> anyhow::Result<SourceEffects> {
    let existing_mode = config
        .playlist
        .sources
        .iter()
        .find(|item| item.id == id)
        .map(|item| item.mode.clone())
        .unwrap_or_default();
    let content = subscription::content_count(config, id);
    let leaves_sync = existing_mode == "sync" && source.mode != "sync";
    let mut delete_keys = if leaves_sync {
        subscription::source_result_keys(config, id)
    } else {
        Vec::new()
    };
    // 替换前记录该源仍参与检测的频道。替换后按新配置重算，
    // 只清理结论从参与变为免检的频道。
    let active: Vec<(String, String, String)> = config
        .groups
        .iter()
        .flat_map(|group| {
            group
                .channels
                .iter()
                .filter(|channel| channel.source_id == id)
                .filter(|channel| crate::quality::exempt::channel(config, group, channel).is_none())
                .map(|channel| {
                    (
                        group.id.clone(),
                        channel.id.clone(),
                        channel.source_key.clone(),
                    )
                })
        })
        .collect();
    let Some(slot) = config
        .playlist
        .sources
        .iter_mut()
        .find(|item| item.id == id)
    else {
        anyhow::bail!("订阅源不存在: {id}");
    };
    *slot = source;
    let mut forget_channels = Vec::new();
    for (gid, cid, source_key) in active {
        let Some(group) = config.group(&gid) else {
            continue;
        };
        let Some(channel) = group.channels.iter().find(|channel| channel.id == cid) else {
            continue;
        };
        if crate::quality::exempt::channel(config, group, channel).is_some() {
            delete_keys.push(format!("sync:{id}:{source_key}"));
            forget_channels.push((gid, cid));
        }
    }
    let detached = if leaves_sync && content > 0 {
        if keep_content {
            subscription::detach_source(config, id)
        } else {
            subscription::remove_source_content(config, id)
        }
    } else {
        0
    };
    Ok(SourceEffects {
        delete_keys,
        forget_channels,
        detached,
    })
}

/// `PUT /api/panel/playlist/sources/:id`——保存一个源。
///
/// `?keep_content=1` 保留为手工；`0` 一并删除。源不再托管且已有内容时，
/// 缺少该参数返回 `409`，`code=content_exists`。
pub async fn update_source(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    Json(mut source): Json<PlaylistSource>,
) -> Result<Json<Value>, ApiError> {
    source.id = id.clone();
    normalize_source(&mut source)?;
    let keep = params
        .get("keep_content")
        .map(|value| !(value == "0" || value == "false"));
    let snapshot = state.snapshot();
    let Some(existing) = snapshot
        .playlist
        .sources
        .iter()
        .find(|item| item.id == id)
        .cloned()
    else {
        return Err(ApiError::not_found("订阅源不存在"));
    };
    let content = subscription::content_count(&snapshot, &id);
    let leaves_sync = existing.mode == "sync" && source.mode != "sync";
    if leaves_sync && content > 0 && keep.is_none() {
        return Err(content_exists(content));
    }

    let mut candidate = (*snapshot).clone();
    if let Some(slot) = candidate
        .playlist
        .sources
        .iter_mut()
        .find(|item| item.id == id)
    {
        *slot = source.clone();
    }
    candidate.normalize();
    crate::config::validate(&candidate)
        .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
    let source = candidate
        .playlist
        .sources
        .iter()
        .find(|item| item.id == id)
        .cloned()
        .unwrap_or(source);

    let mut detached = 0;
    let mut forget_channels: Vec<(String, String)> = Vec::new();
    let keep_content = keep != Some(false);
    state
        .mutate_admission_full(&[], |config| {
            let effects = replace_source_with_effects(config, &id, source.clone(), keep_content)?;
            detached = effects.detached;
            forget_channels = effects.forget_channels;
            Ok((Vec::new(), effects.delete_keys))
        })
        .await
        .map_err(map_internal)?;
    for (gid, cid) in forget_channels {
        state.quality.forget(&gid, &cid);
    }
    // 切换模式后，旧状态只属于旧模式。清空计数与提醒，避免聚合行显示托管状态。
    if existing.mode != source.mode {
        let mode = source.mode.clone();
        state.sources.update_status(&id, |status| {
            *status = crate::subs::SourceStatus {
                mode,
                ..Default::default()
            };
        });
        // 首次进入托管：清掉旧计时，调度器下一轮立即补跑。
        if source.mode == "sync" {
            state
                .sources
                .update_status(&id, |status| status.last_try = 0);
        }
    }
    // 源没有任何参与质量检测的频道时，旧的暂停状态不再成立。
    // 更具体的分组或频道可以强制参与，所以不能只看源级三态。
    let current = state.snapshot();
    let still_active = current.groups.iter().any(|group| {
        group.channels.iter().any(|channel| {
            channel.source_id == id
                && crate::quality::rules::effective_rules(&current, group, channel).enabled
        })
    });
    if !still_active {
        state.sources.update_status(&id, clear_gate);
    }
    if existing.url.trim() != source.url.trim()
        || existing.headers != source.headers
        || existing.proxy != source.proxy
        || existing.mode != source.mode
    {
        // 保留与新参数一致的快照。用户可能先读取再保存。
        let fingerprint = crate::preview_snapshot::fingerprint(&source);
        state
            .preview_snapshots
            .clear_source_changed(&id, &fingerprint);
    }
    Ok(Json(json!({
        "ok": true,
        "source": source,
        "detached": detached,
    })))
}

/// `POST /api/panel/playlist/sources/:id/disable`——停用源。
pub async fn disable_source(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let keep_channels = body
        .get("keep_channels")
        .and_then(Value::as_bool)
        .ok_or_else(|| ApiError::bad_request("keep_channels 必须是布尔值"))?;
    // 钩子读取缓存的 ffprobe 可用性。启用 ffprobe 时必须在取锁前预热，
    // 否则冷缓存会让缓存键清理走错分支；未启用时不做任何探测。
    let initial = state.snapshot();
    if initial.quality.ffprobe {
        state.ffprobe_ready().await;
    }
    drop(initial);
    let _admission = state.admission_lock.lock().await;
    let snapshot = state.snapshot();
    if !snapshot
        .playlist
        .sources
        .iter()
        .any(|source| source.id == id)
    {
        return Err(ApiError::not_found("订阅源不存在"));
    }
    // 在改配置前记下是否正在同步。停用一个正在同步的源等于取消本轮。
    let was_syncing = state
        .sources
        .statuses()
        .get(&id)
        .is_some_and(|status| status.syncing);
    let removed: Vec<(String, String, String, String, String, String, String)> = snapshot
        .groups
        .iter()
        .flat_map(|group| {
            group
                .channels
                .iter()
                .filter(|channel| channel.source_id == id)
                .map(|channel| {
                    (
                        group.id.clone(),
                        group.name.clone(),
                        channel.id.clone(),
                        channel.name.clone(),
                        channel.source_key.clone(),
                        crate::quality::admission::url_hash_hex(&channel.url),
                        channel.url.clone(),
                    )
                })
        })
        .collect();
    let now = crate::schedule::now_epoch();
    let (generation, results) = if keep_channels {
        (None, Vec::new())
    } else {
        // 停用事件使源代次递增；结果代次必须高于旧结果才能覆盖旧准入行。
        let prior = state.task_store.source_generation_for(&id);
        let max_existing = state
            .quality_store
            .max_source_generation(&id)
            .map_err(map_internal)?;
        let generation = prior.max(max_existing).saturating_add(1);
        let results = removed
            .iter()
            .map(|(gid, group_name, cid, name, source_key, url_hash, url)| {
                crate::quality::store::QualityResult {
                    key: format!("sync:{id}:{source_key}"),
                    scope: "sync".into(),
                    source_id: id.clone(),
                    source_key: source_key.clone(),
                    gid: gid.clone(),
                    cid: cid.clone(),
                    name: name.clone(),
                    target_group: group_name.clone(),
                    url_hash: url_hash.clone(),
                    url: url.clone(),
                    action: "removed".into(),
                    reason: "source_disabled".into(),
                    ok: false,
                    checked_at: now,
                    measured_at: now,
                    cached: false,
                    source_generation: generation,
                    attempts: 0,
                    guard_scope: "source".into(),
                    ..Default::default()
                }
            })
            .collect();
        (Some(generation), results)
    };
    state
        .mutate_admission_locked(&[], |config| {
            let source = config
                .playlist
                .sources
                .iter_mut()
                .find(|source| source.id == id)
                .ok_or_else(|| anyhow::anyhow!("订阅源不存在"))?;
            source.enabled = false;
            if !keep_channels {
                subscription::remove_source_content(config, &id);
            }
            Ok(results)
        })
        .map_err(map_internal)?;
    if let Some(generation) = generation {
        state
            .task_store
            .raise_source_generation(&id, generation, now)
            .map_err(map_internal)?;
    }
    if !keep_channels {
        for (gid, _, cid, _, _, _, _) in removed {
            state.quality.forget(&gid, &cid);
        }
    }
    state.sources.update_status(&id, |status| {
        clear_gate(status);
        // 停用是同步的取消信号。保留取消终态，避免清空后界面显示空阶段。
        if was_syncing {
            status.gate_phase = "cancelled".into();
        }
    });
    Ok(Json(json!({ "ok": true, "keep_channels": keep_channels })))
}

/// `POST /api/panel/playlist/sources/:id/enable`——启用源，sync 源会排入同步。
pub async fn enable_source(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let snapshot = state.snapshot();
    let source = snapshot
        .playlist
        .sources
        .iter()
        .find(|source| source.id == id)
        .cloned()
        .ok_or_else(|| ApiError::not_found("订阅源不存在"))?;
    state
        .mutate(|config| {
            let source = config
                .playlist
                .sources
                .iter_mut()
                .find(|source| source.id == id)
                .ok_or_else(|| anyhow::anyhow!("订阅源不存在"))?;
            source.enabled = true;
            Ok(())
        })
        .await
        .map_err(|error| ApiError::internal(format!("{error:#}")))?;
    let queued = source.mode == "sync";
    if queued {
        let state = state.clone();
        let id = id.clone();
        tokio::spawn(async move {
            if let Err(error) = subscription::sync_source(&state, &id, false).await {
                tracing::warn!(source = %id, %error, "启用源后同步失败");
            }
        });
    }
    Ok(Json(json!({ "ok": true, "queued": queued })))
}

fn clear_gate(status: &mut crate::subs::SourceStatus) {
    status.gate_phase.clear();
    status.gate_cursor.clear();
    status.gate_remaining = 0;
    status.gate_paused = false;
    status.gate_pause_reason.clear();
    status.gate_truncated = false;
}

/// `DELETE /api/panel/playlist/sources/:id`——删除源。
///
/// 默认保留内容为手工。`?keep_content=0` 一并删除。已有内容且未给参数时
/// 返回 `409`，`code=content_exists`。
pub async fn delete_source(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let keep = params
        .get("keep_content")
        .map(|value| !(value == "0" || value == "false"));
    // 与停用路径一致：启用 ffprobe 时在取锁前预热可用性缓存。
    let initial = state.snapshot();
    if initial.quality.ffprobe {
        state.ffprobe_ready().await;
    }
    drop(initial);
    let _admission = state.admission_lock.lock().await;
    let snapshot = state.snapshot();
    if !snapshot.playlist.sources.iter().any(|item| item.id == id) {
        return Err(ApiError::not_found("订阅源不存在"));
    }
    let content = subscription::content_count(&snapshot, &id);
    if content > 0 && keep.is_none() {
        return Err(content_exists(content));
    }
    let to_manual = keep.unwrap_or(true);
    let removal_generation = if to_manual {
        0
    } else {
        // 源删除同样使代次前移，保证写出的 source_removed 覆盖旧队列结果。
        let prior = state.task_store.source_generation_for(&id);
        let max_existing = state
            .quality_store
            .max_source_generation(&id)
            .map_err(map_internal)?;
        prior.max(max_existing).saturating_add(1)
    };
    let mut detached = 0;
    state
        .mutate_admission_full_locked(&[], |config| {
            let now = crate::schedule::now_epoch();
            let channels: Vec<(String, String, String, String, String, String, String)> = config
                .groups
                .iter()
                .flat_map(|group| {
                    group
                        .channels
                        .iter()
                        .filter(|channel| channel.source_id == id)
                        .map(|channel| {
                            (
                                group.id.clone(),
                                group.name.clone(),
                                channel.id.clone(),
                                channel.name.clone(),
                                channel.source_key.clone(),
                                crate::quality::admission::url_hash_hex(&channel.url),
                                channel.url.clone(),
                            )
                        })
                })
                .collect();
            config.playlist.sources.retain(|item| item.id != id);
            for rule in &mut config.playlist.group_matches {
                rule.sources.retain(|source_id| source_id != &id);
            }
            if content > 0 {
                detached = if to_manual {
                    subscription::detach_source(config, &id)
                } else {
                    subscription::remove_source_content(config, &id)
                };
            }
            let mut results = Vec::new();
            let mut delete_keys = Vec::new();
            for (gid, group_name, cid, name, source_key, url_hash, url) in channels {
                let sync_key = format!("sync:{id}:{source_key}");
                if to_manual {
                    delete_keys.push(sync_key);
                    results.push(crate::quality::store::QualityResult {
                        key: format!("channel:{gid}/{cid}"),
                        scope: "manual".into(),
                        gid,
                        cid,
                        name,
                        target_group: group_name,
                        url_hash,
                        url,
                        action: "kept".into(),
                        reason: "source_removed".into(),
                        ok: true,
                        checked_at: now,
                        measured_at: now,
                        cached: false,
                        source_generation: 0,
                        attempts: 0,
                        guard_scope: "source".into(),
                        ..Default::default()
                    });
                } else {
                    results.push(crate::quality::store::QualityResult {
                        key: sync_key,
                        scope: "sync".into(),
                        source_id: id.clone(),
                        source_key,
                        gid,
                        cid,
                        name,
                        target_group: group_name,
                        url_hash,
                        url,
                        action: "source_removed".into(),
                        reason: "source_removed".into(),
                        ok: false,
                        checked_at: now,
                        measured_at: now,
                        cached: false,
                        source_generation: removal_generation,
                        attempts: 0,
                        guard_scope: "source".into(),
                        ..Default::default()
                    });
                }
            }
            Ok((results, delete_keys))
        })
        .map_err(map_internal)?;
    state.sources.update_status(&id, clear_gate);
    state.preview_snapshots.clear_source(&id);
    Ok(Json(json!({
        "ok": true,
        "channels": detached,
        "to_manual": to_manual,
    })))
}

fn content_exists(channels: usize) -> ApiError {
    ApiError::conflict_body(json!({
        "error": format!("该源已有 {channels} 个频道。请选择保留为手工或一并删除"),
        "code": "content_exists",
        "channels": channels,
    }))
}

fn normalize_source(source: &mut PlaylistSource) -> Result<(), ApiError> {
    // 空字符串按默认值处理，与整份配置保存一致。
    source.normalize();
    source.name = source.name.trim().to_string();
    source.url = source.url.trim().to_string();
    if source.enabled && !(source.url.starts_with("http://") || source.url.starts_with("https://"))
    {
        return Err(ApiError::bad_request(format!(
            "源 {} 的 url 必须是 HTTP(S)",
            source.name
        )));
    }
    if source.id.trim().is_empty() {
        source.id = uuid::Uuid::new_v4().to_string();
    }
    Ok(())
}

fn map_internal(error: anyhow::Error) -> ApiError {
    ApiError::internal(format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, path::PathBuf, sync::Arc};

    use axum::extract::{Path, Query, State};
    use serde_json::json;

    use super::*;
    use crate::{
        config::model::{Channel, Config, Group, PlaylistSource},
        quality::{
            admission::url_hash_hex,
            store::QualityResult,
            task_store::{SourceState, TaskStore},
        },
    };

    struct Fixture {
        state: Arc<AppState>,
        dir: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn fixture() -> Fixture {
        fixture_with_ffprobe(false)
    }

    fn fixture_with_ffprobe(ffprobe: bool) -> Fixture {
        let dir = std::env::temp_dir().join(format!("tvb-playlist-{}", uuid::Uuid::new_v4()));
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.ffprobe = ffprobe;
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            name: "上游".into(),
            url: "http://up/list.m3u8".into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        config.groups.push(Group {
            id: "g1".into(),
            name: "分组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            source_group: "分组".into(),
            channels: vec![Channel {
                id: "c1".into(),
                name: "频道".into(),
                url: "http://up/c1.m3u8".into(),
                source_id: "s1".into(),
                source_key: "k1".into(),
                sync_follow: true,
                ..Channel::default()
            }],
            ..Group::default()
        });
        let state = Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                config,
                Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        Fixture { state, dir }
    }

    fn seed_source_state(state: &AppState, generation: u64) {
        let config = state.snapshot();
        let source = config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == "s1")
            .expect("源");
        let plan_hash = crate::quality::identity::plan_hash(&config, source);
        let now = crate::schedule::now_epoch();
        state
            .task_store
            .with_tx(|tx| {
                TaskStore::put_source_state_tx(
                    tx,
                    &SourceState {
                        source_id: "s1".into(),
                        incarnation: "inc".into(),
                        generation,
                        plan_hash,
                        resync_due: 0,
                        recovery_attempts: 0,
                        recovery_next_due: 0,
                        updated_at: now,
                    },
                )
            })
            .expect("写入源状态");
    }

    fn seed_admitted_result(state: &AppState, generation: u64, checked_at: i64) {
        let url = "http://up/c1.m3u8";
        state
            .quality_store
            .upsert(&QualityResult {
                key: "sync:s1:k1".into(),
                scope: "sync".into(),
                source_id: "s1".into(),
                source_key: "k1".into(),
                gid: "g1".into(),
                cid: "c1".into(),
                name: "频道".into(),
                target_group: "分组".into(),
                url_hash: url_hash_hex(url),
                url: url.into(),
                action: "admitted".into(),
                reason: "pass".into(),
                ok: true,
                checked_at,
                measured_at: checked_at,
                source_generation: generation,
                guard_scope: "source".into(),
                ..QualityResult::default()
            })
            .expect("写入旧结果");
    }

    #[tokio::test]
    async fn disable_source_removal_supersedes_generation() {
        let fixture = fixture();
        let state = fixture.state.clone();
        let old = crate::schedule::now_epoch() - 60;
        // 只播种旧代次结果，验证补出的代次仍能覆盖旧队列行。
        seed_admitted_result(&state, 2, old);

        let response = disable_source(
            PanelAuth("token".into()),
            State(state.clone()),
            Path("s1".into()),
            Json(json!({ "keep_channels": false })),
        )
        .await
        .expect("停用源");
        assert_eq!(response.0["ok"], true);
        assert!(!state.snapshot().playlist.sources[0].enabled);
        assert!(state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .all(|channel| channel.source_id != "s1"));
        let result = state
            .quality_store
            .get("sync:s1:k1")
            .expect("读取结果")
            .expect("结果仍存在");
        assert_eq!(result.action, "removed");
        assert_eq!(result.reason, "source_disabled");
        assert_eq!(result.source_generation, 3);
        assert_eq!(state.task_store.source_generation_for("s1"), 3);
    }

    #[tokio::test]
    async fn delete_source_removal_supersedes_generation() {
        let fixture = fixture();
        let state = fixture.state.clone();
        let old = crate::schedule::now_epoch() - 60;
        seed_source_state(&state, 2);
        seed_admitted_result(&state, 2, old);

        let mut params = HashMap::new();
        params.insert("keep_content".to_string(), "0".to_string());
        let _ = delete_source(
            PanelAuth("token".into()),
            State(state.clone()),
            Path("s1".into()),
            Query(params),
        )
        .await
        .expect("删除源");
        assert!(state
            .snapshot()
            .playlist
            .sources
            .iter()
            .all(|source| source.id != "s1"));
        assert!(state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .all(|channel| channel.source_id != "s1"));
        let result = state
            .quality_store
            .get("sync:s1:k1")
            .expect("读取结果")
            .expect("removal 结果应 supersede 旧准入行");
        assert_eq!(result.action, "source_removed");
        assert_eq!(result.reason, "source_removed");
        assert!(result.source_generation > 2, "代次必须高于旧队列行");
        assert!(state.task_store.source_state("s1").unwrap().is_none());
    }

    #[tokio::test]
    async fn delete_source_detach_visible_manual_result() {
        let fixture = fixture();
        let state = fixture.state.clone();
        let old = crate::schedule::now_epoch() - 60;
        seed_source_state(&state, 2);
        seed_admitted_result(&state, 2, old);

        let mut params = HashMap::new();
        params.insert("keep_content".to_string(), "1".to_string());
        let _ = delete_source(
            PanelAuth("token".into()),
            State(state.clone()),
            Path("s1".into()),
            Query(params),
        )
        .await
        .expect("删除源并转手工");
        let config = state.snapshot();
        let channel = config
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .find(|channel| channel.id == "c1")
            .expect("频道保留为手工");
        assert!(channel.source_id.is_empty());
        assert!(
            state.quality_store.get("sync:s1:k1").unwrap().is_none(),
            "转手工应清理旧同步结果键"
        );
        let manual = state
            .quality_store
            .get("channel:g1/c1")
            .expect("读取手工结果")
            .expect("手工 kept 结果可见");
        assert_eq!(manual.action, "kept");
        assert_eq!(manual.reason, "source_removed");
        assert_eq!(manual.scope, "manual");
        assert_eq!(manual.source_generation, 0);
    }

    #[tokio::test]
    async fn playlist_routes_warm_ffprobe_before_lock() {
        let disable_fixture = fixture_with_ffprobe(true);
        let disable_state = disable_fixture.state.clone();
        *disable_state.ffprobe_ready.write().await = None;
        let _ = disable_source(
            PanelAuth("token".into()),
            State(disable_state.clone()),
            Path("s1".into()),
            Json(json!({ "keep_channels": false })),
        )
        .await
        .expect("停用源");
        let warmed = *disable_state.ffprobe_ready.read().await;
        assert!(
            warmed.is_some(),
            "启用 ffprobe 时停用路由必须在取锁前预热可用性缓存"
        );

        let delete_fixture = fixture_with_ffprobe(true);
        let delete_state = delete_fixture.state.clone();
        *delete_state.ffprobe_ready.write().await = None;
        let mut params = HashMap::new();
        params.insert("keep_content".to_string(), "0".to_string());
        let _ = delete_source(
            PanelAuth("token".into()),
            State(delete_state.clone()),
            Path("s1".into()),
            Query(params),
        )
        .await
        .expect("删除源");
        let warmed = *delete_state.ffprobe_ready.read().await;
        assert!(
            warmed.is_some(),
            "启用 ffprobe 时删除路由必须在取锁前预热可用性缓存"
        );
    }

    #[tokio::test]
    async fn playlist_routes_skip_ffprobe_when_disabled() {
        let disable_fixture = fixture_with_ffprobe(false);
        let disable_state = disable_fixture.state.clone();
        *disable_state.ffprobe_ready.write().await = None;
        let _ = disable_source(
            PanelAuth("token".into()),
            State(disable_state.clone()),
            Path("s1".into()),
            Json(json!({ "keep_channels": false })),
        )
        .await
        .expect("停用源");
        assert_eq!(
            *disable_state.ffprobe_ready.read().await,
            None,
            "关闭 ffprobe 时停用路由不得触发可用性检测"
        );

        let delete_fixture = fixture_with_ffprobe(false);
        let delete_state = delete_fixture.state.clone();
        *delete_state.ffprobe_ready.write().await = None;
        let mut params = HashMap::new();
        params.insert("keep_content".to_string(), "0".to_string());
        let _ = delete_source(
            PanelAuth("token".into()),
            State(delete_state.clone()),
            Path("s1".into()),
            Query(params),
        )
        .await
        .expect("删除源");
        assert_eq!(
            *delete_state.ffprobe_ready.read().await,
            None,
            "关闭 ffprobe 时删除路由不得触发可用性检测"
        );
    }

    #[test]
    fn preview_row_status_prefers_blocked_and_duplicate_over_already() {
        assert_eq!(preview_row_status(true, false, false, true, true), "fixed");
        assert_eq!(
            preview_row_status(false, false, false, false, true),
            "blocked"
        );
        assert_eq!(
            preview_row_status(false, false, true, false, true),
            "blocked"
        );
        assert_eq!(
            preview_row_status(false, true, true, true, true),
            "duplicate"
        );
        assert_eq!(
            preview_row_status(false, true, true, false, true),
            "already"
        );
        assert_eq!(preview_row_status(false, true, true, false, false), "move");
    }

    #[test]
    fn replace_source_missing_returns_error() {
        let mut config = Config::default();
        let source = PlaylistSource {
            id: "missing".into(),
            name: "源".into(),
            url: "http://up/a.m3u".into(),
            ..PlaylistSource::default()
        };
        let result = replace_source_with_effects(&mut config, "missing", source, true);
        assert!(result.is_err(), "缺少源时不能静默成功");
    }
}

/// 归类预览行状态。过滤与地址冲突优先于「已在目标组」。
fn preview_row_status(
    fixed: bool,
    visible: bool,
    member: bool,
    duplicate: bool,
    already: bool,
) -> &'static str {
    if fixed {
        "fixed"
    } else if !visible || !member {
        "blocked"
    } else if duplicate {
        "duplicate"
    } else if already {
        "already"
    } else {
        "move"
    }
}

/// `POST /api/panel/playlist/group-matches/preview`——按规则草稿模拟全局频道匹配。
pub async fn preview_group_matches(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::time::Duration;

    use crate::config::model::GroupMatchRule;

    let raw_rules = body
        .get("rules")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let mut rules: Vec<GroupMatchRule> = serde_json::from_value(raw_rules)
        .map_err(|error| ApiError::bad_request(format!("规则字段不合法：{error}")))?;
    if rules.is_empty() {
        return Err(ApiError::bad_request("至少需要一条规则"));
    }
    crate::config::validate_group_matches_elements(&rules)
        .map_err(|issue| ApiError::bad_request_json(issue.to_json()))?;
    for rule in &mut rules {
        rule.normalize();
    }
    crate::config::validate_group_matches_detailed(&rules)
        .map_err(|issue| ApiError::bad_request_json(issue.to_json()))?;

    let config = state.snapshot();
    let mut ignored: Vec<Value> = Vec::new();
    let requested: Vec<String> = match body.get("source_ids") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect(),
        Some(_) => return Err(ApiError::bad_request("source_ids 必须是数组")),
        None => config
            .playlist
            .sources
            .iter()
            .filter(|source| source.enabled && source.mode == "sync")
            .map(|source| source.id.clone())
            .collect(),
    };
    let mut seen_ids = HashSet::new();
    let mut requested_set = HashSet::new();
    for id in requested {
        if !seen_ids.insert(id.clone()) {
            ignored.push(json!({ "source_id": id, "reason": "duplicate" }));
            continue;
        }
        match config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == id)
        {
            None => ignored.push(json!({ "source_id": id, "reason": "unknown" })),
            Some(source) if source.mode != "sync" => {
                ignored.push(json!({ "source_id": id, "reason": "not_sync" }))
            }
            Some(source) if !source.enabled => {
                ignored.push(json!({ "source_id": id, "reason": "disabled" }))
            }
            Some(source) => {
                requested_set.insert(source.id.clone());
            }
        }
    }
    // 按配置顺序处理，避免跨源去重结果随请求顺序变化。
    let selected: Vec<crate::config::model::PlaylistSource> = config
        .playlist
        .sources
        .iter()
        .filter(|source| requested_set.contains(&source.id))
        .cloned()
        .collect();
    if selected.len() > 50 {
        return Err(ApiError::bad_request("单次预览最多 50 个源"));
    }

    let manual_groups: BTreeMap<String, String> = config
        .groups
        .iter()
        .filter(|group| group.origin != "sync")
        .map(|group| (group.id.clone(), group.name.clone()))
        .collect();
    let mut warnings: Vec<Value> = Vec::new();
    for rule in &rules {
        if !rule.enabled {
            continue;
        }
        if !manual_groups.contains_key(rule.target_group.trim()) {
            warnings.push(json!({
                "rule_id": rule.id,
                "code": "target_deleted",
                "message": "目标分组不存在或不是手工分组",
            }));
        }
    }

    let playlist = config.playlist.clone();
    let fetch_timeout = Duration::from_secs(config.playlist.sync_fetch_timeout_secs.clamp(1, 15));
    let sem = Arc::new(tokio::sync::Semaphore::new(4));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut set = tokio::task::JoinSet::new();
    for source in &selected {
        let state = state.clone();
        let source = source.clone();
        let playlist = playlist.clone();
        let sem = sem.clone();
        let rules = rules.clone();
        let global_exclude = config.playlist.global_exclude.clone();
        let preview_source = {
            let mut ps = subscription::preview_source(&config, &source);
            ps.global_group_matches = rules;
            ps
        };
        set.spawn(async move {
            let id = source.id.clone();
            let name = source.name.clone();
            let _permit = sem.acquire_owned().await.ok();
            let body = match tokio::time::timeout(
                fetch_timeout,
                super::subs::fetch_for(&state, &source, &playlist),
            )
            .await
            {
                Ok(Ok(body)) => body,
                Ok(Err(error)) => {
                    let message = match error {
                        ApiError::BadGateway(message)
                        | ApiError::BadRequest(message)
                        | ApiError::Internal(message) => message,
                        _ => "抓取失败".to_string(),
                    };
                    return (
                        id,
                        name,
                        Err(crate::quality::identity::sanitize_error_text(&message)),
                    );
                }
                Err(_) => return (id, name, Err("抓取超时".to_string())),
            };
            if tokio::time::Instant::now() >= deadline {
                return (id, name, Err("总超时".to_string()));
            }
            let computed = tokio::task::spawn_blocking(move || {
                let entries = crate::m3u::parse_auto(&body);
                crate::subs::preview_with_scope(
                    &entries,
                    &preview_source,
                    &global_exclude,
                    0,
                    usize::MAX,
                    None,
                )
            })
            .await;
            match computed {
                Ok(result) => (id, name, Ok(result)),
                Err(error) => (id, name, Err(format!("预览计算失败：{error}"))),
            }
        });
    }
    let mut fetched: HashMap<String, Result<crate::subs::PreviewResult, String>> = HashMap::new();
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            set.abort_all();
            break;
        }
        match tokio::time::timeout(left, set.join_next()).await {
            Ok(Some(Ok((id, _, result)))) => {
                fetched.insert(id, result);
            }
            Ok(Some(Err(_))) => {}
            Ok(None) => break,
            Err(_) => {
                set.abort_all();
                break;
            }
        }
    }
    // 不等待被中止的任务；JoinSet 释放时继续中止。
    drop(set);

    let output_index = crate::naming::OutputIndex::new(&config);
    // 前面处理过的预览源中可见频道的地址。
    let mut prior_visible_urls: HashSet<String> = HashSet::new();
    let mut total_non_stay = 0usize;
    let mut source_payloads: Vec<Value> = Vec::new();

    for source in &selected {
        let source_id = source.id.clone();
        let source_name = source.name.clone();
        let Some(result) = fetched.remove(&source_id) else {
            source_payloads.push(json!({
                "source_id": source_id,
                "source_name": source_name,
                "status": "failed",
                "error": "总超时",
                "counts": Value::Null,
                "rows_truncated": false,
                "rows": [],
            }));
            continue;
        };
        let computed = match result {
            Ok(computed) => computed,
            Err(error) => {
                source_payloads.push(json!({
                    "source_id": source_id,
                    "source_name": source_name,
                    "status": "failed",
                    "error": error,
                    "counts": Value::Null,
                    "rows_truncated": false,
                    "rows": [],
                }));
                continue;
            }
        };

        let mut existing: HashMap<String, (String, bool)> = HashMap::new();
        for group in &config.groups {
            for channel in &group.channels {
                if channel.source_id == source_id {
                    existing.insert(
                        crate::naming::channel_rule_key(channel),
                        (group.id.clone(), channel.sync_follow),
                    );
                }
            }
        }
        // 其他来源（含手工）已占用的可见地址，与 plan() 一致。
        let mut external_urls: HashSet<String> = HashSet::new();
        for group in &config.groups {
            for channel in &group.channels {
                let url = channel.url.trim();
                if channel.source_id != source_id
                    && !url.is_empty()
                    && !output_index.hidden(channel)
                {
                    external_urls.insert(url.to_string());
                }
            }
        }
        external_urls.extend(prior_visible_urls.iter().cloned());

        let visible_urls_same: HashSet<String> = computed
            .rows
            .iter()
            .filter(|row| matches!(row.state.as_str(), "visible" | "kept"))
            .map(|row| row.url.trim().to_string())
            .filter(|url| !url.is_empty())
            .collect();

        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        let mut rows: Vec<Value> = Vec::new();
        let mut rows_truncated = false;
        let mut source_non_stay = 0usize;
        let mut local_seen: HashSet<String> = HashSet::new();
        let mut accepted_visible: Vec<String> = Vec::new();
        for row in &computed.rows {
            let visible = matches!(row.state.as_str(), "visible" | "kept");
            let member = visible || row.state == "excluded";
            let url = row.url.trim();
            let mut duplicate = false;
            if member {
                duplicate = url.is_empty()
                    || external_urls.contains(url)
                    || (!visible && visible_urls_same.contains(url))
                    || local_seen.contains(url);
                if !duplicate {
                    local_seen.insert(url.to_string());
                    if visible {
                        accepted_visible.push(url.to_string());
                    }
                }
            }
            let hit = row.global_match.as_ref().or(row.fixed_rule_match.as_ref());
            let Some(hit) = hit else {
                *counts.entry("stay").or_insert(0) += 1;
                continue;
            };
            let existing_info = existing.get(&row.key);
            let fixed =
                row.fixed_rule_match.is_some() || existing_info.is_some_and(|(_, follow)| !follow);
            let already = existing_info.is_some_and(|(gid, _)| gid == &hit.target_group);
            let status = preview_row_status(fixed, visible, member, duplicate, already);
            *counts.entry(status).or_insert(0) += 1;
            total_non_stay += 1;
            source_non_stay += 1;
            if rows.len() >= 200 {
                rows_truncated = true;
                continue;
            }
            let reason = if status == "blocked" {
                Some(format!("{}:{}", row.base_state, row.action))
            } else if status == "duplicate" {
                Some("url_duplicate".to_string())
            } else {
                None
            };
            rows.push(json!({
                "key": row.key,
                "raw_name": row.raw_name,
                "name": row.final_name,
                "original_group": row.original_group,
                "rule_id": hit.rule_id,
                "rule_index": hit.rule_index,
                "target_group": hit.target_group,
                "target_name": hit.target_name,
                "status": status,
                "reason": reason,
            }));
        }
        for url in accepted_visible {
            prior_visible_urls.insert(url);
        }
        let counts_json = json!({
            "move": counts.get("move").copied().unwrap_or(0),
            "fixed": counts.get("fixed").copied().unwrap_or(0),
            "blocked": counts.get("blocked").copied().unwrap_or(0),
            "duplicate": counts.get("duplicate").copied().unwrap_or(0),
            "already": counts.get("already").copied().unwrap_or(0),
            "stay": counts.get("stay").copied().unwrap_or(0),
        });
        source_payloads.push(json!({
            "source_id": source_id,
            "source_name": source_name,
            "status": "ok",
            "counts": counts_json,
            "rows_truncated": rows_truncated,
            "rows_remaining": source_non_stay.saturating_sub(rows.len()),
            "rows": rows,
        }));
    }

    Ok(Json(json!({
        "total": total_non_stay,
        "rows_total": total_non_stay,
        "warnings": warnings,
        "ignored_sources": ignored,
        "sources": source_payloads,
    })))
}

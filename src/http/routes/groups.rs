//! 分组与频道接口。
//!
//! 契约见 [`docs/design/03-http-contract.md`](../../../docs/design/03-http-contract.md) §6.2。
//! 局部更新语义：把请求体字段合并到当前对象，再整体校验。

use std::{collections::HashMap, sync::Arc};

use axum::{
    extract::{Path, Query, State},
    Json,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};

use crate::{
    config::model::{Channel, Config, Group, SameNamePolicy, SortView},
    http::{error::ApiError, ext::PanelAuth},
    m3u,
    state::AppState,
    subscription,
};

/// 把补丁对象的字段合并到基础对象。
fn merge_into<T>(base: &T, patch: &Value) -> Result<T, ApiError>
where
    T: Serialize + DeserializeOwned,
{
    let mut value =
        serde_json::to_value(base).map_err(|err| ApiError::internal(err.to_string()))?;
    match (&mut value, patch) {
        (Value::Object(map), Value::Object(patch_map)) => {
            for (key, patch_value) in patch_map {
                map.insert(key.clone(), patch_value.clone());
            }
        }
        _ => return Err(ApiError::bad_request("请求体必须是 JSON 对象")),
    }
    serde_json::from_value(value).map_err(|err| ApiError::bad_request(format!("字段不合法: {err}")))
}

fn validate_channel_mode(group: &Group, channel: &Channel) -> Result<(), ApiError> {
    crate::config::validate_channel_mode(group, channel)
        .map_err(|err| ApiError::bad_request(err.to_string()))
}

fn validate_group_mode(group: &Group) -> Result<(), ApiError> {
    crate::config::validate_group_mode(group).map_err(|err| ApiError::bad_request(err.to_string()))
}

fn validate_sort_view(group: &Group) -> Result<(), ApiError> {
    if let Some(view) = &group.sort_view {
        crate::sort_view::validate(view).map_err(|err| ApiError::bad_request(err.to_string()))?;
    }
    Ok(())
}

/// 校验并归一写入的同名规则。默认空规则清为 `None`。
fn canonical_same_name(group: &mut Group) -> Result<(), ApiError> {
    let Some(mut policy) = group.same_name.take() else {
        return Ok(());
    };
    if policy.order.is_empty() {
        policy.order = "base".into();
    }
    crate::same_name::validate(&policy).map_err(|err| ApiError::bad_request(err.to_string()))?;
    if !policy.is_empty() {
        group.same_name = Some(policy);
    }
    Ok(())
}

fn canonical_policy(policy: SameNamePolicy) -> Result<Option<SameNamePolicy>, ApiError> {
    let mut group = Group {
        same_name: Some(policy),
        ..Group::default()
    };
    canonical_same_name(&mut group)?;
    Ok(group.same_name)
}

/// 事务闭包内找不到分组时返回该错误，避免失败请求写入配置或递增版本。
#[derive(Debug)]
struct GroupMissing;

impl std::fmt::Display for GroupMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Group not found")
    }
}

impl std::error::Error for GroupMissing {}

/// 分组更新请求在校验或解析时失败。映射回原来的 4xx 响应。
#[derive(Debug)]
struct GroupPatchInvalid(ApiError);

impl std::fmt::Display for GroupPatchInvalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid group patch")
    }
}

impl std::error::Error for GroupPatchInvalid {}

fn patch_error(err: ApiError) -> anyhow::Error {
    anyhow::Error::new(GroupPatchInvalid(err))
}

struct GroupUpdateEffects {
    offline_changed: bool,
    quality_changed: bool,
    group_playback_changed: bool,
    group_probe_changed: bool,
    old_channels: Vec<Channel>,
    new_channels: Vec<Channel>,
}

fn map_group_mutation(err: anyhow::Error) -> ApiError {
    match err.downcast::<GroupPatchInvalid>() {
        Ok(invalid) => invalid.0,
        Err(err) => {
            if err.downcast_ref::<GroupMissing>().is_some() {
                ApiError::not_found("Group not found")
            } else {
                ApiError::internal(format!("{err:#}"))
            }
        }
    }
}

/// 校验分组请求体内嵌的所有频道。
fn validate_group_channels(group: &Group) -> Result<(), ApiError> {
    let mut seen = std::collections::HashSet::new();
    for channel in &group.channels {
        if channel.id.trim().is_empty() {
            return Err(ApiError::bad_request("频道 id 不能为空"));
        }
        if !seen.insert(&channel.id) {
            return Err(ApiError::bad_request(format!(
                "频道 id 重复: {}",
                channel.id
            )));
        }
        validate_channel_mode(group, channel)?;
    }
    Ok(())
}

/// 客户端不得写入来源标记。已存在频道恢复旧标记；新频道按是否显式设置模式标记。
fn restore_mode_source(channel: &mut Channel, old: Option<&Channel>) {
    match old {
        Some(old) => channel.set_mode_source(old.mode_source()),
        None => {
            channel.clear_mode_source();
            if channel.mode.is_some() {
                channel.set_mode_source(crate::config::model::MODE_SOURCE_MANUAL);
            }
        }
    }
}

/// 分组接口整组保存频道时，把真正改过的模式与固定频道标成手工。
fn mark_group_channels_manual(old: &Group, updated: &mut Group) {
    for channel in &mut updated.channels {
        let old_channel = old.channels.iter().find(|old| old.id == channel.id);
        restore_mode_source(channel, old_channel);
        match old_channel.and_then(|old| old.extra.get("match_rule")) {
            Some(value) => {
                channel
                    .extra
                    .insert("match_rule".to_string(), value.clone());
            }
            None => {
                channel.extra.remove("match_rule");
            }
        }
        if let Some(old_channel) = old_channel {
            if old_channel.mode != channel.mode
                || old_channel.url != channel.url
                || (old_channel.sync_follow && !channel.sync_follow)
            {
                channel.set_mode_source(crate::config::model::MODE_SOURCE_MANUAL);
            }
        }
    }
}

fn body_id(body: &Value) -> Result<String, ApiError> {
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if id.is_empty() {
        return Err(ApiError::bad_request("id 不能为空"));
    }
    Ok(id)
}

/// `POST /api/panel/groups`。id 重复 → `409`（F-013 §5）。
pub async fn create_group(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let raw_id = body
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let id = if raw_id.is_empty() {
        let mut candidate = format!("g-{}", uuid::Uuid::new_v4().simple());
        candidate.truncate(14);
        candidate
    } else {
        raw_id
    };
    let mut body = body;
    if let Some(map) = body.as_object_mut() {
        map.insert("id".into(), Value::String(id.clone()));
    } else {
        return Err(ApiError::bad_request("请求体必须是 JSON 对象"));
    }
    if state.snapshot().group(&id).is_some() {
        return Err(ApiError::conflict("Group id already exists"));
    }
    let mut group: Group = merge_into(&Group::default(), &body)?;
    validate_group_mode(&group)?;
    validate_group_channels(&group)?;
    validate_sort_view(&group)?;
    canonical_same_name(&mut group)?;
    for channel in &mut group.channels {
        restore_mode_source(channel, None);
    }

    let created = group.clone();
    state
        .mutate(|config| {
            if config.group(&id).is_some() {
                anyhow::bail!("Group id already exists: {id}");
            }
            config.groups.push(group);
            Ok(())
        })
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;
    tracing::info!(group = %id, "新建分组");
    Ok(Json(json!({ "ok": true, "group": created })))
}

/// `PUT /api/panel/groups/{gid}`——局部更新。
///
/// 在事务内读取当前分组后合并请求字段，只改动实际提交的字段。
pub async fn update_group(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(gid): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let current = state.snapshot();
    let group = current
        .group(&gid)
        .cloned()
        .ok_or_else(|| ApiError::not_found("Group not found"))?;
    let mut effects: Option<GroupUpdateEffects> = None;

    state
        .mutate(|config| {
            let before = config.group(&gid).cloned().ok_or(GroupMissing)?;
            let mut updated: Group = merge_into(&before, &body).map_err(patch_error)?;
            validate_group_mode(&updated).map_err(patch_error)?;
            validate_group_channels(&updated).map_err(patch_error)?;
            validate_sort_view(&updated).map_err(patch_error)?;
            canonical_same_name(&mut updated).map_err(patch_error)?;
            mark_group_channels_manual(&before, &mut updated);
            let offline_changed = before.offline_on_fail != updated.offline_on_fail;
            let quality_changed = before.quality != updated.quality;
            let group_playback_changed =
                before.mode != updated.mode || before.format != updated.format;
            let group_probe_changed = before.headers != updated.headers
                || before.proxy != updated.proxy
                || before.extra.get("user_agent") != updated.extra.get("user_agent");
            let old_channels = before.channels.clone();
            let new_channels = updated.channels.clone();
            let slot = config.group_mut(&gid).ok_or(GroupMissing)?;
            *slot = updated;
            effects = Some(GroupUpdateEffects {
                offline_changed,
                quality_changed,
                group_playback_changed,
                group_probe_changed,
                old_channels,
                new_channels,
            });
            Ok(())
        })
        .await
        .map_err(map_group_mutation)?;
    let Some(effects) = effects else {
        return Ok(Json(json!({ "ok": true })));
    };
    if effects.offline_changed || effects.group_playback_changed || effects.group_probe_changed {
        state.health.forget_group(&gid);
    }
    if effects.quality_changed {
        let next = state.snapshot();
        for old_channel in &effects.old_channels {
            if became_exempt(&current, &group, old_channel, &next, &gid, &old_channel.id) {
                state.quality.forget(&gid, &old_channel.id);
                forget_quality_results(&state, &gid, old_channel);
            }
        }
    }
    // 整组替换可能删除或改写频道。旧探测结果不再代表新配置。
    for old_channel in &effects.old_channels {
        let changed = effects
            .new_channels
            .iter()
            .find(|channel| channel.id == old_channel.id)
            .is_none_or(|channel| {
                crate::quality::admission::url_hash_hex(&old_channel.url)
                    != crate::quality::admission::url_hash_hex(&channel.url)
                    || old_channel.mode != channel.mode
                    || crate::resolver::address_changed(old_channel, channel)
            });
        if changed {
            state.health.forget(&gid, &old_channel.id);
            state.quality.forget(&gid, &old_channel.id);
            forget_quality_results(&state, &gid, old_channel);
        }
    }
    Ok(Json(json!({ "ok": true })))
}

/// `PUT /api/panel/groups/{gid}/sort-view`——保存分组排序视图。
///
/// 只写视图字段，不改基础频道数组；空 items 等价于删除视图。
pub async fn set_sort_view(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(gid): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    if state.snapshot().group(&gid).is_none() {
        return Err(ApiError::not_found("Group not found"));
    }
    let view: SortView = serde_json::from_value(body)
        .map_err(|err| ApiError::bad_request(format!("排序视图字段不合法: {err}")))?;
    if !view.items.is_empty() {
        crate::sort_view::validate(&view).map_err(|err| ApiError::bad_request(err.to_string()))?;
    }
    let next = if view.items.is_empty() {
        None
    } else {
        Some(view)
    };
    state
        .mutate(|config| {
            let group = config.group_mut(&gid).ok_or(GroupMissing)?;
            group.sort_view = next;
            Ok(())
        })
        .await
        .map_err(map_group_mutation)?;
    tracing::info!(group = %gid, "保存排序视图");
    Ok(Json(json!({ "ok": true })))
}

/// `DELETE /api/panel/groups/{gid}/sort-view`——删除排序视图，保留基础顺序。
pub async fn delete_sort_view(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(gid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state
        .mutate(|config| {
            let group = config.group_mut(&gid).ok_or(GroupMissing)?;
            group.sort_view = None;
            Ok(())
        })
        .await
        .map_err(map_group_mutation)?;
    tracing::info!(group = %gid, "删除排序视图");
    Ok(Json(json!({ "ok": true })))
}

/// `GET /api/panel/groups/{gid}/same-name`——读取同名规则（含未匹配项）。
pub async fn get_same_name(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(gid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let config = state.snapshot();
    let group = config
        .group(&gid)
        .ok_or_else(|| ApiError::not_found("Group not found"))?;
    Ok(Json(json!({
        "ok": true,
        "same_name": group.same_name,
    })))
}

/// `PUT /api/panel/groups/{gid}/same-name`——替换同名规则。
pub async fn set_same_name(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(gid): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    if state.snapshot().group(&gid).is_none() {
        return Err(ApiError::not_found("Group not found"));
    }
    let next = if body.is_null() {
        None
    } else {
        let policy: SameNamePolicy = serde_json::from_value(body)
            .map_err(|err| ApiError::bad_request(format!("同名规则字段不合法: {err}")))?;
        canonical_policy(policy)?
    };
    let saved = next.clone();
    state
        .mutate(|config| {
            let group = config.group_mut(&gid).ok_or(GroupMissing)?;
            group.same_name = next;
            Ok(())
        })
        .await
        .map_err(map_group_mutation)?;
    tracing::info!(group = %gid, "保存同名规则");
    Ok(Json(json!({ "ok": true, "same_name": saved })))
}

/// `DELETE /api/panel/groups/{gid}/same-name`——清除同名规则。
pub async fn delete_same_name(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(gid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state
        .mutate(|config| {
            let group = config.group_mut(&gid).ok_or(GroupMissing)?;
            group.same_name = None;
            Ok(())
        })
        .await
        .map_err(map_group_mutation)?;
    tracing::info!(group = %gid, "删除同名规则");
    Ok(Json(json!({ "ok": true, "same_name": null })))
}

/// `DELETE /api/panel/groups/{gid}`。
pub async fn delete_group(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(gid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let group = state.snapshot().group(&gid).cloned();
    let Some(group) = group else {
        return Err(ApiError::not_found("Group not found"));
    };
    state
        .mutate(|config| {
            // 全局匹配规则指向已删除分组：停用规则，保留目标 id 供界面提示。
            for rule in &mut config.playlist.group_matches {
                if rule.target_group.trim() == gid {
                    rule.enabled = false;
                }
            }
            // 规则改派进来的频道不写入源级排除；其他同步频道沿用现有语义。
            let excluded: Vec<Channel> = group
                .channels
                .iter()
                .filter(|channel| {
                    channel
                        .extra
                        .get("match_rule")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("")
                        .is_empty()
                })
                .cloned()
                .collect();
            subscription::exclude_channels(config, &excluded);
            config.groups.retain(|item| item.id != gid);
            Ok(())
        })
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;
    state.health.forget_group(&gid);
    state.quality.forget_group(&gid);
    for channel in &group.channels {
        forget_quality_results(&state, &gid, channel);
    }
    tracing::info!(group = %gid, "删除分组");
    Ok(Json(json!({ "ok": true })))
}

/// 删除频道持久化结果，避免重建同 id 命中旧失败状态。
fn forget_quality_results(state: &AppState, gid: &str, channel: &Channel) {
    let _ = state
        .quality_store
        .delete(&format!("channel:{gid}/{}", channel.id));
    if !channel.source_id.is_empty() {
        let _ = state.quality_store.delete(&format!(
            "sync:{}:{}",
            channel.source_id, channel.source_key
        ));
    }
}

/// 频道是否由「参与检测」变为「免检」。
///
/// 按完整分层结论比较。更具体层仍参与时不清理。
fn became_exempt(
    previous: &Config,
    old_group: &Group,
    old_channel: &Channel,
    current: &Config,
    gid: &str,
    cid: &str,
) -> bool {
    if crate::quality::exempt::channel(previous, old_group, old_channel).is_some() {
        return false;
    }
    let Some(new_group) = current.group(gid) else {
        return false;
    };
    let Some(new_channel) = new_group.channels.iter().find(|channel| channel.id == cid) else {
        return false;
    };
    crate::quality::exempt::channel(current, new_group, new_channel).is_some()
}

/// `GET /api/panel/groups/export`——顶层数组（F-013 §1）。
pub async fn export_all(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
) -> Json<Value> {
    let config = state.snapshot();
    Json(serde_json::to_value(&config.groups).unwrap_or(Value::Array(Vec::new())))
}

/// `GET /api/panel/groups/{gid}/export`——单个分组对象。
pub async fn export_group(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(gid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let config = state.snapshot();
    let group = config
        .group(&gid)
        .ok_or_else(|| ApiError::not_found("Group not found"))?;
    Ok(Json(serde_json::to_value(group).unwrap_or(Value::Null)))
}

/// `POST /api/panel/groups/{gid}/channels`。
pub async fn create_channel(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(gid): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let id = body_id(&body)?;
    let current = state.snapshot();
    let group = current
        .group(&gid)
        .ok_or_else(|| ApiError::not_found("Group not found"))?;
    if group.channels.iter().any(|channel| channel.id == id) {
        return Err(ApiError::conflict("Channel id already exists"));
    }
    let mut channel: Channel = merge_into(&Channel::default(), &body)?;
    // 手工频道没有上游原名，也不能伪造全局匹配来源标记。
    channel.source_name.clear();
    channel.extra.remove("match_rule");
    validate_channel_mode(group, &channel)?;
    if body.get("mode").is_some() {
        channel.set_mode_source(crate::config::model::MODE_SOURCE_MANUAL);
    } else {
        channel.clear_mode_source();
    }

    state
        .mutate(|config| {
            let group = config
                .group_mut(&gid)
                .ok_or_else(|| anyhow::anyhow!("Group not found"))?;
            group.channels.push(channel);
            Ok(())
        })
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;
    state.health.forget(&gid, &id);
    state.quality.forget(&gid, &id);
    tracing::info!(group = %gid, channel = %id, "新建频道");
    Ok(Json(json!({ "ok": true })))
}

/// `PUT /api/panel/groups/{gid}/channels/{cid}`——局部更新。
pub async fn update_channel(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path((gid, cid)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let current = state.snapshot();
    let group = current
        .group(&gid)
        .ok_or_else(|| ApiError::not_found("Group not found"))?;
    let channel = group
        .channels
        .iter()
        .find(|channel| channel.id == cid)
        .ok_or_else(|| ApiError::not_found("Channel not found"))?;
    let mut updated: Channel = merge_into(channel, &body)?;
    // 上游原名由服务端维护，不接受客户端覆盖。
    updated.source_name = channel.source_name.clone();
    // 来源标记由服务端维护。客户端带来的值一律丢弃。
    updated.set_mode_source(channel.mode_source());
    match channel.extra.get("match_rule") {
        Some(value) => {
            updated
                .extra
                .insert("match_rule".to_string(), value.clone());
        }
        None => {
            updated.extra.remove("match_rule");
        }
    }
    validate_channel_mode(group, &updated)?;
    if body.get("mode").is_some() {
        updated.set_mode_source(crate::config::model::MODE_SOURCE_MANUAL);
    }
    let upstream_changed = subscription::upstream_differs(channel, &updated);
    // 改上游字段后固定。请求体显式带 `sync_follow` 时以请求为准。
    if !channel.source_id.is_empty() && body.get("sync_follow").is_none() && upstream_changed {
        updated.sync_follow = false;
        updated.set_mode_source(crate::config::model::MODE_SOURCE_MANUAL);
    }
    let offline_changed = channel.offline_on_fail != updated.offline_on_fail;
    let quality_changed = channel.quality != updated.quality;
    // 解析脚本或上游地址变化后，旧探测结果不再代表这个频道。
    let resolver_changed = crate::resolver::address_changed(channel, &updated);
    let probe_changed = channel.proxy != updated.proxy
        || crate::quality::engine::candidate_headers(group, channel)
            != crate::quality::engine::candidate_headers(group, &updated);

    state
        .mutate(|config| {
            let group = config
                .group_mut(&gid)
                .ok_or_else(|| anyhow::anyhow!("Group not found"))?;
            let slot = group
                .channels
                .iter_mut()
                .find(|channel| channel.id == cid)
                .ok_or_else(|| anyhow::anyhow!("Channel not found"))?;
            *slot = updated;
            Ok(())
        })
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;
    if offline_changed || upstream_changed || resolver_changed || probe_changed {
        state.health.forget(&gid, &cid);
    }
    let transitioned =
        quality_changed && became_exempt(&current, group, channel, &state.snapshot(), &gid, &cid);
    if transitioned {
        state.quality.forget(&gid, &cid);
        forget_quality_results(&state, &gid, channel);
    } else if !channel.source_id.is_empty() && (upstream_changed || resolver_changed) {
        state.quality.forget(&gid, &cid);
    }
    Ok(Json(json!({ "ok": true })))
}

/// `DELETE /api/panel/groups/{gid}/channels/{cid}`。
pub async fn delete_channel(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path((gid, cid)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let channel = state
        .snapshot()
        .group(&gid)
        .and_then(|group| group.channels.iter().find(|channel| channel.id == cid))
        .cloned();
    let Some(channel) = channel else {
        return Err(ApiError::not_found("Channel not found"));
    };
    state
        .mutate(|config| {
            // 删除同步频道时写入源排除，防止下次同步回流。
            subscription::exclude_channel(config, &channel);
            let group = config
                .group_mut(&gid)
                .ok_or_else(|| anyhow::anyhow!("Group not found"))?;
            group.channels.retain(|channel| channel.id != cid);
            Ok(())
        })
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;
    state.health.forget(&gid, &cid);
    state.quality.forget(&gid, &cid);
    forget_quality_results(&state, &gid, &channel);
    tracing::info!(group = %gid, channel = %cid, "删除频道");
    Ok(Json(json!({ "ok": true })))
}

/// `POST /api/panel/groups/:gid/detach`——分组转为手工。
pub async fn detach_group(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(gid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let mut found = false;
    state
        .mutate_admission_full(&[], |config| {
            let delete_keys = subscription::group_result_keys(config, &gid);
            found = subscription::detach_group(config, &gid);
            Ok((Vec::new(), delete_keys))
        })
        .await
        .map_err(|err| ApiError::internal(format!("{err:#}")))?;
    if !found {
        return Err(ApiError::not_found("Group not found"));
    }
    tracing::info!(group = %gid, "分组转为手工");
    Ok(Json(json!({ "ok": true })))
}

/// `POST /api/panel/groups/:gid/channels/:cid/detach`——频道转为手工。
pub async fn detach_channel(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path((gid, cid)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let mut found = false;
    state
        .mutate_admission_full(&[], |config| {
            let delete_keys = subscription::channel_result_keys(config, &gid, &cid);
            found = subscription::detach_channel(config, &gid, &cid);
            Ok((Vec::new(), delete_keys))
        })
        .await
        .map_err(|err| ApiError::internal(format!("{err:#}")))?;
    if !found {
        return Err(ApiError::not_found("Channel not found"));
    }
    tracing::info!(group = %gid, channel = %cid, "频道转为手工");
    Ok(Json(json!({ "ok": true })))
}

/// 导入分组：`force = false` 跳过已存在的 id，`true` 覆盖。
async fn import(
    state: Arc<AppState>,
    body: Value,
    force: bool,
    include_synced: bool,
) -> Result<Json<Value>, ApiError> {
    let items = body
        .as_array()
        .ok_or_else(|| ApiError::bad_request("请求体必须是分组数组"))?;
    let mut groups: Vec<Group> = Vec::with_capacity(items.len());
    for item in items {
        let mut group: Group = serde_json::from_value(item.clone())
            .map_err(|err| ApiError::bad_request(format!("分组字段不合法: {err}")))?;
        if group.id.trim().is_empty() || group.name.trim().is_empty() {
            return Err(ApiError::bad_request("分组 id 与名称不能为空"));
        }
        for channel in &mut group.channels {
            channel.extra.remove("match_rule");
        }
        groups.push(group);
    }

    // 先判断哪些分组会被跳过，再校验。被跳过的旧同步分组不应让整批导入失败。
    let snapshot = state.snapshot();
    let mut to_import: Vec<Group> = Vec::with_capacity(groups.len());
    let mut skipped = 0usize;
    for mut group in groups {
        let existing = snapshot.group(&group.id);
        let skipped_synced = !include_synced && !group.source_id.is_empty();
        let skipped_duplicate = match existing {
            Some(_) if !force => true,
            Some(current) if !include_synced && !current.source_id.is_empty() => true,
            _ => false,
        };
        if skipped_synced || skipped_duplicate {
            skipped += 1;
            continue;
        }
        validate_group_mode(&group)?;
        validate_group_channels(&group)?;
        validate_sort_view(&group)?;
        canonical_same_name(&mut group)?;
        match existing {
            Some(current) => mark_group_channels_manual(current, &mut group),
            None => {
                for channel in &mut group.channels {
                    restore_mode_source(channel, None);
                }
            }
        }
        to_import.push(group);
    }

    let mut imported = 0usize;
    state
        .mutate_admission_full(&[], |config| {
            let mut delete_keys = Vec::new();
            for group in &to_import {
                match config
                    .groups
                    .iter()
                    .position(|existing| existing.id == group.id)
                {
                    Some(index) if force => {
                        if !include_synced && !config.groups[index].source_id.is_empty() {
                            skipped += 1;
                            continue;
                        }
                        delete_keys.extend(subscription::group_result_keys(config, &group.id));
                        config.groups[index] = group.clone();
                        imported += 1;
                    }
                    Some(_) => skipped += 1,
                    None => {
                        config.groups.push(group.clone());
                        imported += 1;
                    }
                }
            }
            Ok((Vec::new(), delete_keys))
        })
        .await
        .map_err(|err| ApiError::internal(format!("{err:#}")))?;

    // 覆盖导入可能换掉频道地址。丢掉旧探测结果，按在线处理到下一轮探测。
    for group in &to_import {
        state.health.forget_group(&group.id);
        state.quality.forget_group(&group.id);
    }

    Ok(Json(json!({
        "ok": true,
        "imported": imported,
        "skipped": skipped,
    })))
}

/// `POST /api/panel/groups/import`——导入分组数组，id 重复的跳过。
pub async fn import_groups(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    import(state, body, false, include_synced(&params)).await
}

/// `POST /api/panel/groups/import/force`——导入分组数组，id 重复的覆盖。
pub async fn import_groups_force(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    import(state, body, true, include_synced(&params)).await
}

fn include_synced(params: &HashMap<String, String>) -> bool {
    params
        .get("include_synced")
        .map(|value| value != "0" && value != "false")
        .unwrap_or(false)
}

/// 导入中的分组草稿。
struct Draft {
    id: String,
    name: String,
    has_dash: bool,
    channels: Vec<Channel>,
}

/// 按名称查找已有分组：先精确匹配显示名，再按名称键匹配。
///
/// 名称键折叠 ASCII 空白与大小写，与排序视图、同名规则的匹配键一致。
fn find_group_by_name(groups: &[Group], name: &str) -> Option<usize> {
    if let Some(index) = groups.iter().position(|group| group.name == name) {
        return Some(index);
    }
    let key = crate::sort_view::key(name);
    if key.is_empty() {
        return None;
    }
    groups
        .iter()
        .position(|group| crate::sort_view::key(&group.name) == key)
}

/// 给新分组取不冲突的 id。冲突时追加 `-2`、`-3`。
fn unique_group_id(groups: &[Group], base: &str) -> String {
    if !groups.iter().any(|group| group.id == base) {
        return base.to_string();
    }
    let mut suffix = 2;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !groups.iter().any(|group| group.id == candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

/// `POST /api/panel/groups/import/m3u`——按 M3U 文本导入分组与频道。
///
/// `mode`：`append`（默认，同名分组跳过）|`merge`（同名补频道）|`replace`（同名整体替换）。
/// `group_mode`：`auto`（默认）或目标的工作模式。
/// `target_group`：可选目标分组 id；指定后所有频道导入该分组。
pub async fn import_m3u(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let include_synced = include_synced(&params);
    let text = body
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if text.trim().is_empty() {
        return Err(ApiError::bad_request("text 不能为空"));
    }
    let mode = body
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("append")
        .to_string();
    if !matches!(mode.as_str(), "append" | "merge" | "replace") {
        return Err(ApiError::bad_request(
            "mode 必须是 append、merge 或 replace",
        ));
    }
    let group_mode = body
        .get("group_mode")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .to_string();
    if !matches!(
        group_mode.as_str(),
        "auto" | "proxy" | "remux" | "dash" | "redirect" | "rewrite" | "passthrough"
    ) {
        return Err(ApiError::bad_request("group_mode 不合法"));
    }
    let target_group = body
        .get("target_group")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let target = if target_group.is_empty() {
        None
    } else {
        let snapshot = state.snapshot();
        let group = snapshot
            .group(&target_group)
            .cloned()
            .ok_or_else(|| ApiError::not_found("Target group not found"))?;
        Some(group)
    };
    let target_id = target.as_ref().map(|group| group.id.clone());

    let entries = m3u::parse_auto(&text);
    if entries.is_empty() {
        return Err(ApiError::bad_request("未解析到频道"));
    }
    let parsed_channels = entries.len();

    let mut drafts: Vec<Draft> = Vec::new();
    for entry in entries {
        let title = entry
            .group_title
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "Default".to_string());
        let is_dash = crate::config::model::is_dash_url(&entry.url);
        let index = if let Some(group) = &target {
            if drafts.is_empty() {
                drafts.push(Draft {
                    id: group.id.clone(),
                    name: group.name.clone(),
                    has_dash: false,
                    channels: Vec::new(),
                });
            }
            0
        } else {
            // 同一清单里仅大小写或 ASCII 空白不同的标题归入同一草稿，
            // 否则后续草稿会在落库时被名称键匹配到刚创建的分组。
            let title_key = crate::sort_view::key(&title);
            match drafts
                .iter()
                .position(|draft| crate::sort_view::key(&draft.name) == title_key)
            {
                Some(index) => index,
                None => {
                    drafts.push(Draft {
                        id: m3u::group_id(&title),
                        name: title,
                        has_dash: false,
                        channels: Vec::new(),
                    });
                    drafts.len() - 1
                }
            }
        };
        let draft = &mut drafts[index];
        draft.has_dash |= is_dash;

        // `random_id_enabled` 打开时忽略 `tvg-id`，每个新频道拿随机 id。
        // 目标开启该键后已有频道与切片前缀不变（F-010 §4），所以只影响新导入。
        let base = if state.snapshot().auth.random_id_enabled {
            m3u::random_channel_id()
        } else {
            m3u::channel_id(entry.tvg_id.as_deref())
        };
        let mut id = base.clone();
        let mut suffix = 2;
        while draft.channels.iter().any(|channel| channel.id == id) {
            id = format!("{base}-{suffix}");
            suffix += 1;
        }

        let mut channel = Channel {
            id,
            name: entry
                .tvg_name
                .clone()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or(entry.name),
            url: entry.url.clone(),
            ..Channel::default()
        };
        // `auto` 按每个频道的 URL 定模式。混合分组不能让 HLS 频道继承 DASH。
        if group_mode == "auto" {
            channel.mode = Some(if is_dash { "dash" } else { "rewrite" }.to_string());
        }
        if let Some(value) = &entry.tvg_id {
            channel
                .extra
                .insert("tvg_id".into(), serde_json::Value::String(value.clone()));
        }
        if let Some(value) = &entry.tvg_name {
            channel
                .extra
                .insert("tvg_name".into(), serde_json::Value::String(value.clone()));
        }
        if let Some(value) = &entry.tvg_logo {
            channel
                .extra
                .insert("tvg_logo".into(), serde_json::Value::String(value.clone()));
        }
        if let Some(value) = &entry.group_title {
            channel.extra.insert(
                "group_title".into(),
                serde_json::Value::String(value.clone()),
            );
        }
        if let Some(value) = &entry.user_agent {
            channel.headers.push(serde_json::json!({
                "name": "User-Agent",
                "value": value
            }));
        }
        if let Some(value) = &entry.referer {
            channel.headers.push(serde_json::json!({
                "name": "Referer",
                "value": value
            }));
        }
        for (key, value) in &entry.headers {
            channel
                .headers
                .push(serde_json::json!({ "name": key, "value": value }));
        }
        draft.channels.push(channel);
    }
    let parsed_groups = drafts.len();

    let mut added_groups = 0usize;
    let mut merged_channels = 0usize;
    let mut replaced_groups = 0usize;
    let mut skipped_groups = 0usize;
    let mut touched_ids: Vec<String> = Vec::new();
    state
        .mutate(|config| {
            for draft in drafts {
                let has_hls = draft
                    .channels
                    .iter()
                    .any(|channel| channel.mode.as_deref() != Some("dash"));
                let (group_mode, format) = if group_mode == "auto" {
                    if draft.has_dash && has_hls {
                        // 混合分组用 HLS 清单承载 DASH 频道，避免 HLS 频道拿到 `.mpd` 入口。
                        ("rewrite", "hls")
                    } else if draft.has_dash {
                        ("dash", "mpd")
                    } else {
                        ("rewrite", "hls")
                    }
                } else if group_mode == "dash" {
                    (group_mode.as_str(), "mpd")
                } else {
                    (group_mode.as_str(), "hls")
                };
                if let Some(target_id) = &target_id {
                    let Some(index) = config
                        .groups
                        .iter()
                        .position(|group| group.id == *target_id)
                    else {
                        return Err(anyhow::Error::new(GroupMissing));
                    };
                    if mode == "replace" {
                        if !include_synced && !config.groups[index].source_id.is_empty() {
                            skipped_groups += 1;
                            continue;
                        }
                        // 保留目标分组 id 与名称，只替换频道与所选模式。
                        let id = config.groups[index].id.clone();
                        let name = config.groups[index].name.clone();
                        config.groups[index] = Group {
                            id,
                            name,
                            mode: group_mode.to_string(),
                            format: format.to_string(),
                            channels: draft.channels,
                            ..Group::default()
                        };
                        touched_ids.push(config.groups[index].id.clone());
                        replaced_groups += 1;
                    } else {
                        // 指定目标分组时，append 与 merge 都只补入缺少的频道。
                        for channel in draft.channels {
                            if !config.groups[index]
                                .channels
                                .iter()
                                .any(|existing| existing.id == channel.id)
                            {
                                config.groups[index].channels.push(channel);
                                merged_channels += 1;
                            }
                        }
                        touched_ids.push(config.groups[index].id.clone());
                    }
                    continue;
                }
                let existing = find_group_by_name(&config.groups, &draft.name);
                match existing {
                    Some(index) if mode == "replace" => {
                        if !include_synced && !config.groups[index].source_id.is_empty() {
                            skipped_groups += 1;
                            continue;
                        }
                        // 保留既有分组 id，避免替换后引用失效。
                        let id = config.groups[index].id.clone();
                        config.groups[index] = Group {
                            id,
                            name: draft.name,
                            mode: group_mode.to_string(),
                            format: format.to_string(),
                            channels: draft.channels,
                            ..Group::default()
                        };
                        touched_ids.push(config.groups[index].id.clone());
                        replaced_groups += 1;
                    }
                    Some(index) if mode == "merge" => {
                        for channel in draft.channels {
                            if !config.groups[index]
                                .channels
                                .iter()
                                .any(|existing| existing.id == channel.id)
                            {
                                config.groups[index].channels.push(channel);
                                merged_channels += 1;
                            }
                        }
                        touched_ids.push(config.groups[index].id.clone());
                    }
                    Some(_) => skipped_groups += 1,
                    None => {
                        let id = unique_group_id(&config.groups, &draft.id);
                        config.groups.push(Group {
                            id: id.clone(),
                            name: draft.name,
                            mode: group_mode.to_string(),
                            format: format.to_string(),
                            channels: draft.channels,
                            ..Group::default()
                        });
                        touched_ids.push(id);
                        added_groups += 1;
                    }
                }
            }
            Ok(())
        })
        .await
        .map_err(|err| {
            if err.downcast_ref::<GroupMissing>().is_some() {
                ApiError::not_found("Target group not found")
            } else {
                ApiError::internal(format!("{err:#}"))
            }
        })?;

    // 替换导入会换掉频道地址与设置。丢掉旧探测结果。
    for gid in &touched_ids {
        state.health.forget_group(gid);
        state.quality.forget_group(gid);
    }

    Ok(Json(json!({
        "ok": true,
        "parsed_groups": parsed_groups,
        "parsed_channels": parsed_channels,
        "added_groups": added_groups,
        "merged_channels": merged_channels,
        "replaced_groups": replaced_groups,
        "skipped_groups": skipped_groups,
        "group_mode": group_mode,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::QualityOverride;

    fn channel(id: &str) -> Channel {
        Channel {
            id: id.into(),
            name: id.into(),
            url: "http://up/live.m3u8".into(),
            ..Channel::default()
        }
    }

    fn participating_config(group: Group) -> Config {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.groups = vec![group];
        config
    }

    #[test]
    fn participation_to_exemption_is_cleaned() {
        // 同步频道不受手工频道默认免检影响。
        let mut old_channel = channel("c1");
        old_channel.source_id = "s1".into();
        let old_group = Group {
            id: "g".into(),
            channels: vec![old_channel],
            ..Group::default()
        };
        let previous = participating_config(old_group.clone());
        let mut new_group = old_group.clone();
        new_group.quality = Some(QualityOverride {
            enabled: Some(false),
            ..QualityOverride::default()
        });
        let current = participating_config(new_group);
        assert!(became_exempt(
            &previous,
            &old_group,
            &old_group.channels[0],
            &current,
            "g",
            "c1"
        ));
    }

    #[test]
    fn more_specific_participation_keeps_results() {
        let mut old_channel = channel("c1");
        old_channel.quality = Some(QualityOverride {
            enabled: Some(true),
            ..QualityOverride::default()
        });
        let old_group = Group {
            id: "g".into(),
            channels: vec![old_channel],
            ..Group::default()
        };
        let previous = participating_config(old_group.clone());
        let mut new_group = old_group.clone();
        new_group.quality = Some(QualityOverride {
            enabled: Some(false),
            ..QualityOverride::default()
        });
        let current = participating_config(new_group);
        assert!(!became_exempt(
            &previous,
            &old_group,
            &old_group.channels[0],
            &current,
            "g",
            "c1"
        ));
    }

    #[test]
    fn manual_hide_turn_off_keeps_results() {
        let mut old_channel = channel("c1");
        old_channel.offline_on_fail = Some(true);
        let old_group = Group {
            id: "g".into(),
            channels: vec![old_channel],
            ..Group::default()
        };
        let previous = participating_config(old_group.clone());
        let mut new_group = old_group.clone();
        new_group.channels[0].offline_on_fail = Some(false);
        let current = participating_config(new_group);
        assert!(!became_exempt(
            &previous,
            &old_group,
            &old_group.channels[0],
            &current,
            "g",
            "c1"
        ));
    }
}

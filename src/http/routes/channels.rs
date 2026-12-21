//! 分组与频道展示读接口和顺序调整。
//!
//! 分组页只调用这里：分组汇总、分页频道列表、频道详情和专用排序。
//! 导入导出仍走 [`super::groups`] 的独立接口。

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    Json,
};
use serde_json::{json, Map, Value};

use super::quality::result_json;

use crate::{
    config::model::{Channel, Config, Group},
    health,
    http::{
        error::ApiError,
        ext::{base_url, PanelAuth, PanelUser},
    },
    playlist,
    quality::{self, store::QualityResult},
    sort_view,
    state::AppState,
};

/// 频道列表默认每页条数。
const DEFAULT_LIMIT: usize = 200;
/// 频道列表单页上限。总量仍由 `total` 返回，不暗中截断。
const MAX_LIMIT: usize = 500;

/// 频道检测状态筛选桶。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeFilter {
    Ok,
    Error,
    Exempt,
    None,
}

impl ProbeFilter {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "ok" => Some(Self::Ok),
            "error" => Some(Self::Error),
            "exempt" => Some(Self::Exempt),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Exempt => "exempt",
            Self::None => "none",
        }
    }
}

/// 一条频道的检测状态摘要。判定优先级与频道行一致。
struct ProbeView {
    state: &'static str,
    source: &'static str,
    exempt_layer: Option<String>,
    offline: bool,
    quality: Option<QualityResult>,
    health: Option<health::Entry>,
}

impl ProbeView {
    fn json(&self) -> Value {
        json!({
            "state": self.state,
            "source": self.source,
            "exempt_layer": self.exempt_layer,
            "offline": self.offline,
            "quality": self.quality.as_ref().map(result_json),
            "health": self
                .health
                .as_ref()
                .map(|entry| serde_json::to_value(entry).unwrap_or(Value::Null)),
        })
    }
}

/// 结果表里的稳定键。与质量引擎写入的结果键同形。
fn result_key(gid: &str, channel: &Channel) -> String {
    if channel.source_id.is_empty() {
        format!("channel:{gid}/{}", channel.id)
    } else {
        format!("sync:{}:{}", channel.source_id, channel.source_key)
    }
}

fn extra_nonempty(channel: &Channel, key: &str) -> bool {
    channel
        .extra
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
}

/// 频道在排序视图里的角色。只报告置顶或置底，其余为空。
fn view_role(group: &Group, channel: &Channel) -> Option<&'static str> {
    let view = group.sort_view.as_ref()?;
    if view.items.is_empty() {
        return None;
    }
    let key = sort_view::key(&channel.name);
    if key.is_empty() {
        return None;
    }
    let item = view.items.iter().find(|item| item.key == key)?;
    Some(if item.zone == "bottom" {
        "bottom"
    } else {
        "top"
    })
}

/// 计算一条频道的展示状态。
fn probe_view(
    config: &Config,
    group: &Group,
    channel: &Channel,
    result: Option<&QualityResult>,
    health_entries: &HashMap<String, health::Entry>,
) -> ProbeView {
    // 归档组不参与质量校验，也不计为免检。与 `/quality/exemptions` 口径一致。
    let exempt_layer = if group.access == "archived" {
        None
    } else {
        quality::exempt::channel(config, group, channel).map(|layer| layer.as_str().to_string())
    };
    let health_entry = health_entries
        .get(&format!("{}/{}", group.id, channel.id))
        .cloned();
    let offline_on_fail = config.offline_on_fail_for(&group.id, &channel.id);
    let health_enabled = config.health.enabled;
    let offline =
        health_enabled && offline_on_fail && health_entry.as_ref().is_some_and(|entry| !entry.ok);

    let quality_result = result.cloned();
    let (state, source) = if exempt_layer.is_some() {
        ("exempt", "exempt")
    } else if config.quality.enabled {
        match result {
            Some(item) if item.ok && item.action != "hidden" => ("ok", "quality"),
            Some(_) => ("error", "quality"),
            None => ("none", "quality"),
        }
    } else if !health_enabled {
        ("none", "none")
    } else {
        match &health_entry {
            Some(entry) if entry.ok => ("ok", "health"),
            Some(_) => ("error", "health"),
            None => ("none", "health"),
        }
    };

    ProbeView {
        state,
        source,
        exempt_layer,
        offline,
        quality: quality_result,
        health: health_entry,
    }
}

/// 分组质量汇总。统计口径与分组头一致。
fn quality_summary_json(
    config: &Config,
    group: &Group,
    results: &HashMap<String, QualityResult>,
) -> Value {
    let mut tested = 0usize;
    let mut valid = 0usize;
    let mut exempt = 0usize;
    let mut exempt_layers: BTreeMap<String, usize> = BTreeMap::new();
    for channel in &group.channels {
        if let Some(item) = results.get(&result_key(&group.id, channel)) {
            tested += 1;
            if item.ok && item.action != "hidden" {
                valid += 1;
            }
        }
        if group.access == "archived" {
            continue;
        }
        if let Some(layer) = quality::exempt::channel(config, group, channel) {
            exempt += 1;
            *exempt_layers.entry(layer.as_str().to_string()).or_insert(0) += 1;
        }
    }
    json!({
        "tested": tested,
        "valid": valid,
        "exempt": exempt,
        "exempt_layers": exempt_layers,
    })
}

/// 排序视图摘要。与前端 `summarizeView` 同口径。
fn view_summary_json(group: &Group) -> Value {
    let items = group
        .sort_view
        .as_ref()
        .map(|view| view.items.as_slice())
        .unwrap_or(&[]);
    let has_view = !items.is_empty();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for channel in &group.channels {
        let key = sort_view::key(&channel.name);
        if key.is_empty() {
            continue;
        }
        *counts.entry(key).or_insert(0) += 1;
    }
    let mut matched_channels = 0usize;
    let mut unmatched_items = 0usize;
    for item in items {
        let count = if item.key.is_empty() {
            0
        } else {
            counts.get(&item.key).copied().unwrap_or(0)
        };
        if count == 0 {
            unmatched_items += 1;
        }
        matched_channels += count;
    }
    let total_channels = group.channels.len();
    json!({
        "has_view": has_view,
        "item_count": items.len(),
        "matched_channels": matched_channels,
        "remainder_channels": total_channels.saturating_sub(matched_channels),
        "total_channels": total_channels,
        "unmatched_items": unmatched_items,
    })
}

/// 分组编辑弹窗的模式提示计数。
fn mode_summary_json(group: &Group) -> Value {
    let explicit = group
        .channels
        .iter()
        .filter(|channel| channel.mode.is_some())
        .count();
    let unsafe_count = group
        .channels
        .iter()
        .filter(|channel| !channel.source_id.is_empty() && channel.mode.is_none())
        .count();
    let unsafe_manual = group
        .channels
        .iter()
        .filter(|channel| {
            !channel.source_id.is_empty()
                && channel.mode.is_none()
                && channel.mode_source() == crate::config::model::MODE_SOURCE_MANUAL
        })
        .count();
    json!({
        "explicit": explicit,
        "unsafe_channels": unsafe_count,
        "unsafe_manual": unsafe_manual,
        "unsafe_backfill": unsafe_count.saturating_sub(unsafe_manual),
    })
}

fn group_summary_json(
    config: &Config,
    group: &Group,
    results: &HashMap<String, QualityResult>,
) -> Value {
    let mut value = serde_json::to_value(group).unwrap_or_else(|_| Value::Object(Map::new()));
    if let Some(object) = value.as_object_mut() {
        object.remove("channels");
        object.insert("channel_total".into(), json!(group.channels.len()));
        object.insert(
            "quality_summary".into(),
            quality_summary_json(config, group, results),
        );
        object.insert("view_summary".into(), view_summary_json(group));
        object.insert("mode_summary".into(), mode_summary_json(group));
    }
    value
}

fn all_results(
    state: &AppState,
    config: &Config,
) -> Result<HashMap<String, QualityResult>, ApiError> {
    let mut keys = Vec::new();
    for group in &config.groups {
        for channel in &group.channels {
            keys.push(result_key(&group.id, channel));
        }
    }
    state
        .quality_store
        .get_many(&keys)
        .map_err(|error| ApiError::internal(error.to_string()))
}

/// `GET /api/panel/groups`——分组页分组头列表。
pub async fn list_groups(
    actor: PanelUser,
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, ApiError> {
    let config = state.snapshot();
    let results = all_results(&state, &config)?;
    let items: Vec<Value> = config
        .groups
        .iter()
        .map(|group| group_summary_json(&config, group, &results))
        .collect();
    let sources: Vec<Value> = config
        .playlist
        .sources
        .iter()
        .map(|source| {
            json!({
                "id": source.id,
                "name": source.name,
                "enabled": source.enabled,
            })
        })
        .collect();
    let last_quality_run_id = state
        .quality_store
        .meta_get("last_run_id")
        .ok()
        .flatten()
        .unwrap_or_default();
    let play_token = page_play_token(&state, &actor)?;
    Ok(Json(json!({
        "meta": {
            "quality_enabled": config.quality.enabled,
            "health_enabled": config.health.enabled,
            "last_quality_run_id": last_quality_run_id,
            "revision": config.revision,
            "play_token": play_token,
            "sources": sources,
        },
        "items": items,
    })))
}

/// 频道详情返回里的播放地址由请求方会话和基础地址推导。
fn page_play_token(state: &AppState, actor: &PanelUser) -> Result<String, ApiError> {
    let user = state
        .users
        .find_user(&actor.user_id)
        .ok_or_else(ApiError::need_login)?;
    crate::http::routes::users::ensure_web_token(state, &user)
}

fn channel_item_json(
    group: &Group,
    channel: &Channel,
    probe: &ProbeView,
    base: &str,
    token: &str,
) -> Value {
    let effective_mode = group.effective_mode(channel);
    json!({
        "gid": group.id,
        "id": channel.id,
        "cid": channel.id,
        "name": channel.name,
        "source_name": channel.source_name,
        "url": channel.url,
        "play_url": playlist::entry_url(group, channel, base, token),
        "source_id": channel.source_id,
        "sync_follow": channel.sync_follow,
        "livestream": channel.livestream,
        "effective_mode": effective_mode,
        "mode_differs": effective_mode != group.mode,
        "all_tracks": effective_mode == "dash" && channel.selected_tracks.is_empty(),
        "has_tvg_id": extra_nonempty(channel, "tvg_id"),
        "has_logo": extra_nonempty(channel, "logo") || extra_nonempty(channel, "tvg_logo"),
        "prefetch": &channel.prefetch,
        "view_role": view_role(group, channel),
        "probe": probe.json(),
    })
}

fn parse_offset(raw: Option<&String>) -> Result<usize, ApiError> {
    match raw
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        None => Ok(0),
        Some(value) => value
            .parse::<usize>()
            .map_err(|_| ApiError::bad_request("offset 必须是整数")),
    }
}

fn parse_limit(raw: Option<&String>) -> Result<usize, ApiError> {
    match raw
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        None => Ok(DEFAULT_LIMIT),
        Some(value) => {
            let limit = value
                .parse::<usize>()
                .map_err(|_| ApiError::bad_request("limit 必须是整数"))?;
            Ok(if limit == 0 {
                DEFAULT_LIMIT
            } else {
                limit.min(MAX_LIMIT)
            })
        }
    }
}

/// `GET /api/panel/channels`——分组页频道列表、筛选与分页。
pub async fn list_channels(
    actor: PanelUser,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let config = state.snapshot();
    let gid = query
        .get("gid")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    if let Some(gid) = gid {
        if config.group(gid).is_none() {
            return Err(ApiError::not_found("Group not found"));
        }
    }

    let needle = query
        .get("q")
        .map(|value| value.trim().to_lowercase())
        .filter(|value| !value.is_empty());
    let probe_filter = match query
        .get("probe")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        None => None,
        Some(value) => Some(
            ProbeFilter::parse(value)
                .ok_or_else(|| ApiError::bad_request("probe 必须是 ok、error、exempt 或 none"))?,
        ),
    };
    let source_filter = query
        .get("source_id")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    let access_filter = query
        .get("access")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    if let Some(access) = access_filter {
        if access != "public" && access != "archived" {
            return Err(ApiError::bad_request("access 必须是 public 或 archived"));
        }
    }
    let order = match query
        .get("order")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        None | Some("effective") => "effective",
        Some("base") => "base",
        Some(_) => return Err(ApiError::bad_request("order 必须是 effective 或 base")),
    };
    let limit = parse_limit(query.get("limit"))?;
    let offset = parse_offset(query.get("offset"))?;

    let selected_groups: Vec<&Group> = match gid {
        Some(gid) => config
            .group(gid)
            .into_iter()
            .filter(|group| access_filter.is_none_or(|access| group.access == access))
            .collect(),
        None => config
            .groups
            .iter()
            .filter(|group| access_filter.is_none_or(|access| group.access == access))
            .collect(),
    };

    // 先按轻量条件取候选频道，保持分组顺序与组内有效顺序。
    let mut candidates: Vec<(&Group, usize)> = Vec::new();
    for group in &selected_groups {
        let indices = if order == "base" {
            (0..group.channels.len()).collect::<Vec<_>>()
        } else {
            sort_view::ordered_indices(group)
        };
        for index in indices {
            let channel = &group.channels[index];
            if let Some(source_id) = source_filter {
                if channel.source_id != source_id {
                    continue;
                }
            }
            if let Some(needle) = needle.as_deref() {
                let haystack =
                    format!("{} {} {}", channel.id, channel.name, channel.url).to_lowercase();
                if !haystack.contains(needle) {
                    continue;
                }
            }
            candidates.push((group, index));
        }
    }

    let keys: Vec<String> = candidates
        .iter()
        .map(|(group, index)| result_key(&group.id, &group.channels[*index]))
        .collect();
    let results = state
        .quality_store
        .get_many(&keys)
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let health_entries = state.health.snapshot();

    let mut matched: Vec<(&Group, usize, ProbeView)> = Vec::new();
    let mut facet_counts: HashMap<String, usize> = HashMap::new();
    for (group, index) in candidates {
        let channel = &group.channels[index];
        let probe = probe_view(
            &config,
            group,
            channel,
            results.get(&result_key(&group.id, channel)),
            &health_entries,
        );
        if let Some(filter) = probe_filter {
            if probe.state != filter.as_str() {
                continue;
            }
        }
        *facet_counts.entry(group.id.clone()).or_insert(0) += 1;
        matched.push((group, index, probe));
    }

    let total = matched.len();
    let start = offset.min(total);
    let end = start.saturating_add(limit).min(total);
    let page = &matched[start..end];
    let token = if page.is_empty() {
        String::new()
    } else {
        page_play_token(&state, &actor)?
    };
    let base = base_url(&headers);
    let items: Vec<Value> = page
        .iter()
        .map(|(group, index, probe)| {
            channel_item_json(group, &group.channels[*index], probe, &base, &token)
        })
        .collect();

    let facet_groups: Vec<Value> = selected_groups
        .iter()
        .filter_map(|group| {
            let matched = *facet_counts.get(&group.id)?;
            Some(json!({ "id": group.id, "matched": matched }))
        })
        .collect();
    let has_more = start.saturating_add(items.len()) < total;
    Ok(Json(json!({
        "items": items,
        "total": total,
        "offset": offset,
        "limit": limit,
        "has_more": has_more,
        "order": order,
        "facets": {
            "groups": facet_groups,
            "total_groups": facet_groups.len(),
        },
    })))
}

/// `GET /api/panel/groups/{gid}/channels/{cid}`——编辑弹窗按需读取完整频道。
pub async fn channel_detail(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path((gid, cid)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let config = state.snapshot();
    let group = config
        .group(&gid)
        .ok_or_else(|| ApiError::not_found("Group not found"))?;
    let channel = group
        .channels
        .iter()
        .find(|channel| channel.id == cid)
        .ok_or_else(|| ApiError::not_found("Channel not found"))?;
    let channel =
        serde_json::to_value(channel).map_err(|error| ApiError::internal(error.to_string()))?;
    let effective = super::quality::effective_value(&config, Some(&gid), Some(&cid));
    Ok(Json(json!({
        "channel": channel,
        "effective": effective,
    })))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MoveAction {
    Top,
    Up,
    Down,
    Before,
    After,
}

#[derive(Debug)]
enum OrderError {
    GroupMissing,
    ChannelMissing,
    GroupAnchorMissing,
    ChannelAnchorMissing,
    HasSortView,
}

impl std::fmt::Display for OrderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::GroupMissing => "Group not found",
            Self::ChannelMissing => "Channel not found",
            Self::GroupAnchorMissing => "anchored group not found",
            Self::ChannelAnchorMissing => "anchored channel not found",
            Self::HasSortView => "group has sort view",
        })
    }
}

impl std::error::Error for OrderError {}

fn parse_move(body: &Value) -> Result<(MoveAction, Option<String>), ApiError> {
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let parsed = match action {
        "top" => MoveAction::Top,
        "up" => MoveAction::Up,
        "down" => MoveAction::Down,
        "before" => MoveAction::Before,
        "after" => MoveAction::After,
        _ => {
            return Err(ApiError::bad_request(
                "action 必须是 top、up、down、before 或 after",
            ))
        }
    };
    let anchor = body
        .get("anchor")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if matches!(parsed, MoveAction::Before | MoveAction::After) && anchor.is_none() {
        return Err(ApiError::bad_request("before 或 after 需要 anchor"));
    }
    Ok((parsed, anchor))
}

fn apply_move<T>(
    items: &mut Vec<T>,
    from: usize,
    action: MoveAction,
    target: Option<usize>,
) -> bool {
    match action {
        MoveAction::Top => {
            if from == 0 {
                return false;
            }
            let item = items.remove(from);
            items.insert(0, item);
            true
        }
        MoveAction::Up => {
            if from == 0 {
                return false;
            }
            items.swap(from, from - 1);
            true
        }
        MoveAction::Down => {
            if from + 1 >= items.len() {
                return false;
            }
            items.swap(from, from + 1);
            true
        }
        MoveAction::Before | MoveAction::After => {
            let Some(target) = target else {
                return false;
            };
            if from == target || target >= items.len() {
                return false;
            }
            let item = items.remove(from);
            let anchor_index = if from < target { target - 1 } else { target };
            let insert_at = anchor_index + usize::from(matches!(action, MoveAction::After));
            let insert_at = insert_at.min(items.len());
            let changed = insert_at != from;
            items.insert(insert_at, item);
            changed
        }
    }
}

fn map_order_error(error: anyhow::Error) -> ApiError {
    match error.downcast_ref::<OrderError>() {
        Some(OrderError::GroupMissing) => ApiError::not_found("Group not found"),
        Some(OrderError::ChannelMissing) => ApiError::not_found("Channel not found"),
        Some(OrderError::GroupAnchorMissing) => ApiError::bad_request("目标分组不存在"),
        Some(OrderError::ChannelAnchorMissing) => ApiError::bad_request("目标频道不存在"),
        Some(OrderError::HasSortView) => {
            ApiError::conflict("分组有排序视图，请在排序视图里调整频道顺序")
        }
        None => ApiError::internal(error.to_string()),
    }
}

/// `POST /api/panel/groups/{gid}/order`——调整分组顺序。
pub async fn move_group(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path(gid): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let (action, anchor) = parse_move(&body)?;
    state
        .mutate_order(|config| {
            let from = config
                .groups
                .iter()
                .position(|group| group.id == gid)
                .ok_or(OrderError::GroupMissing)?;
            let target = match action {
                MoveAction::Before | MoveAction::After => {
                    let anchor = anchor.as_deref().ok_or(OrderError::GroupAnchorMissing)?;
                    Some(
                        config
                            .groups
                            .iter()
                            .position(|group| group.id == anchor)
                            .ok_or(OrderError::GroupAnchorMissing)?,
                    )
                }
                _ => None,
            };
            apply_move(&mut config.groups, from, action, target);
            Ok(())
        })
        .await
        .map_err(map_order_error)?;
    tracing::info!(group = %gid, "调整分组顺序");
    Ok(Json(json!({ "ok": true })))
}

/// `POST /api/panel/groups/{gid}/channels/{cid}/order`——调整频道基础顺序。
pub async fn move_channel(
    PanelAuth(_): PanelAuth,
    State(state): State<Arc<AppState>>,
    Path((gid, cid)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let (action, anchor) = parse_move(&body)?;
    state
        .mutate_order(|config| {
            let group = config.group_mut(&gid).ok_or(OrderError::GroupMissing)?;
            if group
                .sort_view
                .as_ref()
                .is_some_and(|view| !view.items.is_empty())
            {
                return Err(OrderError::HasSortView.into());
            }
            let from = group
                .channels
                .iter()
                .position(|channel| channel.id == cid)
                .ok_or(OrderError::ChannelMissing)?;
            let target = match action {
                MoveAction::Before | MoveAction::After => {
                    let anchor = anchor.as_deref().ok_or(OrderError::ChannelAnchorMissing)?;
                    Some(
                        group
                            .channels
                            .iter()
                            .position(|channel| channel.id == anchor)
                            .ok_or(OrderError::ChannelAnchorMissing)?,
                    )
                }
                _ => None,
            };
            apply_move(&mut group.channels, from, action, target);
            Ok(())
        })
        .await
        .map_err(map_order_error)?;
    tracing::info!(group = %gid, channel = %cid, "调整频道顺序");
    Ok(Json(json!({ "ok": true })))
}

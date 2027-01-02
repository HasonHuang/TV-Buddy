//! 质量校验调度：周期、预算与手动入口。

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use crate::{
    config::model::{is_dash_url, Channel, Config, Group, PlaylistSource},
    state::AppState,
    subscription::{source_group_prefix, sync_target_marker, PlannedChannel, PlannedGroup},
};

use super::{
    admission::{url_hash_hex, Candidate, CandidateScope, ProbeSignature},
    commit::materialized_fingerprint,
    engine::{candidate_headers, due_targets, RunTrigger},
    hooks::put_fresh_state_tx,
    identity::{self, PendingKind, PENDING_PAYLOAD_VERSION},
    probe::{ProbeLimits, ProbeMode},
    queue::{
        CancelFlag, ParentKind, ParentRun, ParentState, SlotKey, Task, TaskStats, TaskTrigger,
    },
    rules::{effective_rules, EffectiveRules},
    state::{RunError, RunMode, RunScope},
    store::{QualityResult, QualityStore},
    task_store::{GuardScope, PendingPayload, PendingRow, PendingState, SourceState, TaskStore},
    worker::{self, WorkItem, WorkItemClass},
};

/// 单轮可处理的频道数。
pub fn run_limit(budget_mb: u64, per_channel_mb: f64, max_channels: u64) -> usize {
    let by_count = if max_channels == 0 {
        usize::MAX
    } else {
        usize::try_from(max_channels).unwrap_or(usize::MAX)
    };
    if budget_mb == 0 || per_channel_mb <= 0.0 {
        return by_count;
    }
    let by_budget = (budget_mb as f64 / per_channel_mb).floor() as usize;
    // 预算小于单频道估算时仍跑一个。否则设置一个合法预算会让功能静默失效。
    by_budget.max(1).min(by_count)
}

/// 队列路径检查周期与扫描待决行的间隔。
pub const PENDING_SCAN_INTERVAL_SECS: u64 = 30;

/// 物化频道的上游分组名。读取 `extra["group_title"]`，不读取 `Group.source_group`。
fn channel_upstream_group(channel: &Channel) -> &str {
    channel
        .extra
        .get("group_title")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
}

pub(crate) fn scope_matches_channel(scope: &RunScope, group: &Group, channel: &Channel) -> bool {
    match scope {
        RunScope::All => true,
        RunScope::Source(id) => &channel.source_id == id,
        RunScope::Group(id) => &group.id == id,
        RunScope::Channel(gid, cid) => &group.id == gid && &channel.id == cid,
        RunScope::UpstreamGroup { source_id, name } => {
            let name = name.trim();
            &channel.source_id == source_id
                && !name.is_empty()
                && channel_upstream_group(channel) == name
        }
        RunScope::SourceKey { source_id, key } => {
            let key = key.trim();
            &channel.source_id == source_id && !key.is_empty() && channel.source_key.as_str() == key
        }
    }
}

/// 结果记录对应的同步结果键。
pub(crate) fn sync_result_key(source_id: &str, key: &str) -> String {
    format!("sync:{source_id}:{key}")
}

/// 按源配置推断可恢复的目标分组身份。仅用于原分组已删除的孤儿结果。
fn orphan_group_guess(source: &PlaylistSource, display_clean: &str) -> (String, String, String) {
    let merge_new_original = source
        .merge_new
        .iter()
        .find(|(_, value)| value.trim() == display_clean)
        .map(|(key, _)| key.clone());
    let group_map_original = source
        .group_map
        .iter()
        .find(|(_, value)| value.trim() == display_clean)
        .map(|(key, _)| key.clone());
    let original = merge_new_original
        .or(group_map_original)
        .unwrap_or_else(|| display_clean.to_string());
    if let Some(id) = source
        .merge_into
        .iter()
        .find(|(key, _)| key.as_str() == original.as_str())
        .map(|(_, id)| id.trim().to_string())
        .filter(|id| !id.is_empty())
    {
        return (original, format!("gid:{id}"), id);
    }
    if let Some(name) = source
        .merge_new
        .iter()
        .find(|(key, _)| key.as_str() == original.as_str())
        .map(|(_, name)| name.trim().to_string())
        .filter(|name| !name.is_empty())
    {
        return (original, format!("new:{name}"), String::new());
    }
    let channel_target = source
        .channel_overrides
        .values()
        .filter_map(|item| item.target_group.as_ref())
        .find(|target| target.mode.trim() == "new" && target.value.trim() == display_clean);
    if let Some(target) = channel_target {
        return (
            original,
            format!("new:{}", target.value.trim()),
            String::new(),
        );
    }
    let merge = source.merge_group.trim();
    if source.group_mode.trim() == "merge" && !merge.is_empty() {
        return (original, format!("merge:{merge}"), String::new());
    }
    (original.clone(), format!("group:{original}"), String::new())
}

fn orphan_channel_id_base(result: &QualityResult) -> String {
    let cid = result.cid.trim();
    if !cid.is_empty() {
        return cid.to_string();
    }
    let hash = url_hash_hex(&result.url);
    format!("s-{}", &hash[..hash.len().min(8)])
}

/// 从已移除的结果记录重建一个同步新候选与准入载荷。
///
/// 结果只保留展示字段；分组身份优先复用现有分组，分组已删除时按源配置推断。
pub(crate) fn orphan_sync_plan(
    config: &Config,
    source: &PlaylistSource,
    result: &QualityResult,
) -> Option<(Candidate, PendingPayload)> {
    let url = result.url.trim();
    let source_key = result.source_key.trim();
    if url.is_empty() || source_key.is_empty() {
        return None;
    }
    let target_group_name = if result.target_group.trim().is_empty() {
        "未分组".to_string()
    } else {
        result.target_group.trim().to_string()
    };
    let prefix = source_group_prefix(source);
    let display_clean = target_group_name
        .strip_prefix(&prefix)
        .unwrap_or(&target_group_name)
        .to_string();
    let existing_group = config
        .groups
        .iter()
        .find(|group| {
            !result.gid.trim().is_empty()
                && group.id == result.gid
                && ((group.origin == "sync" && group.source_id == source.id)
                    || source.references_group_id(&group.id)
                    || identity::rule_targets_group(config, source, &group.id))
        })
        .or_else(|| {
            config.groups.iter().find(|group| {
                group.origin == "sync"
                    && group.source_id == source.id
                    && group.name == target_group_name
            })
        });
    let base_key = crate::naming::key_base(source_key);
    let (key_group, key_name) = base_key
        .strip_prefix("name:")
        .and_then(|rest| rest.split_once('\u{1f}'))
        .map(|(group, name)| (group.to_string(), name.to_string()))
        .unwrap_or_default();
    let stored_name = result.source_name.trim();
    let stored_group = result.source_group.trim();
    let stored_tvg = result.tvg_id.trim();
    let result_name = result.name.trim();
    let probe_name = if !stored_name.is_empty() {
        stored_name.to_string()
    } else if !key_name.is_empty() {
        key_name
    } else if !result_name.is_empty() {
        result_name.to_string()
    } else {
        source_key.to_string()
    };
    let channel_name = if result_name.is_empty() {
        probe_name.clone()
    } else {
        result_name.to_string()
    };
    // 恢复候选时复用全局规则判定，避免回到源级目标。
    let preview = crate::subscription::preview_source(config, source);
    let tvg_from_key = base_key.strip_prefix("id:").map(str::to_string);
    let tvg_id = if !stored_tvg.is_empty() {
        stored_tvg.to_string()
    } else {
        tvg_from_key.unwrap_or_default()
    };
    let probe_original = if !stored_group.is_empty() {
        stored_group.to_string()
    } else {
        existing_group
            .map(|group| group.source_group.trim())
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| (!key_group.is_empty()).then_some(key_group))
            .unwrap_or_else(|| display_clean.clone())
    };
    let probe_entry = crate::m3u::Entry {
        name: probe_name.clone(),
        url: url.to_string(),
        tvg_id: (!tvg_id.is_empty()).then_some(tvg_id.clone()),
        group_title: Some(probe_original.clone()),
        ..crate::m3u::Entry::default()
    };
    let probe_parts = crate::naming::RefParts::from_entry(&probe_entry, &probe_original);
    let global_hit =
        crate::subs::match_global_rule(&probe_entry, &probe_original, &probe_parts, &preview);
    let match_rule = global_hit
        .as_ref()
        .map(|hit| hit.rule_id.clone())
        .unwrap_or_default();
    let (original, target, merge_id, group_name) = if let Some(hit) = global_hit {
        (
            probe_original,
            format!("mgid:{}", hit.target_group),
            hit.target_group,
            hit.target_name,
        )
    } else if let Some(group) = existing_group {
        let original = if group.source_group.trim().is_empty() {
            display_clean.clone()
        } else {
            group.source_group.clone()
        };
        let marker = sync_target_marker(group).trim();
        let (target, merge_id) = if marker.is_empty() {
            (format!("gid:{}", group.id), group.id.clone())
        } else {
            (
                marker.to_string(),
                marker.strip_prefix("gid:").unwrap_or("").to_string(),
            )
        };
        (original, target, merge_id, group.name.clone())
    } else {
        let existing_override = source
            .channel_overrides
            .values()
            .filter_map(|item| item.target_group.as_ref())
            .find(|target| {
                target.mode.trim() == "existing"
                    && !result.gid.trim().is_empty()
                    && target.value.trim() == result.gid.trim()
            });
        if let Some(target) = existing_override {
            let id = target.value.trim().to_string();
            (
                display_clean.clone(),
                format!("gid:{id}"),
                id,
                target_group_name.clone(),
            )
        } else {
            let (original, target, merge_id) = orphan_group_guess(source, &display_clean);
            (original, target, merge_id, target_group_name.clone())
        }
    };
    let planned_channel = PlannedChannel {
        key: source_key.to_string(),
        id_base: orphan_channel_id_base(result),
        name: channel_name.clone(),
        source_name: probe_name.clone(),
        rule_key: source_key.to_string(),
        output_hidden: false,
        match_rule,
        url: url.to_string(),
        source_group: original.clone(),
        target: target.clone(),
        tvg_id: (!tvg_id.is_empty()).then_some(tvg_id.clone()),
        tvg_name: None,
        tvg_logo: None,
        headers: Vec::new(),
        dash: is_dash_url(url),
    };
    let planned_group = PlannedGroup {
        original: original.clone(),
        target: target.clone(),
        name: group_name.clone(),
        merge_id,
        count: 1,
        quality: None,
    };
    let rules_group = existing_group.cloned().unwrap_or_else(|| Group {
        id: result.gid.clone(),
        name: group_name.clone(),
        source_id: source.id.clone(),
        origin: "sync".into(),
        source_group: original.clone(),
        ..Group::default()
    });
    let mut rules_channel = Channel {
        id: result.cid.clone(),
        name: channel_name.clone(),
        source_name: probe_name.clone(),
        url: url.to_string(),
        source_id: source.id.clone(),
        source_key: source_key.to_string(),
        ..Channel::default()
    };
    rules_channel.extra.insert(
        "group_title".into(),
        serde_json::Value::String(original.clone()),
    );
    let headers = existing_group
        .map(|group| candidate_headers(group, &rules_channel))
        .unwrap_or_default();
    let rules = effective_rules(config, &rules_group, &rules_channel);
    let candidate = Candidate {
        key: sync_result_key(&source.id, source_key),
        scope: CandidateScope::Sync,
        source_id: source.id.clone(),
        source_key: source_key.to_string(),
        gid: result.gid.clone(),
        cid: result.cid.clone(),
        name: channel_name.clone(),
        target_group: group_name,
        source_name: probe_name.clone(),
        source_group: original.clone(),
        tvg_id: tvg_id.clone(),
        url: url.to_string(),
        existing_url: None,
        headers,
        proxy: config
            .proxy_for(&result.gid, &result.cid)
            .cloned()
            .or_else(|| source.proxy.clone()),
        rules,
        url_hash: url_hash_hex(url),
        is_url_change: false,
        sync_follow: true,
        offline_on_fail: false,
        interval_secs: config.quality.interval_hours.saturating_mul(3_600),
        previous_first_fail_at: result.first_fail_at,
    };
    Some((
        candidate,
        PendingPayload {
            channel: planned_channel,
            group: planned_group,
        },
    ))
}

/// 查找源频道范围对应的孤儿同步结果。仅在配置与待决队列均无该键时命中。
pub(crate) fn orphan_result_for_scope(
    config: &Config,
    results: &QualityStore,
    scope: &RunScope,
) -> Option<(QualityResult, Candidate, PendingPayload)> {
    let RunScope::SourceKey { source_id, key } = scope else {
        return None;
    };
    let key = key.trim();
    if source_id.is_empty() || key.is_empty() {
        return None;
    }
    let source = config.playlist.sources.iter().find(|source| {
        source.id == source_id.as_str() && source.enabled && source.mode == "sync"
    })?;
    let result = results
        .get(&sync_result_key(source_id, key))
        .ok()
        .flatten()?;
    if result.scope != "sync"
        || result.source_id != source_id.as_str()
        || result.source_key.as_str() != key
        || result.url.trim().is_empty()
    {
        return None;
    }
    let (candidate, payload) = orphan_sync_plan(config, source, &result)?;
    Some((result, candidate, payload))
}

fn pending_payload(row: &PendingRow) -> Option<PendingPayload> {
    serde_json::from_str::<PendingPayload>(&row.payload).ok()
}

/// 判断 pending 行是否属于范围。上游分组只取 `payload.channel.source_group`。
pub fn pending_matches_scope(
    config: &Config,
    scope: &RunScope,
    row: &PendingRow,
    payload: &PendingPayload,
) -> bool {
    match scope {
        RunScope::All => true,
        RunScope::Source(id) => &row.source_id == id,
        RunScope::Group(gid) => {
            if payload.group.merge_id == *gid {
                return true;
            }
            let Some(source) = config
                .playlist
                .sources
                .iter()
                .find(|source| source.id == row.source_id)
            else {
                return false;
            };
            crate::subscription::find_target_group(&config.groups, source, &payload.group)
                .is_some_and(|index| config.groups[index].id == *gid)
        }
        RunScope::Channel(gid, cid) => &row.existing_gid == gid && &row.existing_cid == cid,
        RunScope::UpstreamGroup { source_id, name } => {
            let name = name.trim();
            &row.source_id == source_id
                && !name.is_empty()
                && payload.channel.source_group.trim() == name
        }
        RunScope::SourceKey { source_id, key } => {
            let key = key.trim();
            if &row.source_id != source_id || key.is_empty() {
                return false;
            }
            if row.existing_key.as_str() == key || row.planned_key.as_str() == key {
                return true;
            }
            // 当前配置中该源的 key 对应频道，其 pending 现有身份也命中。
            !row.existing_gid.is_empty()
                && !row.existing_cid.is_empty()
                && config.groups.iter().any(|group| {
                    group.id == row.existing_gid
                        && group.channels.iter().any(|channel| {
                            channel.id == row.existing_cid
                                && channel.source_id.as_str() == source_id.as_str()
                                && channel.source_key.as_str() == key
                        })
                })
        }
    }
}

fn pending_row_active(config: &Config, row: &PendingRow, payload: Option<&PendingPayload>) -> bool {
    let Some(payload) = payload else {
        return false;
    };
    let Some(source) = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == row.source_id)
    else {
        return false;
    };
    if row.kind == PendingKind::UrlChange {
        if let Some((group, channel)) = identity::locate_existing_channel(config, source, row) {
            if crate::quality::exempt::channel(config, group, channel).is_some() {
                return false;
            }
        }
    }
    let target = identity::pending_target_group(config, source, &payload.group);
    crate::quality::exempt::candidate(
        source,
        target,
        &payload.channel.source_group,
        &payload.channel.rule_key,
        &payload.channel.url,
    )
    .is_none()
}

fn source_exists(config: &Config, source_id: &str) -> bool {
    config
        .playlist
        .sources
        .iter()
        .any(|source| source.id.as_str() == source_id)
}

fn materialized_exists_in_scope(config: &Config, scope: &RunScope) -> bool {
    config.groups.iter().any(|group| {
        group
            .channels
            .iter()
            .any(|channel| scope_matches_channel(scope, group, channel))
    })
}

fn pending_exists_in_scope(config: &Config, rows: &[PendingRow], scope: &RunScope) -> bool {
    rows.iter().any(|row| {
        pending_payload(row)
            .is_some_and(|payload| pending_matches_scope(config, scope, row, &payload))
    })
}

/// 判断范围是否指向配置或待决行中存在对象。
pub fn scope_exists(config: &Config, pending: &TaskStore, scope: &RunScope) -> bool {
    let pending_rows = pending.all_pending().unwrap_or_default();
    match scope {
        RunScope::All => {
            config.playlist.sources.iter().any(|source| source.enabled)
                || config
                    .groups
                    .iter()
                    .filter(|group| group.access != "archived")
                    .flat_map(|group| group.channels.iter())
                    .any(|channel| channel.source_id.is_empty())
        }
        RunScope::Source(id) => config
            .playlist
            .sources
            .iter()
            .any(|source| &source.id == id),
        RunScope::Group(id) => {
            config.group(id).is_some()
                || pending_rows.iter().any(|row| {
                    pending_payload(row)
                        .is_some_and(|payload| pending_matches_scope(config, scope, row, &payload))
                })
        }
        RunScope::Channel(gid, cid) => {
            config
                .group(gid)
                .is_some_and(|group| group.channels.iter().any(|channel| &channel.id == cid))
                || pending_rows
                    .iter()
                    .any(|row| &row.existing_gid == gid && &row.existing_cid == cid)
        }
        RunScope::UpstreamGroup { source_id, .. } | RunScope::SourceKey { source_id, .. } => {
            source_exists(config, source_id)
                && (materialized_exists_in_scope(config, scope)
                    || pending_exists_in_scope(config, &pending_rows, scope))
        }
    }
}

/// 范围内是否还有参与质量检测的对象。全免检时不启动空运行。
pub fn scope_has_active(config: &Config, pending: &TaskStore, scope: &RunScope) -> bool {
    if config
        .groups
        .iter()
        .filter(|group| group.access != "archived")
        .flat_map(|group| group.channels.iter().map(move |channel| (group, channel)))
        .filter(|(group, channel)| scope_matches_channel(scope, group, channel))
        .any(|(group, channel)| crate::quality::exempt::channel(config, group, channel).is_none())
    {
        return true;
    }
    if !config.quality.enabled {
        // 质量全局关闭时 pending 应已清理，不得单独构成活跃范围。
        return false;
    }
    pending.all_pending().unwrap_or_default().iter().any(|row| {
        let Some(payload) = pending_payload(row) else {
            return false;
        };
        pending_matches_scope(config, scope, row, &payload)
            && pending_row_active(config, row, Some(&payload))
    })
}

/// 范围是否存在可校验对象。配置与待决队列为空时，允许命中同步结果记录。
pub fn scope_exists_with_results(
    config: &Config,
    pending: &TaskStore,
    results: &QualityStore,
    scope: &RunScope,
) -> bool {
    scope_exists(config, pending, scope)
        || orphan_result_for_scope(config, results, scope).is_some()
}

/// 范围内是否存在参与质量检测的对象。配置与待决队列为空时检查孤儿结果。
pub fn scope_has_active_with_results(
    config: &Config,
    pending: &TaskStore,
    results: &QualityStore,
    scope: &RunScope,
) -> bool {
    if scope_exists(config, pending, scope) {
        return scope_has_active(config, pending, scope);
    }
    orphan_result_for_scope(config, results, scope)
        .is_some_and(|(_, candidate, _)| !config.quality.enabled || candidate.rules.enabled)
}

pub(crate) fn probe_mode(value: &str) -> ProbeMode {
    match value {
        "playlist" => ProbeMode::Playlist,
        "speed" => ProbeMode::Speed,
        "full" => ProbeMode::Full,
        _ => ProbeMode::Reachability,
    }
}

fn probe_rank(mode: ProbeMode) -> u8 {
    match mode {
        ProbeMode::Reachability => 0,
        ProbeMode::Playlist => 1,
        ProbeMode::Speed => 2,
        ProbeMode::Full => 3,
    }
}

fn mode_at_least(configured: ProbeMode, required: ProbeMode) -> ProbeMode {
    if probe_rank(required) > probe_rank(configured) {
        required
    } else {
        configured
    }
}

/// 规则需要更深的探测数据时自动提升档位。
///
/// 设计见 `docs/design/13-availability-and-speedtest.md` §5.5：
/// 速率规则至少 `speed`，分辨率与广告规则至少 `playlist`。
pub(crate) fn required_probe_mode(config: &Config, rules: &EffectiveRules) -> ProbeMode {
    let mut mode = probe_mode(&config.quality.probe_mode);
    if rules.min_resolution_px.is_some() || rules.max_resolution_px.is_some() {
        mode = mode_at_least(mode, ProbeMode::Playlist);
    }
    if rules.min_speed_mib > 0.0
        || rules
            .resolution_speed_map
            .values()
            .any(|speed| *speed > 0.0)
    {
        mode = mode_at_least(mode, ProbeMode::Speed);
    }
    if rules.fallback_speed_mib > 0.0 {
        mode = mode_at_least(mode, ProbeMode::Speed);
    }
    mode
}

pub(crate) fn probe_limits(
    config: &Config,
    ffprobe_path: PathBuf,
    ffprobe_ready: bool,
) -> ProbeLimits {
    ProbeLimits {
        timeout: Duration::from_secs(config.quality.timeout_secs.max(1)),
        speed_timeout: Duration::from_secs(config.quality.speed_timeout_secs.max(1)),
        max_playlist_bytes: (config.quality.max_playlist_kb as usize).saturating_mul(1024),
        max_sample_bytes: config.quality.sample_bytes_kb.saturating_mul(1024),
        max_sample_secs: config.quality.sample_secs,
        sample_segments: config.quality.sample_segments as usize,
        ffprobe: config.quality.ffprobe,
        ffprobe_ready,
        ffprobe_path,
        ffprobe_timeout: Duration::from_secs(config.quality.ffprobe_timeout_secs),
        ffprobe_sample_bytes: (config.quality.ffprobe_sample_kb as usize).saturating_mul(1024),
        ffprobe_min_speed_mib: config.quality.ffprobe_min_speed_mib,
    }
}

/// 全局关闭时手动校验只测量。
pub fn measure_only_for(config: &Config) -> bool {
    !config.quality.enabled
}

/// 手动检测入队失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualRunError {
    QueueDisabled,
    Disabled,
    InvalidScope,
    ScopeMissing,
    NoActive,
}

/// 手动检测入队结果。
#[derive(Debug, Clone)]
pub struct ManualEnqueue {
    pub run_id: String,
    pub parent_run_id: String,
    /// 前方等待的父运行数；0 表示无更早排队。
    pub queued: usize,
    /// 手动等待队列 1-based 名次；立即活动为 0。
    pub position: usize,
    pub measure_only: bool,
    pub bypass_cache: bool,
}

fn scope_shape_valid(scope: &RunScope) -> bool {
    match scope {
        RunScope::All => true,
        RunScope::Source(id) | RunScope::Group(id) => !id.trim().is_empty(),
        RunScope::Channel(gid, cid) => !gid.trim().is_empty() && !cid.trim().is_empty(),
        RunScope::UpstreamGroup { source_id, name } => {
            !source_id.trim().is_empty() && !name.trim().is_empty()
        }
        RunScope::SourceKey { source_id, key } => {
            !source_id.trim().is_empty() && !key.trim().is_empty()
        }
    }
}

/// 将一次手动检测请求注册为父运行。
pub fn enqueue_manual_run(
    state: &Arc<AppState>,
    scope: RunScope,
    bypass_cache: bool,
) -> Result<ManualEnqueue, ManualRunError> {
    let config = state.snapshot();
    if !config.quality.queue_enabled {
        return Err(ManualRunError::QueueDisabled);
    }
    if !scope_shape_valid(&scope) {
        return Err(ManualRunError::InvalidScope);
    }
    let measure_only = !config.quality.enabled;
    if !measure_only {
        if !scope_exists_with_results(&config, &state.task_store, &state.quality_store, &scope) {
            return Err(ManualRunError::ScopeMissing);
        }
        if !scope_has_active_with_results(&config, &state.task_store, &state.quality_store, &scope)
        {
            return Err(ManualRunError::NoActive);
        }
    }
    let now = crate::schedule::now_epoch();
    let work = build_detect_work(
        state,
        &config,
        &scope,
        TaskTrigger::Manual,
        true,
        measure_only,
        now,
    )
    .map_err(|error| {
        tracing::warn!(%error, "构造手动检测工作失败");
        ManualRunError::NoActive
    })?;
    let child_slots: Vec<SlotKey> = work.into_iter().map(|(slot, _)| slot).collect();
    if child_slots.is_empty() {
        return Err(ManualRunError::NoActive);
    }
    let run_id = format!("q-{}", uuid::Uuid::new_v4());
    let parent = ParentRun {
        run_id: run_id.clone(),
        trigger: RunTrigger::Manual,
        scope,
        kind: ParentKind::Manual,
        state: ParentState::Queued,
        cancel: CancelFlag::new(),
        created_at: now,
        started_at: None,
        finished_at: None,
        children: BTreeMap::new(),
        stats: super::queue::TaskStats::default(),
        bypass_cache,
        include_not_due: true,
        measure_only,
    };
    let _ = state
        .quality_queue
        .register_parent(parent, child_slots, now);
    let snapshot = state.quality_queue.parent_snapshot(&run_id, now);
    let position = snapshot
        .as_ref()
        .map_or(0, |snapshot| snapshot.queue_position);
    let queued = if snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.state == ParentState::Queued)
    {
        position.saturating_sub(1)
    } else {
        0
    };
    Ok(ManualEnqueue {
        run_id: run_id.clone(),
        parent_run_id: run_id,
        queued,
        position,
        measure_only,
        bypass_cache,
    })
}

/// 构造检测工作项，按槽分组。
#[allow(clippy::too_many_arguments)]
pub fn build_detect_work(
    state: &Arc<AppState>,
    config: &Config,
    scope: &RunScope,
    trigger: TaskTrigger,
    include_not_due: bool,
    measure_only: bool,
    now: i64,
) -> anyhow::Result<Vec<(SlotKey, Vec<WorkItem>)>> {
    let ffprobe_ready = if config.quality.ffprobe {
        state
            .ffprobe_ready
            .try_read()
            .ok()
            .and_then(|guard| *guard)
            .unwrap_or(false)
    } else {
        false
    };
    let probe = ProbeSignature::from_config(config, ffprobe_ready);
    let include_not_due = include_not_due || trigger == TaskTrigger::Manual;

    let mut slots: BTreeMap<SlotKey, Vec<WorkItem>> = BTreeMap::new();
    for group in &config.groups {
        if group.access == "archived" {
            continue;
        }
        for channel in &group.channels {
            if !scope_matches_channel(scope, group, channel) {
                continue;
            }
            if channel.source_id.is_empty() {
                if crate::quality::exempt::channel(config, group, channel).is_none() {
                    slots
                        .entry(SlotKey::ManualChannel {
                            gid: group.id.clone(),
                            cid: channel.id.clone(),
                        })
                        .or_default();
                }
            } else if let Some(source) = config
                .playlist
                .sources
                .iter()
                .find(|source| source.id == channel.source_id)
            {
                if source.enabled && source.mode == "sync" {
                    slots.entry(SlotKey::Source(source.id.clone())).or_default();
                }
            }
        }
    }

    let due = due_targets(
        config,
        &state.quality_store,
        &state.task_store,
        scope,
        now,
        0,
        measure_only,
        include_not_due,
        &probe,
    )?;
    for candidate in due.items {
        if candidate.scope == super::admission::CandidateScope::Manual {
            if candidate.source_id.is_empty() {
                let slot = SlotKey::ManualChannel {
                    gid: candidate.gid.clone(),
                    cid: candidate.cid.clone(),
                };
                slots.entry(slot.clone()).or_default().push(WorkItem {
                    candidate,
                    pending_id: None,
                    payload: None,
                    identity_key: String::new(),
                    candidate_fingerprint: None,
                    class: WorkItemClass::ManualChannel,
                });
            }
            continue;
        }
        let Some(source) = config.playlist.sources.iter().find(|source| {
            source.id == candidate.source_id && source.enabled && source.mode == "sync"
        }) else {
            continue;
        };
        if let Some(previous) = state.quality_store.get(&candidate.key)? {
            if matches!(previous.action.as_str(), "held" | "removal_paused")
                && !matches!(scope, RunScope::All)
                && previous.guard_scope == "all"
            {
                continue;
            }
        }
        let Some(state_row) = state.task_store.source_state(&candidate.source_id)? else {
            continue;
        };
        let fingerprint =
            materialized_fingerprint(config, source, &state_row, &candidate, ffprobe_ready);
        let identity_key = candidate.source_key.clone();
        slots
            .entry(SlotKey::Source(candidate.source_id.clone()))
            .or_default()
            .push(WorkItem {
                candidate,
                pending_id: None,
                payload: None,
                identity_key,
                candidate_fingerprint: Some(fingerprint),
                class: WorkItemClass::Materialized,
            });
    }

    let pending_rows = state.task_store.all_pending()?;
    for row in &pending_rows {
        if row.payload_version != PENDING_PAYLOAD_VERSION {
            continue;
        }
        let Ok(payload) = serde_json::from_str::<PendingPayload>(&row.payload) else {
            continue;
        };
        if !pending_matches_scope(config, scope, row, &payload) {
            continue;
        }
        let Some(source) =
            config.playlist.sources.iter().find(|source| {
                source.id == row.source_id && source.enabled && source.mode == "sync"
            })
        else {
            continue;
        };
        let slot = SlotKey::Source(row.source_id.clone());
        slots.entry(slot.clone()).or_default();
        if !include_not_due && row.next_due > now {
            continue;
        }
        if let Some(item) =
            worker::work_item_from_payload(config, source, row, payload, ffprobe_ready)?
        {
            slots.entry(slot).or_default().push(item);
        }
    }

    if let RunScope::SourceKey { source_id, key } = scope {
        let configured = materialized_exists_in_scope(config, scope)
            || pending_exists_in_scope(config, &pending_rows, scope);
        if !configured {
            if let Some((_, candidate, payload)) =
                orphan_result_for_scope(config, &state.quality_store, scope)
            {
                if measure_only || candidate.rules.enabled {
                    let slot = SlotKey::Source(source_id.clone());
                    slots.entry(slot).or_default().push(WorkItem {
                        candidate,
                        pending_id: None,
                        payload: Some(payload),
                        identity_key: key.trim().to_string(),
                        candidate_fingerprint: None,
                        class: WorkItemClass::OrphanResult,
                    });
                }
            }
        }
    }

    Ok(slots.into_iter().collect())
}

/// `HH:MM` 字符串转当天分钟数。升序去重。
pub(crate) fn daily_minutes(times: &[String]) -> Vec<u32> {
    let mut minutes: Vec<u32> = times
        .iter()
        .filter_map(|value| {
            crate::subscription::parse_hhmm(value).map(|(hour, minute)| hour * 60 + minute)
        })
        .collect();
    minutes.sort_unstable();
    minutes.dedup();
    minutes
}

/// 下一次计划运行时间。关闭或配置非法时返回 `None`。
pub fn next_run_at(config: &Config, last_run: i64, now: i64) -> Option<i64> {
    if !config.quality.enabled {
        return None;
    }
    match config.quality.schedule.as_str() {
        "cron" => crate::cron::cron_preview(
            &config.quality.cron,
            now,
            config.server.timezone_offset_hours as i64,
            1,
        )
        .ok()
        .and_then(|times| times.first().copied()),
        "daily" => {
            let minutes = daily_minutes(&config.quality.daily_times);
            if minutes.is_empty() {
                return None;
            }
            let base = if last_run > 0 { last_run } else { now };
            let next = crate::subscription::next_daily_after(
                base.max(0) as u64,
                config.server.timezone_offset_hours,
                &minutes,
            );
            Some(next as i64)
        }
        "interval" => {
            if last_run <= 0 {
                return Some(now.saturating_add(60));
            }
            Some(
                last_run.saturating_add(
                    i64::try_from(config.quality.interval_hours)
                        .unwrap_or(i64::MAX / 3_600)
                        .saturating_mul(3_600),
                ),
            )
        }
        _ => None,
    }
}

/// 周期任务是否到期。`last_run` 为上次完成时间。
fn schedule_due(config: &Config, last_run: i64, now: i64) -> bool {
    match config.quality.schedule.as_str() {
        "cron" => crate::cron::cron_due(
            &config.quality.cron,
            now,
            config.server.timezone_offset_hours as i64,
            last_run,
        ),
        "daily" | "interval" => next_run_at(config, last_run, now).is_some_and(|next| now >= next),
        _ => false,
    }
}

/// 队列路径的周期检测是否到期。质量关闭或回滚时由旧引擎处理。
pub fn check_periodic_due(state: &Arc<AppState>, now: i64) -> bool {
    let config = state.snapshot();
    if !config.quality.enabled || !config.quality.queue_enabled {
        return false;
    }
    if next_run_at(&config, 0, now).is_none() {
        return false;
    }
    let last_run = state
        .quality_store
        .meta_get("last_run_at")
        .ok()
        .flatten()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(0);
    if last_run <= 0 {
        return true;
    }
    schedule_due(&config, last_run, now)
}

/// 将周期全量检测注册为 All 父运行。已有活动周期父运行时跳过。
pub fn enqueue_periodic_all(state: &Arc<AppState>, now: i64) -> Option<String> {
    let config = state.snapshot();
    if !config.quality.enabled || !config.quality.queue_enabled {
        return None;
    }
    if !check_periodic_due(state, now) {
        return None;
    }
    if state.quality_queue.parent_runs(now).iter().any(|snapshot| {
        snapshot.kind == ParentKind::Periodic
            && matches!(
                snapshot.state,
                ParentState::Queued | ParentState::Active | ParentState::Paused
            )
    }) {
        return None;
    }
    let mut slots = BTreeMap::new();
    for source in &config.playlist.sources {
        if source.enabled && source.mode == "sync" {
            slots.insert(SlotKey::Source(source.id.clone()), ());
        }
    }
    for group in &config.groups {
        if group.access == "archived" {
            continue;
        }
        for channel in &group.channels {
            if channel.source_id.is_empty() {
                slots.insert(
                    SlotKey::ManualChannel {
                        gid: group.id.clone(),
                        cid: channel.id.clone(),
                    },
                    (),
                );
            }
        }
    }
    if slots.is_empty() {
        return None;
    }
    let child_slots: Vec<SlotKey> = slots.into_keys().collect();
    let run_id = format!("q-{}", uuid::Uuid::new_v4());
    let parent = ParentRun {
        run_id: run_id.clone(),
        trigger: RunTrigger::Schedule,
        scope: RunScope::All,
        kind: ParentKind::Periodic,
        state: ParentState::Queued,
        cancel: CancelFlag::new(),
        created_at: now,
        started_at: None,
        finished_at: None,
        children: BTreeMap::new(),
        stats: super::queue::TaskStats::default(),
        bypass_cache: false,
        include_not_due: false,
        measure_only: false,
    };
    let _ = state
        .quality_queue
        .register_parent(parent, child_slots, now);
    Some(run_id)
}

/// 启动回填结果。用于启动日志。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupReport {
    pub created_states: usize,
    pub removed_pending: usize,
    pub removed_ledger: usize,
    pub unsupported_sources: usize,
}

/// 到期扫描结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanReport {
    pub retry_sources: usize,
    pub synthetic_parent: bool,
    pub skipped_busy: usize,
}

/// 每日治理结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MaintenanceReport {
    pub pruned_ledger: usize,
    pub removed_pending: usize,
    pub cleaned_sources: usize,
}

/// 账本裁剪批大小。
pub(crate) const LEDGER_PRUNE_BATCH: usize = 500;
/// `quality_meta` 键：最近一次每日治理时间。
const MAINTENANCE_META_KEY: &str = "maintenance_at";

fn key_hash(value: &str) -> String {
    identity::sha256_hex(value.as_bytes())
}

/// 启动回填：补齐源状态，清理源不存在或身份不匹配的 pending 与账本。
///
/// `ffprobe_ready` 仅为对齐启动接口保留；回填不探测，也不计算候选指纹。
pub fn startup_backfill(
    config: &Config,
    task_store: &TaskStore,
    now: i64,
    ffprobe_ready: bool,
) -> anyhow::Result<StartupReport> {
    let _ = ffprobe_ready;
    let sources_by_id: HashMap<&str, &PlaylistSource> = config
        .playlist
        .sources
        .iter()
        .map(|source| (source.id.as_str(), source))
        .collect();
    task_store.with_tx(|tx| {
        let mut report = StartupReport::default();
        let mut states: HashMap<String, SourceState> = HashMap::new();
        for source in &config.playlist.sources {
            let state = match TaskStore::source_state_tx(tx, &source.id)? {
                Some(state) => state,
                None => {
                    let state = SourceState {
                        source_id: source.id.clone(),
                        incarnation: uuid::Uuid::new_v4().to_string(),
                        generation: 1,
                        plan_hash: identity::plan_hash(config, source),
                        resync_due: 0,
                        recovery_attempts: 0,
                        recovery_next_due: 0,
                        updated_at: now,
                    };
                    put_fresh_state_tx(tx, &state)?;
                    report.created_states += 1;
                    state
                }
            };
            states.insert(source.id.clone(), state);
        }

        let mut unsupported_sources: HashSet<String> = HashSet::new();
        for row in TaskStore::all_pending_tx(tx, None)? {
            let invalid = match sources_by_id.get(row.source_id.as_str()) {
                None => true,
                Some(source) => !source.enabled || source.mode != "sync",
            };
            if invalid {
                TaskStore::delete_pending_tx(tx, row.id)?;
                report.removed_pending += 1;
                continue;
            }
            let Some(state) = states.get(&row.source_id) else {
                TaskStore::delete_pending_tx(tx, row.id)?;
                report.removed_pending += 1;
                continue;
            };
            if row.incarnation != state.incarnation {
                TaskStore::delete_pending_tx(tx, row.id)?;
                report.removed_pending += 1;
                continue;
            }
            if row.payload_version != PENDING_PAYLOAD_VERSION {
                TaskStore::delete_pending_tx(tx, row.id)?;
                report.removed_pending += 1;
                tx.execute(
                    "UPDATE quality_source_state SET resync_due = ?1, updated_at = ?2 \
                     WHERE source_id = ?3",
                    rusqlite::params![now, now, row.source_id],
                )?;
                unsupported_sources.insert(row.source_id);
            }
        }
        report.unsupported_sources = unsupported_sources.len();

        let ledger_sources: Vec<String> = {
            let mut stmt =
                tx.prepare("SELECT DISTINCT source_id FROM quality_ledger ORDER BY source_id")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row?);
            }
            ids
        };
        let batch = i64::try_from(LEDGER_PRUNE_BATCH).unwrap_or(i64::MAX);
        for source_id in ledger_sources {
            match states.get(&source_id) {
                None => loop {
                    let deleted = tx.execute(
                        "DELETE FROM quality_ledger WHERE rowid IN ( \
                         SELECT rowid FROM quality_ledger WHERE source_id = ?1 LIMIT ?2)",
                        rusqlite::params![source_id, batch],
                    )?;
                    report.removed_ledger += deleted;
                    if deleted < LEDGER_PRUNE_BATCH {
                        break;
                    }
                },
                Some(state) => loop {
                    let deleted = tx.execute(
                        "DELETE FROM quality_ledger WHERE rowid IN ( \
                         SELECT rowid FROM quality_ledger \
                         WHERE source_id = ?1 AND incarnation != ?2 LIMIT ?3)",
                        rusqlite::params![source_id, state.incarnation, batch],
                    )?;
                    report.removed_ledger += deleted;
                    if deleted < LEDGER_PRUNE_BATCH {
                        break;
                    }
                },
            }
        }
        Ok(report)
    })
}

fn pending_row_slot(row: &PendingRow) -> Option<SlotKey> {
    if !row.source_id.is_empty() {
        return Some(SlotKey::Source(row.source_id.clone()));
    }
    if !row.existing_gid.is_empty() && !row.existing_cid.is_empty() {
        return Some(SlotKey::ManualChannel {
            gid: row.existing_gid.clone(),
            cid: row.existing_cid.clone(),
        });
    }
    None
}

/// 扫描到期的 pending 行并按 guard 范围入队重试任务。
///
/// 不拿 `sync_lock`，不抓取源正文。槽忙的源留待下一轮。
pub fn scan_due_pending(state: &Arc<AppState>, now: i64) -> anyhow::Result<ScanReport> {
    let due_rows = state.task_store.due_pending(now)?;
    if due_rows.is_empty() {
        return Ok(ScanReport::default());
    }
    let config = state.snapshot();
    let mut report = ScanReport::default();
    let mut skipped_slots: HashSet<SlotKey> = HashSet::new();
    let mut source_scope: BTreeSet<String> = BTreeSet::new();
    let mut all_scope: BTreeSet<String> = BTreeSet::new();
    let mut lease_expired = 0usize;
    let oldest_age = due_rows
        .iter()
        .map(|row| now.saturating_sub(row.updated_at).max(0))
        .max()
        .unwrap_or(0);
    for row in &due_rows {
        if row.state == PendingState::AwaitingProbe {
            lease_expired += 1;
        }
        let Some(slot) = pending_row_slot(row) else {
            continue;
        };
        if state.quality_queue.slot_busy(&slot) {
            skipped_slots.insert(slot);
            continue;
        }
        if row.source_id.is_empty() {
            continue;
        }
        match row.guard_scope {
            GuardScope::Source => {
                source_scope.insert(row.source_id.clone());
            }
            GuardScope::All => {
                all_scope.insert(row.source_id.clone());
            }
        }
    }
    report.skipped_busy = skipped_slots.len();

    for source_id in &source_scope {
        let Some(state_row) = state.task_store.source_state(source_id)? else {
            continue;
        };
        let source_valid = config
            .playlist
            .sources
            .iter()
            .any(|source| &source.id == source_id && source.enabled && source.mode == "sync");
        if !source_valid {
            continue;
        }
        if state.task_store.pending_for_source(source_id)?.is_empty() {
            continue;
        }
        let task = Task::admission_retry(
            SlotKey::Source(source_id.clone()),
            source_id,
            &state_row.incarnation,
            state_row.generation,
            now,
        );
        state.quality_queue.enqueue(task, now);
        report.retry_sources += 1;
    }

    if !all_scope.is_empty() {
        let has_synthetic = state.quality_queue.parent_runs(now).iter().any(|parent| {
            parent.kind == ParentKind::SyntheticRetryAll
                && matches!(
                    parent.state,
                    ParentState::Queued | ParentState::Active | ParentState::Paused
                )
        });
        if !has_synthetic {
            let mut child_slots = Vec::new();
            for source_id in &all_scope {
                let source_valid = config.playlist.sources.iter().any(|source| {
                    &source.id == source_id && source.enabled && source.mode == "sync"
                });
                if !source_valid {
                    continue;
                }
                if state.task_store.source_state(source_id)?.is_none() {
                    continue;
                }
                if state.task_store.pending_for_source(source_id)?.is_empty() {
                    continue;
                }
                child_slots.push(SlotKey::Source(source_id.clone()));
            }
            if !child_slots.is_empty() {
                let run_id = format!("q-{}", uuid::Uuid::new_v4());
                let parent = ParentRun {
                    run_id,
                    trigger: RunTrigger::Schedule,
                    scope: RunScope::All,
                    kind: ParentKind::SyntheticRetryAll,
                    state: ParentState::Queued,
                    cancel: CancelFlag::new(),
                    created_at: now,
                    started_at: None,
                    finished_at: None,
                    children: BTreeMap::new(),
                    stats: TaskStats::default(),
                    bypass_cache: false,
                    include_not_due: false,
                    measure_only: !config.quality.enabled,
                };
                let _ = state
                    .quality_queue
                    .register_parent(parent, child_slots, now);
                report.synthetic_parent = true;
            }
        }
    }

    state.quality_queue.notify().notify_one();
    if report.retry_sources > 0 || report.synthetic_parent || report.skipped_busy > 0 {
        let snapshot = state.quality_queue.snapshot(now);
        tracing::debug!(
            due_rows = due_rows.len(),
            oldest_age_secs = oldest_age,
            lease_expired,
            retry_sources = report.retry_sources,
            synthetic_parent = report.synthetic_parent,
            skipped_busy = report.skipped_busy,
            queue_len = snapshot.queued,
            running_slots = snapshot.running,
            "扫描到期 pending 完成"
        );
    }
    Ok(report)
}

fn pending_row_exempt(config: &Config, source: &PlaylistSource, row: &PendingRow) -> bool {
    if row.payload_version != PENDING_PAYLOAD_VERSION {
        return false;
    }
    let Ok(payload) = serde_json::from_str::<PendingPayload>(&row.payload) else {
        return false;
    };
    crate::quality::hooks::pending_is_exempt(config, source, row, &payload)
}

fn cleanup_recovery_source(state: &AppState, source_id: &str, now: i64) {
    let result = state.task_store.with_tx(|tx| {
        TaskStore::clear_source_pending_tx(tx, source_id)?;
        TaskStore::clear_source_ledger_tx(tx, source_id)?;
        TaskStore::clear_source_recovery_tx(tx, source_id, now)?;
        Ok(())
    });
    if let Err(error) = result {
        tracing::warn!(
            source_key = %key_hash(source_id),
            %error,
            "清理恢复源失败"
        );
    }
    state.sources.normalize_startup_phase(source_id, false, now);
}

/// 启动恢复流程。分类待决源，必要时触发重新同步并按退避重试。
///
/// 在调度器与 worker 启动后作为后台任务运行。没有 pending 的源不会抓取。
pub async fn startup_recover(state: Arc<AppState>) {
    let pending_sources = match state.task_store.pending_sources() {
        Ok(sources) => sources,
        Err(error) => {
            tracing::warn!(%error, "读取待恢复源失败");
            return;
        }
    };
    if pending_sources.is_empty() {
        return;
    }
    let now = crate::schedule::now_epoch();
    let config = state.snapshot();
    let ffprobe_ready = if config.quality.ffprobe {
        state.ffprobe_ready().await
    } else {
        false
    };
    let mut recovery_queue: Vec<String> = Vec::new();
    for source_id in pending_sources {
        let config = state.snapshot();
        let source = config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == source_id);
        let invalid = !source.is_some_and(|source| source.enabled && source.mode == "sync");
        if invalid {
            cleanup_recovery_source(&state, &source_id, now);
            continue;
        }
        let Some(source) = source else {
            continue;
        };
        let rows = match state.task_store.pending_for_source(&source_id) {
            Ok(rows) if !rows.is_empty() => rows,
            Ok(_) => continue,
            Err(error) => {
                tracing::warn!(
                    source_key = %key_hash(&source_id),
                    %error,
                    "读取恢复源 pending 失败"
                );
                continue;
            }
        };
        let all_exempt = rows
            .iter()
            .all(|row| pending_row_exempt(&config, source, row));
        if !config.quality.enabled || all_exempt {
            match state
                .startup_flush_pending_source(&source_id, now, ffprobe_ready)
                .await
            {
                Ok(flushed) => {
                    if let Err(error) = state.task_store.clear_recovery(&source_id, now) {
                        tracing::warn!(
                            source_key = %key_hash(&source_id),
                            %error,
                            "清除恢复标记失败"
                        );
                    }
                    state
                        .sources
                        .normalize_startup_phase(&source_id, false, now);
                    tracing::info!(
                        source_key = %key_hash(&source_id),
                        flushed,
                        "启动恢复无探测 flush 完成"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        source_key = %key_hash(&source_id),
                        %error,
                        "启动恢复 flush 失败，改为重新同步"
                    );
                    let _ = state.task_store.set_resync_due(&source_id, now, now);
                    recovery_queue.push(source_id);
                }
            }
            continue;
        }
        let missing_state = match state.task_store.source_state(&source_id) {
            Ok(state_row) => state_row.is_none(),
            Err(error) => {
                tracing::warn!(
                    source_key = %key_hash(&source_id),
                    %error,
                    "读取恢复源状态失败"
                );
                true
            }
        };
        if missing_state {
            let fresh = SourceState {
                source_id: source_id.clone(),
                incarnation: uuid::Uuid::new_v4().to_string(),
                generation: 1,
                plan_hash: identity::plan_hash(&config, source),
                resync_due: 0,
                recovery_attempts: 0,
                recovery_next_due: 0,
                updated_at: now,
            };
            if let Err(error) = state
                .task_store
                .with_tx(|tx| put_fresh_state_tx(tx, &fresh))
            {
                tracing::warn!(
                    source_key = %key_hash(&source_id),
                    %error,
                    "补齐恢复源状态失败"
                );
                continue;
            }
        }
        if let Err(error) = state.task_store.set_resync_due(&source_id, now, now) {
            tracing::warn!(
                source_key = %key_hash(&source_id),
                %error,
                "标记源重新同步失败"
            );
            continue;
        }
        recovery_queue.push(source_id);
    }

    while !recovery_queue.is_empty() {
        let mut remaining = Vec::new();
        for source_id in recovery_queue {
            let config = state.snapshot();
            let valid_source =
                config.playlist.sources.iter().any(|source| {
                    source.id == source_id && source.enabled && source.mode == "sync"
                });
            if !valid_source {
                cleanup_recovery_source(&state, &source_id, crate::schedule::now_epoch());
                continue;
            }
            let pending = match state.task_store.pending_for_source(&source_id) {
                Ok(rows) => rows,
                Err(error) => {
                    tracing::warn!(
                        source_key = %key_hash(&source_id),
                        %error,
                        "读取恢复源 pending 失败"
                    );
                    remaining.push(source_id);
                    continue;
                }
            };
            if pending.is_empty() {
                continue;
            }
            let now = crate::schedule::now_epoch();
            let state_row = match state.task_store.source_state(&source_id) {
                Ok(row) => row,
                Err(error) => {
                    tracing::warn!(
                        source_key = %key_hash(&source_id),
                        %error,
                        "读取恢复源状态失败"
                    );
                    remaining.push(source_id);
                    continue;
                }
            };
            if let Some(row) = &state_row {
                if row.recovery_next_due != 0 && row.recovery_next_due > now {
                    tracing::debug!(
                        source_key = %key_hash(&source_id),
                        attempt = row.recovery_attempts,
                        next_due = row.recovery_next_due,
                        "恢复同步等待退避到期"
                    );
                    remaining.push(source_id);
                    continue;
                }
            }
            let result = crate::subscription::sync_source(&state, &source_id, false).await;
            let after = crate::schedule::now_epoch();
            match result {
                Ok(report) if !report.blocked => {
                    if let Err(error) = state.task_store.clear_recovery(&source_id, after) {
                        tracing::warn!(
                            source_key = %key_hash(&source_id),
                            %error,
                            "清除恢复标记失败"
                        );
                    }
                    tracing::info!(
                        source_key = %key_hash(&source_id),
                        "启动恢复同步成功"
                    );
                }
                Ok(_) => {
                    let attempts = state
                        .task_store
                        .record_recovery_failure(&source_id, after)
                        .unwrap_or(0);
                    tracing::warn!(
                        source_key = %key_hash(&source_id),
                        attempt = attempts,
                        "启动恢复同步被空清单拦截"
                    );
                    remaining.push(source_id);
                }
                Err(error) => {
                    let attempts = match state.task_store.record_recovery_failure(&source_id, after)
                    {
                        Ok(attempts) => attempts,
                        Err(record_error) => {
                            tracing::warn!(
                                source_key = %key_hash(&source_id),
                                %record_error,
                                "记录恢复失败退避失败"
                            );
                            0
                        }
                    };
                    tracing::warn!(
                        source_key = %key_hash(&source_id),
                        attempt = attempts,
                        %error,
                        "启动恢复同步失败"
                    );
                    remaining.push(source_id);
                }
            }
        }
        recovery_queue = remaining;
        if recovery_queue.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(PENDING_SCAN_INTERVAL_SECS)).await;
    }
}

/// 循环裁剪账本直到剩余不足一批。
pub(crate) fn prune_ledger_batches(
    task_store: &TaskStore,
    cutoff: i64,
    batch: usize,
) -> anyhow::Result<usize> {
    let batch = batch.max(1);
    let mut total = 0usize;
    loop {
        let deleted = task_store.ledger_prune_batch(cutoff, batch)?;
        total = total.saturating_add(deleted);
        if deleted < batch {
            break;
        }
    }
    Ok(total)
}

/// 每日治理：按保留期裁剪账本，清理无效源 pending 与恢复标记。
pub(crate) fn run_daily_maintenance(
    state: &Arc<AppState>,
    now: i64,
) -> anyhow::Result<MaintenanceReport> {
    let config = state.snapshot();
    let mut report = MaintenanceReport::default();
    let days = config.quality.result_retention_days;
    if days > 0 {
        let seconds = i64::try_from(days.saturating_mul(86_400)).unwrap_or(i64::MAX);
        let cutoff = now.saturating_sub(seconds);
        report.pruned_ledger = prune_ledger_batches(&state.task_store, cutoff, LEDGER_PRUNE_BATCH)?;
    }
    let invalid: Vec<String> = state
        .task_store
        .pending_sources()?
        .into_iter()
        .filter(|source_id| {
            config
                .playlist
                .sources
                .iter()
                .find(|source| &source.id == source_id)
                .is_none_or(|source| !source.enabled || source.mode != "sync")
        })
        .collect();
    for source_id in invalid {
        let removed = state.task_store.with_tx(|tx| {
            let removed = TaskStore::all_pending_tx(tx, Some(&source_id))?.len();
            TaskStore::clear_source_pending_tx(tx, &source_id)?;
            TaskStore::clear_source_ledger_tx(tx, &source_id)?;
            TaskStore::clear_source_recovery_tx(tx, &source_id, now)?;
            Ok(removed)
        })?;
        report.removed_pending += removed;
        report.cleaned_sources += 1;
        state
            .sources
            .normalize_startup_phase(&source_id, false, now);
    }
    tracing::info!(
        pruned_ledger = report.pruned_ledger,
        cleaned_sources = report.cleaned_sources,
        removed_pending = report.removed_pending,
        "质量任务每日维护完成"
    );
    Ok(report)
}

fn maybe_run_daily_maintenance(state: &Arc<AppState>, now: i64) {
    let last = state
        .quality_store
        .meta_get(MAINTENANCE_META_KEY)
        .ok()
        .flatten()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    if last > 0 && now.saturating_sub(last) < 86_400 {
        return;
    }
    if let Err(error) = run_daily_maintenance(state, now) {
        tracing::warn!(%error, "质量任务每日维护失败");
    }
    let _ = state
        .quality_store
        .meta_set(MAINTENANCE_META_KEY, &now.to_string());
}

/// 清理过期结果。
pub fn cleanup_quality_results(state: &AppState) -> anyhow::Result<usize> {
    let config = state.snapshot();
    state.quality_store.cleanup(
        config.quality.result_retention_days,
        crate::schedule::now_epoch(),
    )
}

/// 发起一次手动校验。全局关闭时只测量。
pub async fn run_now(
    state: Arc<AppState>,
    scope: RunScope,
    _mode: RunMode,
) -> Result<(String, usize), RunError> {
    let config = (*state.snapshot()).clone();
    if !scope_exists(&config, &state.task_store, &scope) {
        return Err(RunError::InvalidScope);
    }
    let run_id = format!("q-{}", uuid::Uuid::new_v4());
    let measure_only = measure_only_for(&config);
    if !state
        .quality
        .try_start_run(&run_id, "manual", 0, measure_only)
    {
        return Err(RunError::Busy);
    }
    let state_for_task = state.clone();
    let run_id_for_task = run_id.clone();
    let scope_for_task = scope.clone();
    tokio::spawn(async move {
        let spec = super::engine::RunSpec {
            run_id: run_id_for_task.clone(),
            trigger: super::engine::RunTrigger::Manual,
            scope: scope_for_task,
            measure_only,
        };
        if let Err(error) = super::engine::run(&state_for_task, spec).await {
            tracing::warn!(run_id = %run_id_for_task, %error, "质量校验失败");
            state_for_task.quality.update_run(|run| {
                run.error = Some(format!("{error:#}"));
                run.phase = "failed".into();
                run.finished = true;
            });
        }
    });
    Ok((run_id, 0))
}

/// 队列路径单轮检查：启动 worker 池，质量开启时扫描待决行、每日治理并触发周期入队。
fn queue_loop_tick(state: &Arc<AppState>, config: &Config, now: i64) {
    state.quality_queue.prune_terminal_runs(now);
    super::worker::spawn_quality_workers(state.clone());
    if config.quality.enabled {
        match scan_due_pending(state, now) {
            Ok(report) => {
                if report.retry_sources > 0 || report.synthetic_parent || report.skipped_busy > 0 {
                    tracing::debug!(
                        retry_sources = report.retry_sources,
                        synthetic_parent = report.synthetic_parent,
                        skipped_busy = report.skipped_busy,
                        "队列扫描已处理到期 pending"
                    );
                }
            }
            Err(error) => tracing::warn!(%error, "扫描到期待决行失败"),
        }
        maybe_run_daily_maintenance(state, now);
        if check_periodic_due(state, now) {
            let _ = enqueue_periodic_all(state, now);
        }
    }
}

/// 周期调度。队列路径立即启动并每 30 秒扫描；旧引擎路径等待 60 秒后每 30 秒检查。
pub fn spawn(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut startup_due_at = crate::schedule::now_epoch();
        let mut legacy_waited = false;
        let mut last_cleanup = 0i64;
        loop {
            let config = (*state.snapshot()).clone();
            let now = crate::schedule::now_epoch();
            if config.quality.queue_enabled {
                if last_cleanup == 0 || now.saturating_sub(last_cleanup) >= 86_400 {
                    if let Err(error) = cleanup_quality_results(&state) {
                        tracing::warn!(%error, "清理质量结果失败");
                    }
                    last_cleanup = now;
                }
                queue_loop_tick(&state, &config, now);
                tokio::time::sleep(Duration::from_secs(PENDING_SCAN_INTERVAL_SECS)).await;
                continue;
            }
            if !legacy_waited {
                tokio::time::sleep(Duration::from_secs(60)).await;
                startup_due_at = crate::schedule::now_epoch();
                legacy_waited = true;
                continue;
            }
            if last_cleanup == 0 || now.saturating_sub(last_cleanup) >= 86_400 {
                if let Err(error) = cleanup_quality_results(&state) {
                    tracing::warn!(%error, "清理质量结果失败");
                }
                last_cleanup = now;
            }
            if !config.quality.enabled || next_run_at(&config, 0, now).is_none() {
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
            let last_run = state
                .quality_store
                .meta_get("last_run_at")
                .ok()
                .flatten()
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(0);
            let due = if last_run <= 0 {
                now >= startup_due_at
            } else {
                schedule_due(&config, last_run, now)
            };
            if !due || state.quality.run_status().is_some_and(|run| !run.finished) {
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
            let run_id = format!("q-{}", uuid::Uuid::new_v4());
            if !state.quality.try_start_run(&run_id, "schedule", 0, false) {
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
            let spec = super::engine::RunSpec {
                run_id: run_id.clone(),
                trigger: super::engine::RunTrigger::Schedule,
                scope: RunScope::All,
                measure_only: false,
            };
            if let Err(error) = super::engine::run(&state, spec).await {
                tracing::warn!(%error, "周期质量校验失败");
                state.quality.update_run(|run| {
                    run.error = Some(format!("{error:#}"));
                    run.phase = "failed".into();
                    run.finished = true;
                });
            }
            let finished = crate::schedule::now_epoch();
            let _ = state
                .quality_store
                .meta_set("last_run_at", &finished.to_string());
            if let Some(next) = next_run_at(&(*state.snapshot()).clone(), finished, finished) {
                let _ = state
                    .quality_store
                    .meta_set("next_run_at", &next.to_string());
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap},
        path::PathBuf,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        },
        time::Duration,
    };

    use rusqlite::Transaction;

    use super::*;
    use crate::{
        config::model::{Channel, Group, PlaylistSource, QualityOverride},
        quality::{
            admission::{rule_hash, url_hash_hex, ProbeSignature},
            gate::CandidateOutcome,
            identity::{self, PendingKind, PENDING_PAYLOAD_VERSION},
            queue::{EnqueueOutcome, ParentKind, ParentState, SlotKey, TaskKind, TaskTrigger},
            rules::{effective_rules, Measurement, Reason, Verdict},
            store::QualityResult,
            task_store::{
                GuardScope, LedgerRow, LedgerStatus, NewPending, PendingPayload, PendingRow,
                PendingState, SourceState, StoredMeasurement, TaskStore,
            },
            worker::{ProbeRequest, Prober, WorkItemClass},
        },
        subscription::{PlannedChannel, PlannedGroup},
    };

    struct Fixture {
        state: Arc<AppState>,
        dir: PathBuf,
        now: i64,
    }

    impl Fixture {
        fn new(config: Config) -> Self {
            let dir = std::env::temp_dir().join(format!("tvb-schedule-{}", uuid::Uuid::new_v4()));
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
            let now = crate::schedule::now_epoch();
            Self { state, dir, now }
        }

        fn tx<T>(
            &self,
            run: impl FnOnce(&Transaction<'_>) -> anyhow::Result<T>,
        ) -> anyhow::Result<T> {
            let mut conn = self
                .state
                .conn
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let tx = conn.transaction()?;
            let value = run(&tx)?;
            tx.commit()?;
            Ok(value)
        }

        fn seed_source_state(
            &self,
            source_id: &str,
            incarnation: &str,
            generation: u64,
        ) -> SourceState {
            let config = self.state.snapshot();
            let source = config
                .playlist
                .sources
                .iter()
                .find(|source| source.id == source_id)
                .expect("测试源存在");
            let row = SourceState {
                source_id: source_id.to_string(),
                incarnation: incarnation.to_string(),
                generation,
                plan_hash: identity::plan_hash(&config, source),
                resync_due: 0,
                recovery_attempts: 0,
                recovery_next_due: 0,
                updated_at: self.now,
            };
            let clone = row.clone();
            self.tx(|tx| TaskStore::put_source_state_tx(tx, &clone))
                .expect("写入源状态");
            row
        }

        fn seed_pending(&self, source_id: &str, rows: &[NewPending]) -> Vec<PendingRow> {
            let source_id = source_id.to_string();
            self.tx(|tx| TaskStore::replace_source_pending_tx(tx, &source_id, rows))
                .expect("写入 pending");
            self.state
                .task_store
                .pending_for_source(source_id.as_str())
                .expect("查询 pending")
        }

        fn put_result(&self, result: &QualityResult) {
            let result = result.clone();
            self.tx(|tx| self.state.quality_store.upsert_many_tx(tx, &[result]))
                .expect("写入结果");
        }

        fn meta(&self, key: &str) -> Option<String> {
            self.state.quality_store.meta_get(key).expect("查询元数据")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn quality_config() -> Config {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.queue_enabled = true;
        config.quality.schedule = "interval".into();
        config.quality.interval_hours = 6;
        config.quality.probe_mode = "reachability".into();
        config
    }

    fn sync_source(id: &str, enabled: bool) -> PlaylistSource {
        PlaylistSource {
            id: id.into(),
            enabled,
            mode: "sync".into(),
            ..PlaylistSource::default()
        }
    }

    fn channel(id: &str, source_id: &str, source_key: &str, url: &str) -> Channel {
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

    fn upstream_channel(
        id: &str,
        source_id: &str,
        source_key: &str,
        upstream_group: &str,
    ) -> Channel {
        let mut channel = channel(id, source_id, source_key, &format!("http://up/{id}.m3u8"));
        channel.extra.insert(
            "group_title".into(),
            serde_json::Value::String(upstream_group.into()),
        );
        channel
    }

    fn planned_payload(key: &str, url: &str, source_group: &str, merge_id: &str) -> PendingPayload {
        PendingPayload {
            channel: PlannedChannel {
                key: key.into(),
                id_base: format!("id-{key}"),
                name: format!("频道{key}"),
                source_name: format!("频道{key}"),
                rule_key: format!("id:{key}"),
                output_hidden: false,
                match_rule: String::new(),
                url: url.into(),
                source_group: source_group.into(),
                target: format!("group:{source_group}"),
                tvg_id: None,
                tvg_name: None,
                tvg_logo: None,
                headers: Vec::new(),
                dash: false,
            },
            group: PlannedGroup {
                original: source_group.into(),
                target: format!("group:{source_group}"),
                name: source_group.into(),
                merge_id: merge_id.into(),
                count: 1,
                quality: None,
            },
        }
    }

    fn new_pending(
        state: &SourceState,
        key: &str,
        url: &str,
        source_group: &str,
        merge_id: &str,
        next_due: i64,
    ) -> NewPending {
        let payload = planned_payload(key, url, source_group, merge_id);
        NewPending {
            source_id: state.source_id.clone(),
            incarnation: state.incarnation.clone(),
            generation: state.generation,
            kind: PendingKind::New,
            existing_gid: String::new(),
            existing_cid: String::new(),
            existing_key: String::new(),
            existing_url_hash: String::new(),
            planned_key: key.into(),
            candidate_fingerprint: format!("pending-{key}"),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: serde_json::to_string(&payload).expect("序列化载荷"),
            plan_hash: state.plan_hash.clone(),
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due,
        }
    }

    #[test]
    fn cron_is_due_after_previous_boundary() {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.schedule = "cron".into();
        config.quality.cron = "0 * * * *".into();
        let now = 1_700_000_000;
        let offset = config.server.timezone_offset_hours as i64;
        let prev = crate::cron::cron_prev(&config.quality.cron, now, offset).expect("上次触发");
        assert!(
            schedule_due(&config, prev.saturating_sub(1), now),
            "上次运行早于最近触发边界时应到期"
        );
        assert!(
            !schedule_due(&config, prev, now),
            "本小时已经运行过时不应重复触发"
        );
    }

    #[test]
    fn required_probe_mode_promotes_for_speed_and_resolution_rules() {
        let mut config = Config::default();
        let mut rules = EffectiveRules::default();
        assert_eq!(
            required_probe_mode(&config, &rules),
            ProbeMode::Reachability,
            "没有阈值时沿用配置档位"
        );
        rules.min_speed_mib = 1.0;
        assert_eq!(
            required_probe_mode(&config, &rules),
            ProbeMode::Speed,
            "速率规则至少测速"
        );
        rules.min_speed_mib = 0.0;
        rules.max_resolution_px = Some(1920 * 1080);
        assert_eq!(
            required_probe_mode(&config, &rules),
            ProbeMode::Playlist,
            "分辨率规则至少读清单"
        );
        config.quality.probe_mode = "playlist".into();
        rules.resolution_speed_map.insert(1280 * 720, 1.0);
        assert_eq!(
            required_probe_mode(&config, &rules),
            ProbeMode::Speed,
            "分辨率速率映射至少测速"
        );
    }

    #[test]
    fn fallback_speed_promotes_probe_mode() {
        let config = Config::default();
        let rules = EffectiveRules {
            fallback_speed_mib: 0.8,
            ..Default::default()
        };
        assert_eq!(
            required_probe_mode(&config, &rules),
            ProbeMode::Speed,
            "只设置兜底速率也必须测速"
        );
    }

    #[test]
    fn full_probe_mode_stays_full() {
        let mut config = Config::default();
        config.quality.probe_mode = "full".into();
        assert_eq!(probe_mode("full"), ProbeMode::Full);
        assert_eq!(
            required_probe_mode(&config, &EffectiveRules::default()),
            ProbeMode::Full,
            "配置 full 时沿用 full"
        );
        let rules = EffectiveRules {
            fallback_speed_mib: 0.8,
            ..Default::default()
        };
        assert_eq!(
            required_probe_mode(&config, &rules),
            ProbeMode::Full,
            "兜底速率不得降低 full 档"
        );
    }

    #[test]
    fn next_run_interval_and_cron() {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.schedule = "interval".into();
        config.quality.interval_hours = 6;
        assert_eq!(next_run_at(&config, 100, 200), Some(100 + 6 * 3600));

        config.quality.schedule = "cron".into();
        config.quality.cron = "0 * * * *".into();
        let next = next_run_at(&config, 0, 1_700_000_000).expect("next");
        assert!(next > 1_700_000_000);
    }

    #[test]
    fn daily_schedule_next_run_and_due() {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.schedule = "daily".into();
        config.quality.daily_times = vec!["18:00".into(), "03:30".into()];
        config.server.timezone_offset_hours = 0;

        let day = 1_699_920_000i64;
        let t0330 = day + 3 * 3600 + 30 * 60;
        let t1800 = day + 18 * 3600;

        assert_eq!(
            next_run_at(&config, 0, day),
            Some(t0330),
            "从未运行时应取当前之后最近的每天时间"
        );
        assert_eq!(
            next_run_at(&config, t0330, t0330),
            Some(t1800),
            "03:30 之后的下一次是当天 18:00"
        );
        assert_eq!(
            next_run_at(&config, t1800, t1800),
            Some(t0330 + 86_400),
            "18:00 之后的下一次是次日 03:30"
        );
        assert!(!schedule_due(&config, t0330, t0330 + 60), "未到下一时间点");
        assert!(schedule_due(&config, t0330, t1800), "到达 18:00 应到期");
        assert!(
            schedule_due(&config, t1800, t0330 + 86_400),
            "到达次日 03:30 应到期"
        );
    }

    #[test]
    fn disabled_config_means_measure_only() {
        let mut config = Config::default();
        config.quality.enabled = false;
        assert!(measure_only_for(&config));
        config.quality.enabled = true;
        assert!(!measure_only_for(&config));
    }

    #[test]
    fn run_limit_follows_budget_and_count_cap() {
        assert_eq!(run_limit(64, 8.0, 0), 8);
        assert_eq!(run_limit(64, 8.0, 3), 3);
        assert_eq!(run_limit(0, 8.0, 5), 5);
        assert_eq!(run_limit(64, 0.0, 0), usize::MAX);
    }

    #[test]
    fn run_limit_keeps_one_channel_for_small_budget() {
        // 预算小于单频道估算时仍要跑一个，否则功能静默失效。
        assert_eq!(run_limit(4, 8.0, 0), 1);
        assert_eq!(run_limit(1, 8.0, 3), 1);
    }

    #[test]
    fn scope_exists_checks_config_ids() {
        let mut config = Config::default();
        config.groups.push(Group {
            id: "g".into(),
            channels: vec![Channel {
                id: "c".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        config
            .playlist
            .sources
            .push(crate::config::model::PlaylistSource {
                id: "s".into(),
                ..Default::default()
            });
        let fixture = Fixture::new(config.clone());
        let pending = &fixture.state.task_store;
        assert!(scope_exists(&config, pending, &RunScope::All));
        assert!(scope_exists(
            &config,
            pending,
            &RunScope::Source("s".into())
        ));
        assert!(!scope_exists(
            &config,
            pending,
            &RunScope::Source("x".into())
        ));
        assert!(scope_exists(&config, pending, &RunScope::Group("g".into())));
        assert!(!scope_exists(
            &config,
            pending,
            &RunScope::Group("x".into())
        ));
        assert!(scope_exists(
            &config,
            pending,
            &RunScope::Channel("g".into(), "c".into())
        ));
        assert!(!scope_exists(
            &config,
            pending,
            &RunScope::Channel("g".into(), "x".into())
        ));
    }

    #[allow(clippy::too_many_arguments)]
    fn url_change_pending(
        state: &SourceState,
        existing_gid: &str,
        existing_cid: &str,
        existing_key: &str,
        existing_url: &str,
        planned_key: &str,
        new_url: &str,
        source_group: &str,
        merge_id: &str,
        next_due: i64,
    ) -> NewPending {
        let payload = planned_payload(planned_key, new_url, source_group, merge_id);
        NewPending {
            source_id: state.source_id.clone(),
            incarnation: state.incarnation.clone(),
            generation: state.generation,
            kind: PendingKind::UrlChange,
            existing_gid: existing_gid.into(),
            existing_cid: existing_cid.into(),
            existing_key: existing_key.into(),
            existing_url_hash: url_hash_hex(existing_url),
            planned_key: planned_key.into(),
            candidate_fingerprint: format!("pending-{planned_key}"),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: serde_json::to_string(&payload).expect("序列化载荷"),
            plan_hash: state.plan_hash.clone(),
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due,
        }
    }

    fn manual_channel(id: &str, url: &str) -> Channel {
        Channel {
            id: id.into(),
            name: id.into(),
            url: url.into(),
            ..Channel::default()
        }
    }

    #[tokio::test]
    async fn periodic_due_registers_all_parent_with_source_and_manual_children() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s2", true));
        config.groups.push(group(
            "g1",
            vec![channel("c1", "s1", "k1", "http://up/c1.m3u8")],
        ));
        config.groups.push(group(
            "g2",
            vec![channel("c2", "s2", "k2", "http://up/c2.m3u8")],
        ));
        config.groups.push(Group {
            id: "gm".into(),
            name: "手动组".into(),
            channels: vec![manual_channel("m1", "http://up/m1.m3u8")],
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        let now = fixture.now;
        assert!(check_periodic_due(state, now), "无 last_run_at 时周期到期");
        assert_eq!(fixture.meta("last_run_at"), None);
        let run_id = enqueue_periodic_all(state, now).expect("周期父运行");
        let snapshot = state
            .quality_queue
            .parent_snapshot(&run_id, now)
            .expect("父运行快照");
        assert_eq!(snapshot.kind, ParentKind::Periodic);
        assert_eq!(snapshot.trigger, super::super::engine::RunTrigger::Schedule);
        assert_eq!(snapshot.scope, RunScope::All);
        assert_eq!(snapshot.state, ParentState::Active);
        let children: Vec<SlotKey> = snapshot
            .children
            .iter()
            .map(|child| child.slot.clone())
            .collect();
        assert_eq!(
            children,
            vec![
                SlotKey::Source("s1".into()),
                SlotKey::Source("s2".into()),
                SlotKey::ManualChannel {
                    gid: "gm".into(),
                    cid: "m1".into(),
                },
            ]
        );
        assert_eq!(fixture.meta("last_run_at"), None, "入队时不写 last_run_at");
        assert_eq!(
            enqueue_periodic_all(state, now),
            None,
            "已有周期父运行时不重复入队"
        );

        state
            .quality_store
            .meta_set("last_run_at", &now.to_string())
            .expect("写 last_run_at");
        assert!(
            !check_periodic_due(state, now),
            "本轮已运行且间隔未到时不再触发"
        );
    }

    #[tokio::test]
    async fn queue_path_starts_workers_when_quality_disabled() {
        let mut config = quality_config();
        config.quality.enabled = false;
        let fixture = Fixture::new(config);
        let state = fixture.state.clone();
        let config = state.snapshot();
        assert!(!state
            .quality_workers_started
            .load(std::sync::atomic::Ordering::SeqCst));
        queue_loop_tick(&state, &config, fixture.now);
        assert!(
            state
                .quality_workers_started
                .load(std::sync::atomic::Ordering::SeqCst),
            "queue_enabled 时即使质量关闭也必须启动 worker 池"
        );
        assert!(
            state.quality_queue.parent_runs(fixture.now).is_empty(),
            "质量关闭时不得入队周期父运行"
        );
    }

    #[tokio::test]
    async fn enqueue_manual_run_positions_and_defaults() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s2", true));
        config.groups.push(group(
            "g1",
            vec![channel("c1", "s1", "k1", "http://up/c1.m3u8")],
        ));
        config.groups.push(group(
            "g2",
            vec![channel("c2", "s2", "k2", "http://up/c2.m3u8")],
        ));
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        let now = fixture.now;
        fixture.seed_source_state("s1", "inc1", 1);
        fixture.seed_source_state("s2", "inc2", 1);

        let first =
            enqueue_manual_run(state, RunScope::Source("s1".into()), true).expect("首次手动入队");
        assert_eq!(first.run_id, first.parent_run_id);
        assert_eq!(first.position, 0);
        assert_eq!(first.queued, 0);
        assert!(first.bypass_cache);
        assert!(!first.measure_only);
        let first_snapshot = state
            .quality_queue
            .parent_snapshot(&first.run_id, now)
            .expect("首个父运行");
        assert_eq!(first_snapshot.state, ParentState::Active);
        assert_eq!(first_snapshot.kind, ParentKind::Manual);
        assert!(first_snapshot.bypass_cache);
        assert!(first_snapshot.include_not_due);

        let second =
            enqueue_manual_run(state, RunScope::Source("s2".into()), true).expect("排队手动入队");
        assert_eq!(second.position, 1);
        assert_eq!(second.queued, 0);
        assert_eq!(
            state
                .quality_queue
                .parent_snapshot(&second.run_id, now)
                .expect("第二个父运行")
                .state,
            ParentState::Queued
        );

        let third =
            enqueue_manual_run(state, RunScope::Group("g2".into()), false).expect("不同范围排队");
        assert_eq!(third.position, 2);
        assert_eq!(third.queued, 1);
        assert!(!third.bypass_cache);

        let replaced = enqueue_manual_run(state, RunScope::Source("s2".into()), true)
            .expect("同范围替换排队手动");
        assert_ne!(replaced.run_id, second.run_id);
        assert_eq!(replaced.position, 1);
        assert_eq!(replaced.queued, 0);
        assert_eq!(
            state
                .quality_queue
                .parent_snapshot(&second.run_id, now)
                .expect("旧父运行")
                .state,
            ParentState::Cancelled
        );
        let third_after = state
            .quality_queue
            .parent_snapshot(&third.run_id, now)
            .expect("第三个父运行");
        assert_eq!(third_after.state, ParentState::Queued);

        let mut disabled = (*state.snapshot()).clone();
        disabled.quality.queue_enabled = false;
        let disabled_fixture = Fixture::new(disabled);
        assert!(matches!(
            enqueue_manual_run(&disabled_fixture.state, RunScope::All, true),
            Err(ManualRunError::QueueDisabled)
        ));
    }

    #[tokio::test]
    async fn enqueue_manual_run_rejects_invalid_missing_and_inactive_scope() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s2", true));
        config.groups.push(group(
            "g1",
            vec![channel("c1", "s1", "k1", "http://up/c1.m3u8")],
        ));
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        assert!(matches!(
            enqueue_manual_run(state, RunScope::Channel(String::new(), "c".into()), true),
            Err(ManualRunError::InvalidScope)
        ));
        assert!(matches!(
            enqueue_manual_run(state, RunScope::Source("missing".into()), true),
            Err(ManualRunError::ScopeMissing)
        ));
        assert!(matches!(
            enqueue_manual_run(state, RunScope::Source("s2".into()), true),
            Err(ManualRunError::NoActive)
        ));
    }

    #[test]
    fn enqueue_manual_run_accepts_orphan_sync_result() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        let result = QualityResult {
            key: "sync:s1:k1".into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            source_key: "k1".into(),
            name: "孤儿频道".into(),
            target_group: "体育".into(),
            url: "http://up/k1.m3u8".into(),
            url_hash: url_hash_hex("http://up/k1.m3u8"),
            action: "removed".into(),
            reason: "unreachable".into(),
            checked_at: fixture.now - 100,
            measured_at: fixture.now - 100,
            ..QualityResult::default()
        };
        fixture.put_result(&result);
        let scope = RunScope::SourceKey {
            source_id: "s1".into(),
            key: "k1".into(),
        };
        let queued = enqueue_manual_run(state, scope, true).expect("孤儿结果可手动重检");
        let snapshot = state
            .quality_queue
            .parent_snapshot(&queued.run_id, fixture.now)
            .expect("父运行");
        assert!(
            snapshot
                .children
                .iter()
                .any(|child| child.slot == SlotKey::Source("s1".into())),
            "孤儿结果按源槽派发"
        );
    }

    #[test]
    fn orphan_sync_plan_uses_stored_upstream_fields_for_global_rule() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.groups.push(Group {
            id: "m1".into(),
            name: "卫生频道".into(),
            ..Group::default()
        });
        config
            .playlist
            .group_matches
            .push(crate::config::model::GroupMatchRule {
                id: "gm-1".into(),
                enabled: true,
                source_scope: "all".into(),
                sources: Vec::new(),
                target_group: "m1".into(),
                include: vec!["id:cctv5".into(), "group:央视".into()],
                exclude: Vec::new(),
                ..crate::config::model::GroupMatchRule::default()
            });
        let source = config.playlist.sources[0].clone();
        let result = QualityResult {
            key: "sync:s1:id:cctv5#deadbeef".into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            source_key: "id:cctv5#deadbeef".into(),
            gid: "m1".into(),
            cid: "c1".into(),
            name: "卫生频道".into(),
            target_group: "卫生频道".into(),
            source_name: "CCTV-5".into(),
            source_group: "央视".into(),
            tvg_id: "cctv5".into(),
            url: "http://up/cctv5.m3u8".into(),
            url_hash: url_hash_hex("http://up/cctv5.m3u8"),
            ..QualityResult::default()
        };
        let (candidate, payload) =
            orphan_sync_plan(&config, &source, &result).expect("重建孤儿候选");
        assert_eq!(payload.channel.target, "mgid:m1");
        assert_eq!(payload.group.merge_id, "m1");
        assert_eq!(payload.channel.source_name, "CCTV-5");
        assert_eq!(payload.channel.source_group, "央视");
        assert_eq!(payload.channel.tvg_id.as_deref(), Some("cctv5"));
        assert_eq!(candidate.tvg_id, "cctv5");
        assert_eq!(candidate.source_name, "CCTV-5");
        assert_eq!(candidate.source_group, "央视");
    }

    #[test]
    fn orphan_sync_plan_strips_hash_suffix_for_legacy_tvg_id_key() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config
            .playlist
            .group_matches
            .push(crate::config::model::GroupMatchRule {
                id: "gm-1".into(),
                enabled: true,
                source_scope: "all".into(),
                sources: Vec::new(),
                target_group: "m1".into(),
                include: vec!["id:cctv5".into()],
                exclude: Vec::new(),
                ..crate::config::model::GroupMatchRule::default()
            });
        config.groups.push(Group {
            id: "m1".into(),
            name: "卫生频道".into(),
            ..Group::default()
        });
        let source = config.playlist.sources[0].clone();
        let result = QualityResult {
            key: "sync:s1:id:cctv5#deadbeef".into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            source_key: "id:cctv5#deadbeef".into(),
            name: "CCTV-5".into(),
            target_group: "体育".into(),
            url: "http://up/cctv5.m3u8".into(),
            url_hash: url_hash_hex("http://up/cctv5.m3u8"),
            ..QualityResult::default()
        };
        let (candidate, payload) =
            orphan_sync_plan(&config, &source, &result).expect("重建孤儿候选");
        assert_eq!(candidate.tvg_id, "cctv5");
        assert_eq!(payload.channel.target, "mgid:m1");
    }

    #[test]
    fn scope_active_checks_include_pending_only_candidates() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s2", true));
        let mut source3 = sync_source("s3", true);
        source3.quality_groups.insert("免检组".into(), false);
        config.playlist.sources.push(source3);
        config.groups.push(Group {
            id: "g_target".into(),
            name: "目标组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            channels: Vec::new(),
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        let state1 = fixture.seed_source_state("s1", "inc1", 1);
        let state3 = fixture.seed_source_state("s3", "inc3", 1);
        fixture.seed_pending(
            "s1",
            &[
                new_pending(
                    &state1,
                    "k1",
                    "http://up/k1.m3u8",
                    "目标组",
                    "g_target",
                    fixture.now,
                ),
                url_change_pending(
                    &state1,
                    "g_target",
                    "c_pending",
                    "k_old",
                    "http://up/old.m3u8",
                    "k_new",
                    "http://up/new.m3u8",
                    "目标组",
                    "g_target",
                    fixture.now,
                ),
            ],
        );
        fixture.seed_pending(
            "s3",
            &[new_pending(
                &state3,
                "k3",
                "http://up/k3.m3u8",
                "免检组",
                "g_missing",
                fixture.now,
            )],
        );
        let config = state.snapshot();
        let pending = &state.task_store;
        assert!(scope_exists(
            &config,
            pending,
            &RunScope::Source("s1".into())
        ));
        assert!(
            scope_has_active(&config, pending, &RunScope::Source("s1".into())),
            "仅有 pending 新候选的源范围应视为活跃"
        );
        assert!(scope_exists(
            &config,
            pending,
            &RunScope::Source("s2".into())
        ));
        assert!(!scope_has_active(
            &config,
            pending,
            &RunScope::Source("s2".into())
        ));
        assert!(scope_exists(
            &config,
            pending,
            &RunScope::Group("g_target".into())
        ));
        assert!(
            scope_has_active(&config, pending, &RunScope::Group("g_target".into())),
            "目标解析到该分组的 pending 候选计入活跃"
        );
        assert!(scope_exists(
            &config,
            pending,
            &RunScope::Channel("g_target".into(), "c_pending".into())
        ));
        assert!(
            scope_has_active(
                &config,
                pending,
                &RunScope::Channel("g_target".into(), "c_pending".into())
            ),
            "pending 现有身份计入活跃"
        );
        assert!(!scope_has_active(
            &config,
            pending,
            &RunScope::Source("s3".into())
        ));
        assert!(scope_exists(&config, pending, &RunScope::All));
        assert!(scope_has_active(&config, pending, &RunScope::All));

        let mut empty = (*config).clone();
        empty.playlist.sources.clear();
        empty.groups.clear();
        assert!(!scope_exists(&empty, pending, &RunScope::All));
    }

    #[test]
    fn upstream_group_scope_matches_materialized_and_pending() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s2", true));
        config.groups.push(Group {
            id: "g_cfg".into(),
            name: "配置组".into(),
            source_group: "新闻".into(),
            channels: vec![upstream_channel("c_sports", "s1", "k_sports", "体育")],
            ..Group::default()
        });
        config.groups.push(Group {
            id: "g_misnamed".into(),
            name: "错名组".into(),
            source_group: "体育".into(),
            channels: vec![upstream_channel("c_news", "s1", "k_news", " 新闻 ")],
            ..Group::default()
        });
        config.groups.push(Group {
            id: "g_other_source".into(),
            name: "他源组".into(),
            source_group: "新闻".into(),
            channels: vec![upstream_channel("c_s2_news", "s2", "k_s2", "新闻")],
            ..Group::default()
        });
        let scope = RunScope::UpstreamGroup {
            source_id: "s1".into(),
            name: "新闻".into(),
        };
        let group_cfg = config.group("g_cfg").expect("配置组");
        assert!(
            !scope_matches_channel(&scope, group_cfg, &group_cfg.channels[0]),
            "Group.source_group 不参与匹配"
        );
        let group_misnamed = config.group("g_misnamed").expect("错名组");
        assert!(
            scope_matches_channel(&scope, group_misnamed, &group_misnamed.channels[0]),
            "物化频道读 extra[group_title] 并 trim"
        );
        let group_other = config.group("g_other_source").expect("他源组");
        assert!(
            !scope_matches_channel(&scope, group_other, &group_other.channels[0]),
            "源不符合时不命中"
        );
        let missing = channel("c_missing", "s1", "k_missing", "http://up/missing.m3u8");
        assert!(
            !scope_matches_channel(&scope, group_cfg, &missing),
            "缺少 group_title 不命中空名"
        );

        let fixture = Fixture::new(config);
        let state_row = fixture.seed_source_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[
                new_pending(
                    &state_row,
                    "p_news",
                    "http://up/p_news.m3u8",
                    "新闻",
                    "g_news",
                    fixture.now,
                ),
                new_pending(
                    &state_row,
                    "p_sports",
                    "http://up/p_sports.m3u8",
                    "体育",
                    "g_sports",
                    fixture.now,
                ),
                url_change_pending(
                    &state_row,
                    "g_cfg",
                    "c_old",
                    "k_old",
                    "http://up/old.m3u8",
                    "p_url",
                    "http://up/new.m3u8",
                    "新闻",
                    "g_news",
                    fixture.now,
                ),
            ],
        );
        let row_payload = |key: &str| {
            let row = rows
                .iter()
                .find(|row| row.planned_key == key)
                .expect("pending 行");
            let payload = pending_payload(row).expect("载荷");
            (row.clone(), payload)
        };
        let config = fixture.state.snapshot();

        let (row, payload) = row_payload("p_news");
        assert!(pending_matches_scope(&config, &scope, &row, &payload));
        let (row_sports, payload_sports) = row_payload("p_sports");
        assert!(!pending_matches_scope(
            &config,
            &scope,
            &row_sports,
            &payload_sports
        ));
        let (row_url, payload_url) = row_payload("p_url");
        assert!(
            pending_matches_scope(&config, &scope, &row_url, &payload_url),
            "URL 变化 pending 取新候选上游分组"
        );
        assert!(!pending_matches_scope(
            &config,
            &RunScope::UpstreamGroup {
                source_id: "s1".into(),
                name: "旧分组".into(),
            },
            &row_url,
            &payload_url,
        ));
        let mut wrong_payload = payload_url.clone();
        wrong_payload.channel.source_group = "体育".into();
        wrong_payload.group.name = "新闻".into();
        wrong_payload.group.original = "新闻".into();
        assert!(
            !pending_matches_scope(&config, &scope, &row_url, &wrong_payload),
            "上游分组只取 payload.channel.source_group"
        );
        assert!(!pending_matches_scope(
            &config,
            &RunScope::UpstreamGroup {
                source_id: "s2".into(),
                name: "新闻".into(),
            },
            &row_url,
            &payload_url,
        ));
        assert!(!pending_matches_scope(
            &config,
            &RunScope::UpstreamGroup {
                source_id: "s1".into(),
                name: String::new(),
            },
            &row_url,
            &payload_url,
        ));
    }

    #[test]
    fn source_key_scope_matches_current_existing_and_planned_key_once() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s2", true));
        config.groups.push(group(
            "g1",
            vec![
                channel("c1", "s1", "k1", "http://up/c1.m3u8"),
                channel("c_same", "s1", "k_same", "http://up/same.m3u8"),
                channel("c_old", "s1", "k_old", "http://up/old.m3u8"),
                channel("c_identity", "s1", "k_identity", "http://up/identity.m3u8"),
            ],
        ));
        config.groups.push(group(
            "g2",
            vec![channel("c3", "s2", "k1", "http://up/c3.m3u8")],
        ));
        let fixture = Fixture::new(config);
        let state_row = fixture.seed_source_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[
                new_pending(
                    &state_row,
                    "k_new",
                    "http://up/p_new.m3u8",
                    "组",
                    "g1",
                    fixture.now - 10,
                ),
                url_change_pending(
                    &state_row,
                    "g1",
                    "c_old",
                    "k_old",
                    "http://up/old.m3u8",
                    "k_planned",
                    "http://up/planned.m3u8",
                    "组",
                    "g1",
                    fixture.now + 9_999,
                ),
                url_change_pending(
                    &state_row,
                    "g1",
                    "c_same",
                    "k_same",
                    "http://up/same.m3u8",
                    "k_same",
                    "http://up/same-new.m3u8",
                    "组",
                    "g1",
                    fixture.now - 10,
                ),
                url_change_pending(
                    &state_row,
                    "g1",
                    "c_identity",
                    "",
                    "http://up/identity.m3u8",
                    "k_identity_new",
                    "http://up/identity-new.m3u8",
                    "组",
                    "g1",
                    fixture.now - 10,
                ),
            ],
        );
        let config = fixture.state.snapshot();
        let group1 = config.group("g1").expect("g1");
        let group2 = config.group("g2").expect("g2");
        let k1_scope = RunScope::SourceKey {
            source_id: "s1".into(),
            key: "k1".into(),
        };
        assert!(scope_matches_channel(
            &k1_scope,
            group1,
            &group1.channels[0]
        ));
        assert!(!scope_matches_channel(
            &k1_scope,
            group1,
            &group1.channels[1]
        ));
        assert!(
            !scope_matches_channel(&k1_scope, group2, &group2.channels[0]),
            "同键不同源不命中"
        );
        let manual = channel("m1", "", "", "http://up/m1.m3u8");
        assert!(
            !scope_matches_channel(&k1_scope, group1, &manual),
            "源不符不命中"
        );

        let payload_of = |planned_key: &str| {
            let row = rows
                .iter()
                .find(|row| row.planned_key == planned_key)
                .expect("pending 行");
            let payload = pending_payload(row).expect("载荷");
            (row.clone(), payload)
        };
        let (row_new, payload_new) = payload_of("k_new");
        assert!(pending_matches_scope(
            &config,
            &RunScope::SourceKey {
                source_id: "s1".into(),
                key: "k_new".into(),
            },
            &row_new,
            &payload_new,
        ));
        let (row_url, payload_url) = payload_of("k_planned");
        assert!(
            pending_matches_scope(
                &config,
                &RunScope::SourceKey {
                    source_id: "s1".into(),
                    key: "k_old".into(),
                },
                &row_url,
                &payload_url,
            ),
            "pending existing_key 命中"
        );
        assert!(
            pending_matches_scope(
                &config,
                &RunScope::SourceKey {
                    source_id: "s1".into(),
                    key: "k_planned".into(),
                },
                &row_url,
                &payload_url,
            ),
            "pending planned_key 命中"
        );
        assert!(!pending_matches_scope(
            &config,
            &RunScope::SourceKey {
                source_id: "s2".into(),
                key: "k_planned".into(),
            },
            &row_url,
            &payload_url,
        ));
        assert!(!pending_matches_scope(
            &config,
            &RunScope::SourceKey {
                source_id: "s1".into(),
                key: "missing".into(),
            },
            &row_url,
            &payload_url,
        ));

        let work = build_detect_work(
            &fixture.state,
            &config,
            &k1_scope,
            TaskTrigger::Periodic,
            false,
            false,
            fixture.now,
        )
        .expect("源频道周期检测工作项");
        let by_slot: BTreeMap<SlotKey, Vec<super::super::worker::WorkItem>> =
            work.into_iter().collect();
        assert_eq!(
            by_slot.keys().cloned().collect::<Vec<_>>(),
            vec![SlotKey::Source("s1".into())]
        );
        let keys: Vec<&str> = by_slot
            .get(&SlotKey::Source("s1".into()))
            .expect("源槽")
            .iter()
            .map(|item| item.candidate.key.as_str())
            .collect();
        assert_eq!(keys, vec!["sync:s1:k1"]);

        let same_scope = RunScope::SourceKey {
            source_id: "s1".into(),
            key: "k_same".into(),
        };
        let same_work = build_detect_work(
            &fixture.state,
            &config,
            &same_scope,
            TaskTrigger::Periodic,
            false,
            false,
            fixture.now,
        )
        .expect("同键源频道检测工作项");
        let same_items: Vec<&super::super::worker::WorkItem> = same_work
            .iter()
            .flat_map(|(_, items)| items.iter())
            .collect();
        assert_eq!(same_items.len(), 1, "同频道同时命中现有键与新键只计一次");
        assert_eq!(same_items[0].candidate.key, "k_same");
        assert_eq!(same_items[0].class, WorkItemClass::PendingUrlChange);

        let planned_scope = RunScope::SourceKey {
            source_id: "s1".into(),
            key: "k_planned".into(),
        };
        let periodic_planned = build_detect_work(
            &fixture.state,
            &config,
            &planned_scope,
            TaskTrigger::Periodic,
            false,
            false,
            fixture.now,
        )
        .expect("未到期源频道周期检测");
        assert!(
            periodic_planned
                .iter()
                .flat_map(|(_, items)| items.iter())
                .next()
                .is_none(),
            "周期不取未到期 pending"
        );
        let manual_planned = build_detect_work(
            &fixture.state,
            &config,
            &planned_scope,
            TaskTrigger::Manual,
            true,
            false,
            fixture.now,
        )
        .expect("手动源频道检测");
        let manual_keys: Vec<&str> = manual_planned
            .iter()
            .flat_map(|(_, items)| items.iter())
            .map(|item| item.candidate.key.as_str())
            .collect();
        assert_eq!(manual_keys, vec!["k_planned"]);

        let (row_identity, payload_identity) = payload_of("k_identity_new");
        assert!(
            pending_matches_scope(
                &config,
                &RunScope::SourceKey {
                    source_id: "s1".into(),
                    key: "k_identity".into(),
                },
                &row_identity,
                &payload_identity,
            ),
            "当前配置中该 key 对应频道的 pending 现有身份命中"
        );
        let identity_scope = RunScope::SourceKey {
            source_id: "s1".into(),
            key: "k_identity".into(),
        };
        let identity_work = build_detect_work(
            &fixture.state,
            &config,
            &identity_scope,
            TaskTrigger::Periodic,
            false,
            false,
            fixture.now,
        )
        .expect("对应 pending 现有身份的源频道检测");
        let identity_items: Vec<&super::super::worker::WorkItem> = identity_work
            .iter()
            .flat_map(|(_, items)| items.iter())
            .collect();
        assert_eq!(identity_items.len(), 1, "物化频道与对应 pending 只处理一次");
        assert_eq!(identity_items[0].candidate.key, "k_identity_new");
        assert_eq!(identity_items[0].class, WorkItemClass::PendingUrlChange);
    }

    #[test]
    fn scope_exists_and_active_allow_pending_only_upstream_group_and_source_key() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s2", true));
        let mut source3 = sync_source("s3", true);
        source3.quality_groups.insert("免检组".into(), false);
        config.playlist.sources.push(source3);
        config.groups.push(group(
            "g1",
            vec![upstream_channel("c_other", "s1", "k_other", "其他")],
        ));
        let fixture = Fixture::new(config);
        let state1 = fixture.seed_source_state("s1", "inc1", 1);
        let state3 = fixture.seed_source_state("s3", "inc3", 1);
        fixture.seed_pending(
            "s1",
            &[
                new_pending(
                    &state1,
                    "k_pending",
                    "http://up/k_pending.m3u8",
                    "新闻",
                    "g_missing",
                    fixture.now,
                ),
                url_change_pending(
                    &state1,
                    "g1",
                    "c_gone",
                    "k_existing_only",
                    "http://up/gone.m3u8",
                    "k_planned",
                    "http://up/planned.m3u8",
                    "财经",
                    "g1",
                    fixture.now,
                ),
            ],
        );
        fixture.seed_pending(
            "s3",
            &[new_pending(
                &state3,
                "k_exempt",
                "http://up/k_exempt.m3u8",
                "免检组",
                "g_exempt",
                fixture.now,
            )],
        );
        let config = fixture.state.snapshot();
        let pending = &fixture.state.task_store;

        for (scope, label) in [
            (
                RunScope::UpstreamGroup {
                    source_id: "s1".into(),
                    name: "新闻".into(),
                },
                "pending 新候选源分组",
            ),
            (
                RunScope::SourceKey {
                    source_id: "s1".into(),
                    key: "k_pending".into(),
                },
                "pending planned_key 源频道",
            ),
            (
                RunScope::SourceKey {
                    source_id: "s1".into(),
                    key: "k_existing_only".into(),
                },
                "pending existing_key 源频道",
            ),
            (
                RunScope::SourceKey {
                    source_id: "s1".into(),
                    key: "k_planned".into(),
                },
                "pending URL 变化 planned_key 源频道",
            ),
            (
                RunScope::UpstreamGroup {
                    source_id: "s1".into(),
                    name: "财经".into(),
                },
                "pending URL 变化源分组",
            ),
        ] {
            assert!(scope_exists(&config, pending, &scope), "{label} 应存在");
            assert!(
                scope_has_active(&config, pending, &scope),
                "{label} 未免检应活跃"
            );
        }

        for (scope, label) in [
            (
                RunScope::UpstreamGroup {
                    source_id: "s1".into(),
                    name: "不存在".into(),
                },
                "不存在的源分组",
            ),
            (
                RunScope::SourceKey {
                    source_id: "s1".into(),
                    key: "k_missing".into(),
                },
                "不存在的源频道",
            ),
            (
                RunScope::UpstreamGroup {
                    source_id: "s2".into(),
                    name: "新闻".into(),
                },
                "无匹配 pending 的源分组",
            ),
            (
                RunScope::SourceKey {
                    source_id: "s1".into(),
                    key: "k_no_match".into(),
                },
                "键不匹配的源频道",
            ),
        ] {
            assert!(!scope_exists(&config, pending, &scope), "{label} 不应存在");
            assert!(
                !scope_has_active(&config, pending, &scope),
                "{label} 不应活跃"
            );
        }
        assert!(
            !scope_exists(
                &config,
                pending,
                &RunScope::UpstreamGroup {
                    source_id: "s_missing".into(),
                    name: "新闻".into(),
                }
            ),
            "源不存在时源分组范围不存在"
        );
        assert!(
            !scope_exists(
                &config,
                pending,
                &RunScope::SourceKey {
                    source_id: "s_missing".into(),
                    key: "k_pending".into(),
                }
            ),
            "源不存在时源频道范围不存在"
        );

        for scope in [
            RunScope::UpstreamGroup {
                source_id: "s3".into(),
                name: "免检组".into(),
            },
            RunScope::SourceKey {
                source_id: "s3".into(),
                key: "k_exempt".into(),
            },
        ] {
            assert!(scope_exists(&config, pending, &scope));
            assert!(
                !scope_has_active(&config, pending, &scope),
                "免检 pending 不计入活跃"
            );
        }

        let mut disabled = (*config).clone();
        disabled.quality.enabled = false;
        for scope in [
            RunScope::UpstreamGroup {
                source_id: "s1".into(),
                name: "新闻".into(),
            },
            RunScope::SourceKey {
                source_id: "s1".into(),
                key: "k_pending".into(),
            },
        ] {
            assert!(scope_exists(&disabled, pending, &scope));
            assert!(
                !scope_has_active(&disabled, pending, &scope),
                "质量全局关闭下的 pending 不计入活跃"
            );
        }
    }

    #[test]
    fn config_group_scope_includes_pending_resolving_to_group() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.groups.push(Group {
            id: "g_merge".into(),
            name: "合并组".into(),
            ..Group::default()
        });
        let mut marker = Group {
            id: "g_marker".into(),
            name: "标记组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            ..Group::default()
        };
        marker.extra.insert(
            "sync_target".into(),
            serde_json::Value::String("group:标记组".into()),
        );
        config.groups.push(marker);
        config.groups.push(Group {
            id: "g_other".into(),
            name: "错名组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            source_group: "新闻".into(),
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        let state_row = fixture.seed_source_state("s1", "inc", 1);
        let rows = fixture.seed_pending(
            "s1",
            &[
                new_pending(
                    &state_row,
                    "k_merge",
                    "http://up/k_merge.m3u8",
                    "合并",
                    "g_merge",
                    fixture.now,
                ),
                new_pending(
                    &state_row,
                    "k_marker",
                    "http://up/k_marker.m3u8",
                    "标记组",
                    "",
                    fixture.now,
                ),
                new_pending(
                    &state_row,
                    "k_unresolved",
                    "http://up/k_unresolved.m3u8",
                    "新闻",
                    "",
                    fixture.now,
                ),
            ],
        );
        let config = fixture.state.snapshot();
        let pending = &fixture.state.task_store;
        let payload_of = |planned_key: &str| {
            let row = rows
                .iter()
                .find(|row| row.planned_key == planned_key)
                .expect("pending 行");
            let payload = pending_payload(row).expect("载荷");
            (row.clone(), payload)
        };
        let (row_merge, payload_merge) = payload_of("k_merge");
        assert!(
            pending_matches_scope(
                &config,
                &RunScope::Group("g_merge".into()),
                &row_merge,
                &payload_merge,
            ),
            "merge_id 命中配置分组"
        );
        assert!(!pending_matches_scope(
            &config,
            &RunScope::Group("g_missing".into()),
            &row_merge,
            &payload_merge,
        ));
        let (row_marker, payload_marker) = payload_of("k_marker");
        assert!(
            pending_matches_scope(
                &config,
                &RunScope::Group("g_marker".into()),
                &row_marker,
                &payload_marker,
            ),
            "find_target_group 解析到配置分组"
        );
        assert!(!pending_matches_scope(
            &config,
            &RunScope::Group("g_other".into()),
            &row_marker,
            &payload_marker,
        ));
        let (row_unresolved, payload_unresolved) = payload_of("k_unresolved");
        assert!(
            !pending_matches_scope(
                &config,
                &RunScope::Group("g_other".into()),
                &row_unresolved,
                &payload_unresolved,
            ),
            "无法解析的 pending 不包含；Group.source_group 不参与匹配"
        );

        assert!(scope_exists(
            &config,
            pending,
            &RunScope::Group("g_marker".into())
        ));
        assert!(scope_has_active(
            &config,
            pending,
            &RunScope::Group("g_marker".into())
        ));
        assert!(scope_exists(
            &config,
            pending,
            &RunScope::Group("g_merge".into())
        ));
        assert!(scope_has_active(
            &config,
            pending,
            &RunScope::Group("g_merge".into())
        ));
    }

    #[test]
    fn build_detect_work_filters_and_skips_pending_url_change_old_channels() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s_off", false));
        config.groups.push(Group {
            id: "g_arch".into(),
            name: "归档组".into(),
            access: "archived".into(),
            channels: vec![channel("c_arch", "s1", "k_arch", "http://up/arch.m3u8")],
            ..Group::default()
        });
        config.groups.push(Group {
            id: "g_pass".into(),
            name: "直通组".into(),
            mode: "passthrough".into(),
            offline_on_fail: true,
            channels: vec![manual_channel("m_pass", "http://up/pass.m3u8")],
            ..Group::default()
        });
        config.groups.push(group(
            "g_off",
            vec![channel("c_off", "s_off", "k_off", "http://up/off.m3u8")],
        ));
        let mut c_exempt = channel("c_exempt", "s1", "k_exempt", "http://up/exempt.m3u8");
        c_exempt.quality = Some(QualityOverride {
            enabled: Some(false),
            ..QualityOverride::default()
        });
        config.groups.push(group(
            "g_main",
            vec![
                channel("c_ok", "s1", "k_ok", "http://up/ok.m3u8"),
                channel("c_empty", "s1", "k_empty", ""),
                c_exempt,
                channel("c_old", "s1", "k_old", "http://up/old.m3u8"),
                channel("c_fresh", "s1", "k_fresh", "http://up/fresh.m3u8"),
            ],
        ));
        config.groups.push(Group {
            id: "g_manual".into(),
            name: "手动组".into(),
            offline_on_fail: true,
            channels: vec![manual_channel("m1", "http://up/m1.m3u8")],
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        let now = fixture.now;
        let state_row = fixture.seed_source_state("s1", "inc", 1);
        let config = state.snapshot();
        let main = config.group("g_main").expect("主分组");
        let fresh = main
            .channels
            .iter()
            .find(|channel| channel.id == "c_fresh")
            .expect("fresh 频道");
        let probe = ProbeSignature::from_config(&config, false);
        let rules = effective_rules(&config, main, fresh);
        fixture.put_result(&QualityResult {
            key: "sync:s1:k_fresh".into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            source_key: "k_fresh".into(),
            gid: "g_main".into(),
            cid: "c_fresh".into(),
            name: "c_fresh".into(),
            target_group: "g_main".into(),
            url_hash: url_hash_hex(&fresh.url),
            action: "admitted".into(),
            reason: "pass".into(),
            ok: true,
            checked_at: now - 60,
            next_check_at: now + 3_600,
            rule_hash: rule_hash(&rules, &probe),
            measured_at: now - 60,
            source_generation: 1,
            guard_scope: "source".into(),
            ..QualityResult::default()
        });
        let rows = fixture.seed_pending(
            "s1",
            &[
                new_pending(
                    &state_row,
                    "planned-due",
                    "http://up/due.m3u8",
                    "目标组",
                    "g_main",
                    now - 10,
                ),
                new_pending(
                    &state_row,
                    "planned-later",
                    "http://up/later.m3u8",
                    "目标组",
                    "g_main",
                    now + 9_999,
                ),
                url_change_pending(
                    &state_row,
                    "g_main",
                    "c_old",
                    "k_old",
                    "http://up/old.m3u8",
                    "planned-url",
                    "http://up/new.m3u8",
                    "目标组",
                    "g_main",
                    now,
                ),
            ],
        );
        let id_of = |key: &str| {
            rows.iter()
                .find(|row| row.planned_key == key)
                .expect("pending 行")
                .id
        };
        let work = build_detect_work(
            state,
            &config,
            &RunScope::Source("s1".into()),
            TaskTrigger::Periodic,
            false,
            false,
            now,
        )
        .expect("周期检测工作项");
        let by_slot: BTreeMap<SlotKey, Vec<super::super::worker::WorkItem>> =
            work.into_iter().collect();
        assert_eq!(
            by_slot.keys().cloned().collect::<Vec<_>>(),
            vec![SlotKey::Source("s1".into())]
        );
        let items = by_slot.get(&SlotKey::Source("s1".into())).expect("源槽");
        let keys: Vec<&str> = items
            .iter()
            .map(|item| item.candidate.key.as_str())
            .collect();
        assert!(keys.contains(&"sync:s1:k_ok"), "普通到期频道参与");
        assert!(keys.contains(&"planned-due"), "到期 pending 新候选参与");
        assert!(keys.contains(&"planned-url"), "pending URL 变化参与");
        for skipped in [
            "sync:s1:k_empty",
            "sync:s1:k_exempt",
            "sync:s1:k_arch",
            "sync:s1:k_off",
            "sync:s1:k_old",
            "sync:s1:k_fresh",
            "planned-later",
        ] {
            assert!(!keys.contains(&skipped), "{skipped} 不应参与周期检测");
        }
        let ok_item = items
            .iter()
            .find(|item| item.candidate.key == "sync:s1:k_ok")
            .expect("c_ok 工作项");
        assert_eq!(ok_item.class, WorkItemClass::Materialized);
        assert_eq!(ok_item.pending_id, None);
        assert!(ok_item.payload.is_none());
        assert_eq!(ok_item.identity_key, "k_ok");
        assert!(ok_item
            .candidate_fingerprint
            .as_deref()
            .is_some_and(|value| !value.is_empty()));
        let due_item = items
            .iter()
            .find(|item| item.candidate.key == "planned-due")
            .expect("due pending 工作项");
        assert_eq!(due_item.class, WorkItemClass::PendingNew);
        assert_eq!(due_item.pending_id, Some(id_of("planned-due")));
        assert!(due_item.payload.is_some());
        assert_eq!(due_item.identity_key, "planned-due");
        assert!(due_item
            .candidate_fingerprint
            .as_deref()
            .is_some_and(|value| !value.is_empty()));
        let url_item = items
            .iter()
            .find(|item| item.candidate.key == "planned-url")
            .expect("URL 变化工作项");
        assert_eq!(url_item.class, WorkItemClass::PendingUrlChange);
        assert_eq!(url_item.pending_id, Some(id_of("planned-url")));
        assert_eq!(url_item.identity_key, "k_old");
        assert_eq!(url_item.candidate.url, "http://up/new.m3u8");
        assert_eq!(
            url_item.candidate.existing_url.as_deref(),
            Some("http://up/old.m3u8")
        );

        let manual = build_detect_work(
            state,
            &config,
            &RunScope::Source("s1".into()),
            TaskTrigger::Manual,
            true,
            false,
            now,
        )
        .expect("手动检测工作项");
        let manual_keys: Vec<&str> = manual
            .iter()
            .flat_map(|(slot, items)| {
                assert_eq!(slot, &SlotKey::Source("s1".into()));
                items.iter().map(|item| item.candidate.key.as_str())
            })
            .collect();
        assert!(manual_keys.contains(&"sync:s1:k_fresh"));
        assert!(manual_keys.contains(&"planned-later"));
        assert!(!manual_keys.contains(&"sync:s1:k_old"));
        assert!(!manual_keys.contains(&"sync:s1:k_exempt"));

        let all_work = build_detect_work(
            state,
            &config,
            &RunScope::All,
            TaskTrigger::Periodic,
            false,
            false,
            now,
        )
        .expect("全部检测工作项");
        let all_slots: BTreeMap<SlotKey, Vec<super::super::worker::WorkItem>> =
            all_work.into_iter().collect();
        assert!(all_slots.contains_key(&SlotKey::Source("s1".into())));
        assert!(!all_slots.contains_key(&SlotKey::Source("s_off".into())));
        let pass_work = all_slots
            .get(&SlotKey::ManualChannel {
                gid: "g_pass".into(),
                cid: "m_pass".into(),
            })
            .map_or(0, Vec::len);
        assert_eq!(pass_work, 1, "直通手动频道必须产生工作项");
        let manual_slot = SlotKey::ManualChannel {
            gid: "g_manual".into(),
            cid: "m1".into(),
        };
        let manual_items = all_slots.get(&manual_slot).expect("手动频道槽");
        assert_eq!(manual_items.len(), 1);
        assert_eq!(manual_items[0].class, WorkItemClass::ManualChannel);
        assert_eq!(manual_items[0].candidate.key, "channel:g_manual/m1");

        let mut disabled = (*config).clone();
        disabled.quality.enabled = false;
        let without_measure = build_detect_work(
            state,
            &disabled,
            &RunScope::Source("s1".into()),
            TaskTrigger::Periodic,
            false,
            false,
            now,
        )
        .expect("规则关闭周期检测");
        assert!(
            without_measure
                .iter()
                .flat_map(|(_, items)| items.iter())
                .all(|item| item.class != WorkItemClass::Materialized),
            "规则关闭且非 measure_only 时不取物化频道"
        );
        let with_measure = build_detect_work(
            state,
            &disabled,
            &RunScope::Source("s1".into()),
            TaskTrigger::Manual,
            true,
            true,
            now,
        )
        .expect("measure_only 检测");
        let measure_keys: Vec<&str> = with_measure
            .iter()
            .flat_map(|(_, items)| items.iter())
            .map(|item| item.candidate.key.as_str())
            .collect();
        assert!(measure_keys.contains(&"sync:s1:k_ok"));
        assert!(measure_keys.contains(&"sync:s1:k_fresh"));
        assert!(!measure_keys.contains(&"sync:s1:k_exempt"));
        assert!(!measure_keys.contains(&"sync:s1:k_old"));
    }

    struct MockServer {
        base: String,
        hits: Arc<Mutex<HashMap<String, usize>>>,
    }

    struct MockServerState {
        hits: Arc<Mutex<HashMap<String, usize>>>,
        playlists: HashMap<String, String>,
        fail_first: HashMap<String, usize>,
    }

    impl MockServer {
        fn hits(&self, name: &str) -> usize {
            self.hits
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(name)
                .copied()
                .unwrap_or(0)
        }
    }

    async fn mock_playlist_handler(
        axum::extract::State(state): axum::extract::State<Arc<MockServerState>>,
        axum::extract::Path(name): axum::extract::Path<String>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        let hit = {
            let mut hits = state.hits.lock().unwrap_or_else(|error| error.into_inner());
            let count = hits.entry(name.clone()).or_insert(0);
            *count += 1;
            *count
        };
        if hit <= state.fail_first.get(&name).copied().unwrap_or(0) {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "fail").into_response();
        }
        match state.playlists.get(&name) {
            Some(body) => (axum::http::StatusCode::OK, body.clone()).into_response(),
            None => (axum::http::StatusCode::NOT_FOUND, "missing").into_response(),
        }
    }

    async fn mock_server(playlists: &[(&str, String)], fail_first: &[(&str, usize)]) -> MockServer {
        let hits = Arc::new(Mutex::new(HashMap::new()));
        let state = Arc::new(MockServerState {
            hits: hits.clone(),
            playlists: playlists
                .iter()
                .map(|(name, body)| ((*name).to_string(), body.clone()))
                .collect(),
            fail_first: fail_first
                .iter()
                .map(|(name, count)| ((*name).to_string(), *count))
                .collect(),
        });
        let app = axum::Router::new()
            .route("/:name", axum::routing::get(mock_playlist_handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定测试服务器");
        let addr = listener.local_addr().expect("测试地址");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        MockServer {
            base: format!("http://{addr}"),
            hits,
        }
    }

    fn mock_playlist(channel_url: &str) -> String {
        format!("#EXTM3U\n#EXTINF:-1 tvg-id=\"a\" group-title=\"组\",A\n{channel_url}\n")
    }

    fn test_ledger_row(
        source_id: &str,
        incarnation: &str,
        fingerprint: &str,
        checked_at: i64,
    ) -> LedgerRow {
        LedgerRow {
            source_id: source_id.to_string(),
            incarnation: incarnation.to_string(),
            candidate_fingerprint: fingerprint.to_string(),
            source_key: format!("key-{fingerprint}"),
            url_hash: format!("url-{fingerprint}"),
            rule_hash: "rule".to_string(),
            probe_fingerprint: "probe".to_string(),
            status: LedgerStatus::Admitted,
            attempts: 0,
            checked_at,
            next_check_at: checked_at.saturating_add(3_600),
            measurement: "{}".to_string(),
        }
    }

    fn fake_source_state(source_id: &str) -> SourceState {
        SourceState {
            source_id: source_id.to_string(),
            incarnation: format!("{source_id}-inc"),
            generation: 1,
            plan_hash: "plan".to_string(),
            resync_due: 0,
            recovery_attempts: 0,
            recovery_next_due: 0,
            updated_at: 0,
        }
    }

    fn generation_result(
        key: &str,
        source_id: &str,
        generation: u64,
        measured_at: i64,
    ) -> QualityResult {
        QualityResult {
            key: key.into(),
            scope: "sync".into(),
            source_id: source_id.into(),
            source_key: key.rsplit(':').next().unwrap_or_default().into(),
            action: "admitted".into(),
            ok: true,
            reason: "pass".into(),
            checked_at: measured_at,
            measured_at,
            source_generation: generation,
            guard_scope: "source".into(),
            ..QualityResult::default()
        }
    }

    fn manual_result(key: &str) -> QualityResult {
        QualityResult {
            key: key.into(),
            scope: "manual".into(),
            action: "kept".into(),
            checked_at: 1_000,
            ..QualityResult::default()
        }
    }

    #[derive(Default)]
    struct CountingProber {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Prober for CountingProber {
        async fn probe(&self, _state: &Arc<AppState>, request: ProbeRequest) -> CandidateOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            CandidateOutcome {
                candidate: request.candidate,
                measurement: Measurement {
                    reachable: true,
                    probe_error: false,
                    http_status: Some(200),
                    delay_ms: Some(10),
                    speed_mib: Some(5.0),
                    width: None,
                    height: None,
                    error: None,
                },
                verdict: Verdict {
                    ok: true,
                    reachable: true,
                    reason: Reason::Pass,
                },
                bytes: 0,
                duration_ms: 1,
                ffprobe_skipped: false,
            }
        }
    }

    async fn wait_until(mut check: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if check() {
                return;
            }
            assert!(tokio::time::Instant::now() < deadline, "等待条件超时");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn startup_backfill_creates_state_and_cleans_mismatched_rows() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s2", true));
        config.playlist.sources.push(sync_source("s3", false));
        let mut non_sync = sync_source("s4", true);
        non_sync.mode = "aggregate".into();
        config.playlist.sources.push(non_sync);
        let fixture = Fixture::new(config);
        let now = fixture.now;
        let config = fixture.state.snapshot();

        let s2_state = fixture.seed_source_state("s2", "inc2", 5);
        let ghost_state = fake_source_state("ghost");
        let s3_state = fake_source_state("s3");
        let s4_state = fake_source_state("s4");
        fixture.seed_pending(
            "ghost",
            &[new_pending(
                &ghost_state,
                "k-ghost",
                "http://up/ghost.m3u8",
                "组",
                "g",
                now,
            )],
        );
        fixture.seed_pending(
            "s3",
            &[new_pending(
                &s3_state,
                "k-s3",
                "http://up/s3.m3u8",
                "组",
                "g",
                now,
            )],
        );
        fixture.seed_pending(
            "s4",
            &[new_pending(
                &s4_state,
                "k-s4",
                "http://up/s4.m3u8",
                "组",
                "g",
                now,
            )],
        );
        let valid = new_pending(&s2_state, "k-valid", "http://up/valid.m3u8", "组", "g", now);
        let mut stale = new_pending(&s2_state, "k-stale", "http://up/stale.m3u8", "组", "g", now);
        stale.incarnation = "old-inc".into();
        let mut unsupported = new_pending(
            &s2_state,
            "k-unsupported",
            "http://up/unsupported.m3u8",
            "组",
            "g",
            now,
        );
        unsupported.payload_version = 0;
        let s2_rows = fixture.seed_pending("s2", &[valid, stale, unsupported]);
        assert_eq!(s2_rows.len(), 3);

        let ghost_ledger = test_ledger_row("ghost", "any", "fp1", now);
        let stale_ledger = test_ledger_row("s2", "old-inc", "fp2", now);
        let valid_ledger = test_ledger_row("s2", "inc2", "fp3", now);
        fixture
            .tx(|tx| {
                TaskStore::ledger_put_tx(tx, &ghost_ledger)?;
                TaskStore::ledger_put_tx(tx, &stale_ledger)?;
                TaskStore::ledger_put_tx(tx, &valid_ledger)
            })
            .expect("写入账本");

        let report =
            startup_backfill(&config, &fixture.state.task_store, now, false).expect("启动回填");
        assert_eq!(
            report,
            StartupReport {
                created_states: 3,
                removed_pending: 5,
                removed_ledger: 2,
                unsupported_sources: 1,
            },
            "回填报告必须准确"
        );

        let s1_state = fixture
            .state
            .task_store
            .source_state("s1")
            .expect("查询")
            .expect("s1 状态已创建");
        let s1_source = config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == "s1")
            .expect("s1 配置");
        assert!(!s1_state.incarnation.is_empty());
        assert_eq!(s1_state.generation, 1);
        assert_eq!(s1_state.plan_hash, identity::plan_hash(&config, s1_source));
        assert_eq!(s1_state.resync_due, 0);
        assert_eq!(s1_state.recovery_attempts, 0);
        assert_eq!(s1_state.recovery_next_due, 0);
        assert_eq!(s1_state.updated_at, now);
        assert_eq!(
            fixture
                .state
                .task_store
                .source_state("s2")
                .expect("查询")
                .expect("s2 状态保留")
                .generation,
            5
        );
        assert_eq!(
            fixture
                .state
                .task_store
                .source_state("s2")
                .expect("查询")
                .expect("s2 状态保留")
                .resync_due,
            now,
            "不支持版本的 pending 必须标记源重新同步"
        );

        let s2_pending = fixture
            .state
            .task_store
            .pending_for_source("s2")
            .expect("查询");
        assert_eq!(s2_pending.len(), 1);
        assert_eq!(s2_pending[0].planned_key, "k-valid");
        for source in ["ghost", "s3", "s4"] {
            assert!(fixture
                .state
                .task_store
                .pending_for_source(source)
                .expect("查询")
                .is_empty());
        }
        assert!(fixture
            .state
            .task_store
            .ledger_get("ghost", "any", "fp1")
            .expect("查询")
            .is_none());
        assert!(fixture
            .state
            .task_store
            .ledger_get("s2", "old-inc", "fp2")
            .expect("查询")
            .is_none());
        assert!(fixture
            .state
            .task_store
            .ledger_get("s2", "inc2", "fp3")
            .expect("查询")
            .is_some());
    }

    #[test]
    fn startup_backfill_clears_stale_results_for_created_state() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        let fixture = Fixture::new(config);
        let now = fixture.now;
        let config = fixture.state.snapshot();
        fixture.put_result(&generation_result("sync:s1:k1", "s1", 2, 1_000));
        fixture.put_result(&manual_result("channel:g1/c1"));

        let report =
            startup_backfill(&config, &fixture.state.task_store, now, false).expect("启动回填");
        assert_eq!(report.created_states, 1);
        assert!(
            fixture
                .state
                .quality_store
                .get("sync:s1:k1")
                .expect("查询结果")
                .is_none(),
            "创建 generation=1 状态时清理旧代次结果"
        );
        assert!(
            fixture
                .state
                .quality_store
                .get("channel:g1/c1")
                .expect("查询手动结果")
                .is_some(),
            "手动结果保留"
        );

        fixture.put_result(&generation_result("sync:s1:k1", "s1", 1, 500));
        let renewed = fixture
            .state
            .quality_store
            .get("sync:s1:k1")
            .expect("查询结果")
            .expect("generation=1 结果应写入");
        assert_eq!(renewed.source_generation, 1);
        assert_eq!(renewed.measured_at, 500);
    }

    #[tokio::test]
    async fn startup_recover_missing_state_clears_stale_results() {
        let server = mock_server(
            &[("a.m3u8", mock_playlist("http://up/a.m3u8"))],
            &[("a.m3u8", 1)],
        )
        .await;
        let mut config = quality_config();
        let mut source_a = sync_source("sA", true);
        source_a.url = format!("{}/a.m3u8", server.base);
        config.playlist.sources.push(source_a);
        let fixture = Fixture::new(config);
        let now = fixture.now;
        let fake = fake_source_state("sA");
        fixture.seed_pending(
            "sA",
            &[new_pending(
                &fake,
                "k-a",
                "http://up/a.m3u8",
                "组",
                "missing",
                now,
            )],
        );
        fixture.put_result(&generation_result("sync:sA:k-a", "sA", 2, 1_000));
        fixture.put_result(&manual_result("channel:g1/c1"));
        assert!(fixture
            .state
            .task_store
            .source_state("sA")
            .expect("查询")
            .is_none());

        let handle = tokio::spawn(startup_recover(fixture.state.clone()));
        wait_until(|| {
            fixture
                .state
                .task_store
                .source_state("sA")
                .ok()
                .flatten()
                .is_some_and(|row| row.recovery_attempts == 1)
        })
        .await;
        handle.abort();
        let _ = handle.await;

        let state = fixture
            .state
            .task_store
            .source_state("sA")
            .expect("查询")
            .expect("恢复源状态");
        assert_eq!(state.generation, 1);
        assert!(
            fixture
                .state
                .quality_store
                .get("sync:sA:k-a")
                .expect("查询结果")
                .is_none(),
            "恢复缺失状态时清理旧代次结果"
        );
        assert!(
            fixture
                .state
                .quality_store
                .get("channel:g1/c1")
                .expect("查询手动结果")
                .is_some(),
            "手动结果保留"
        );

        fixture.put_result(&generation_result("sync:sA:k-a", "sA", 1, 500));
        let renewed = fixture
            .state
            .quality_store
            .get("sync:sA:k-a")
            .expect("查询结果")
            .expect("generation=1 结果应写入");
        assert_eq!(renewed.source_generation, 1);
        assert_eq!(renewed.measured_at, 500);
    }

    #[test]
    fn scan_enqueues_source_retry_for_due_source_scope_pending() {
        let mut config = quality_config();
        for id in ["s1", "s2", "s3", "s4", "s5"] {
            config.playlist.sources.push(sync_source(id, true));
        }
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        let now = fixture.now;
        let s1_state = fixture.seed_source_state("s1", "inc1", 2);
        let s2_state = fixture.seed_source_state("s2", "inc2", 3);
        let s3_state = fixture.seed_source_state("s3", "inc3", 4);
        let s4_state = fixture.seed_source_state("s4", "inc4", 5);
        let s5_state = fixture.seed_source_state("s5", "inc5", 6);

        let mut retry = new_pending(&s1_state, "k1", "http://up/k1.m3u8", "组", "g", now - 10);
        retry.state = PendingState::AwaitingRetry;
        let mut probe_expired =
            new_pending(&s2_state, "k2", "http://up/k2.m3u8", "组", "g", now - 10);
        probe_expired.state = PendingState::AwaitingProbe;
        let mut held = new_pending(&s3_state, "k3", "http://up/k3.m3u8", "组", "g", now - 10);
        held.state = PendingState::Held;
        held.guard_scope = GuardScope::Source;
        let mut future = new_pending(
            &s4_state,
            "k4",
            "http://up/k4.m3u8",
            "组",
            "g",
            now + 10_000,
        );
        future.state = PendingState::AwaitingRetry;
        let mut busy_row = new_pending(&s5_state, "k5", "http://up/k5.m3u8", "组", "g", now - 10);
        busy_row.state = PendingState::AwaitingRetry;
        fixture.seed_pending("s1", &[retry]);
        fixture.seed_pending("s2", &[probe_expired]);
        fixture.seed_pending("s3", &[held]);
        fixture.seed_pending("s4", &[future]);
        fixture.seed_pending("s5", &[busy_row]);
        let busy_task = Task::admission_sync(
            SlotKey::Source("s5".into()),
            "s5",
            &s5_state.incarnation,
            s5_state.generation,
            None,
            false,
            now,
        );
        assert_eq!(
            state.quality_queue.enqueue(busy_task.clone(), now),
            EnqueueOutcome::Queued
        );

        let report = scan_due_pending(state, now).expect("扫描");
        assert_eq!(
            report,
            ScanReport {
                retry_sources: 3,
                synthetic_parent: false,
                skipped_busy: 1,
            }
        );
        let snapshot = state.quality_queue.snapshot(now);
        let slot_of = |id: &str| {
            snapshot
                .slots
                .iter()
                .find(|slot| slot.slot == SlotKey::Source(id.to_string()))
                .cloned()
        };
        for id in ["s1", "s2", "s3"] {
            let slot = slot_of(id).unwrap_or_else(|| panic!("{id} 应入队重试"));
            assert_eq!(slot.queued, 1);
            assert_eq!(slot.queued_kinds, vec![TaskKind::AdmissionRetry]);
        }
        assert!(slot_of("s4").is_none(), "未到期行不入队");
        let busy = slot_of("s5").expect("忙槽保留原任务");
        assert_eq!(busy.queued, 1);
        assert_eq!(busy.queued_kinds, vec![TaskKind::AdmissionSync]);
        assert_eq!(
            state
                .quality_queue
                .try_dispatch(now)
                .expect("可派发任务")
                .task
                .kind,
            TaskKind::AdmissionSync,
            "同步任务优先"
        );

        let sync_task = Task::admission_sync(
            SlotKey::Source("s1".into()),
            "s1",
            &s1_state.incarnation,
            s1_state.generation,
            None,
            false,
            now,
        );
        assert_eq!(
            state.quality_queue.enqueue(sync_task, now),
            EnqueueOutcome::Queued,
            "重试键不替换同步准入键"
        );
        let s1_slot = state
            .quality_queue
            .snapshot(now)
            .slots
            .into_iter()
            .find(|slot| slot.slot == SlotKey::Source("s1".into()))
            .expect("s1 槽");
        assert_eq!(s1_slot.queued_kinds.len(), 2);
        assert!(s1_slot.queued_kinds.contains(&TaskKind::AdmissionSync));
        assert!(s1_slot.queued_kinds.contains(&TaskKind::AdmissionRetry));
    }

    #[test]
    fn scan_groups_all_scope_held_into_synthetic_all_parent() {
        let mut config = quality_config();
        for id in ["s1", "s2", "s3"] {
            config.playlist.sources.push(sync_source(id, true));
        }
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        let now = fixture.now;
        let s1_state = fixture.seed_source_state("s1", "inc1", 1);
        let s2_state = fixture.seed_source_state("s2", "inc2", 2);
        let s3_state = fixture.seed_source_state("s3", "inc3", 3);
        for (id, state_row, key) in [
            ("s1", &s1_state, "k1"),
            ("s2", &s2_state, "k2"),
            ("s3", &s3_state, "k3"),
        ] {
            let mut row = new_pending(
                state_row,
                key,
                &format!("http://up/{key}.m3u8"),
                "组",
                "g",
                now - 10,
            );
            row.state = PendingState::Held;
            row.guard_scope = GuardScope::All;
            fixture.seed_pending(id, &[row]);
        }
        state
            .quality_store
            .meta_set("last_run_at", "111")
            .expect("写 last_run_at");
        let busy = Task::admission_sync(
            SlotKey::Source("s3".into()),
            "s3",
            &s3_state.incarnation,
            s3_state.generation,
            None,
            false,
            now,
        );
        state.quality_queue.enqueue(busy, now);

        let report = scan_due_pending(state, now).expect("扫描");
        assert!(report.synthetic_parent);
        assert_eq!(report.retry_sources, 0);
        assert_eq!(report.skipped_busy, 1);
        let parents: Vec<_> = state
            .quality_queue
            .parent_runs(now)
            .into_iter()
            .filter(|parent| parent.kind == ParentKind::SyntheticRetryAll)
            .collect();
        assert_eq!(parents.len(), 1, "只创建一个合成 All 父运行");
        let parent = &parents[0];
        assert_eq!(parent.trigger, super::super::engine::RunTrigger::Schedule);
        assert_eq!(parent.scope, RunScope::All);
        assert_eq!(parent.state, ParentState::Active);
        assert!(!parent.bypass_cache);
        assert!(!parent.include_not_due);
        let children: Vec<SlotKey> = parent
            .children
            .iter()
            .map(|child| child.slot.clone())
            .collect();
        assert_eq!(
            children,
            vec![SlotKey::Source("s1".into()), SlotKey::Source("s2".into())],
            "忙源留待下一轮"
        );
        assert_eq!(
            state
                .quality_store
                .meta_get("last_run_at")
                .expect("读 meta")
                .as_deref(),
            Some("111"),
            "扫描不得写周期 last_run_at"
        );

        let again = scan_due_pending(state, now).expect("再次扫描");
        assert!(!again.synthetic_parent, "已有合成父运行时跳过");
        assert_eq!(
            state
                .quality_queue
                .parent_runs(now)
                .into_iter()
                .filter(|parent| parent.kind == ParentKind::SyntheticRetryAll)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn scan_does_not_duplicate_work_when_sync_task_present() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        let now = fixture.now;
        let s1_state = fixture.seed_source_state("s1", "inc1", 1);
        let mut row = new_pending(&s1_state, "k1", "http://up/k1.m3u8", "组", "g", now - 10);
        row.state = PendingState::AwaitingRetry;
        fixture.seed_pending("s1", &[row]);
        let sync_task = Task::admission_sync(
            SlotKey::Source("s1".into()),
            "s1",
            &s1_state.incarnation,
            s1_state.generation,
            None,
            false,
            now,
        );
        state.quality_queue.enqueue(sync_task.clone(), now);

        let report = scan_due_pending(state, now).expect("扫描");
        assert_eq!(report.retry_sources, 0);
        assert!(!report.synthetic_parent);
        assert_eq!(report.skipped_busy, 1);
        let snapshot = state.quality_queue.snapshot(now);
        assert_eq!(snapshot.queued, 1);
        assert_eq!(
            snapshot.slots[0].queued_kinds,
            vec![TaskKind::AdmissionSync]
        );
        let dispatched = state.quality_queue.try_dispatch(now).expect("派发同步任务");
        assert_eq!(dispatched.task.kind, TaskKind::AdmissionSync);
        assert_eq!(dispatched.task.task_id, sync_task.task_id);
    }

    #[tokio::test]
    async fn startup_recovery_resyncs_only_pending_sources_and_respects_backoff() {
        let server = mock_server(
            &[
                ("a.m3u8", mock_playlist("http://up/a.m3u8")),
                ("b.m3u8", mock_playlist("http://up/b.m3u8")),
            ],
            &[("a.m3u8", 1)],
        )
        .await;
        let mut config = quality_config();
        let mut source_a = sync_source("sA", true);
        source_a.url = format!("{}/a.m3u8", server.base);
        let mut source_b = sync_source("sB", true);
        source_b.url = format!("{}/b.m3u8", server.base);
        config.playlist.sources.push(source_a);
        config.playlist.sources.push(source_b);
        let fixture = Fixture::new(config);
        let now = fixture.now;
        let config = fixture.state.snapshot();
        let backfill =
            startup_backfill(&config, &fixture.state.task_store, now, false).expect("回填");
        assert_eq!(backfill.created_states, 2);
        let a_state = fixture
            .state
            .task_store
            .source_state("sA")
            .expect("查询")
            .expect("sA 状态");
        let pending = new_pending(&a_state, "k-a", "http://up/a.m3u8", "组", "missing", now);
        fixture.seed_pending("sA", &[pending]);
        fixture.state.sources.mark_success("sA");
        assert!(fixture.state.sources.statuses()["sA"].last_try > 0);

        let handle = tokio::spawn(startup_recover(fixture.state.clone()));
        wait_until(|| {
            fixture
                .state
                .task_store
                .source_state("sA")
                .ok()
                .flatten()
                .is_some_and(|row| row.recovery_attempts == 1)
        })
        .await;
        let failed = fixture
            .state
            .task_store
            .source_state("sA")
            .expect("查询")
            .expect("sA 状态");
        let failure_now = crate::schedule::now_epoch();
        assert_eq!(failed.recovery_attempts, 1);
        assert!(
            failed.recovery_next_due >= failure_now + 59
                && failed.recovery_next_due <= failure_now + 61,
            "首次失败按 60 秒退避: {}",
            failed.recovery_next_due
        );
        assert_ne!(failed.resync_due, 0, "失败必须保留 resync_due");
        assert_eq!(
            fixture
                .state
                .task_store
                .pending_for_source("sA")
                .expect("查询")
                .len(),
            1,
            "失败必须保留 pending"
        );
        assert_eq!(server.hits("a.m3u8"), 1, "恢复不受 last_try 与间隔限制");
        assert_eq!(server.hits("b.m3u8"), 0, "无 pending 的源不抓取");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(server.hits("a.m3u8"), 1, "退避未到时不得再次抓取");

        handle.abort();
        let _ = handle.await;
        let mut row = fixture
            .state
            .task_store
            .source_state("sA")
            .expect("查询")
            .expect("sA 状态");
        row.recovery_next_due = crate::schedule::now_epoch() - 1;
        fixture
            .tx(|tx| TaskStore::put_source_state_tx(tx, &row))
            .expect("写入恢复状态");

        startup_recover(fixture.state.clone()).await;
        assert_eq!(server.hits("a.m3u8"), 2, "退避到期后重试成功");
        assert_eq!(server.hits("b.m3u8"), 0);
        let recovered = fixture
            .state
            .task_store
            .source_state("sA")
            .expect("查询")
            .expect("sA 状态");
        assert_eq!(recovered.recovery_attempts, 0);
        assert_eq!(recovered.recovery_next_due, 0);
        assert_eq!(recovered.resync_due, 0);
        assert!(!fixture
            .state
            .task_store
            .pending_for_source("sA")
            .expect("查询")
            .is_empty());
        let snapshot = fixture.state.quality_queue.snapshot(now);
        assert!(snapshot.slots.iter().any(|slot| {
            slot.slot == SlotKey::Source("sA".into())
                && slot.queued_kinds.contains(&TaskKind::AdmissionSync)
        }));
    }

    #[tokio::test]
    async fn restart_reuses_fresh_ledger_without_reprobing_checked_candidates() {
        let server =
            mock_server(&[("list.m3u8", mock_playlist("http://up/media.m3u8"))], &[]).await;
        let mut config = quality_config();
        let mut source = sync_source("s1", true);
        source.url = format!("{}/list.m3u8", server.base);
        config.playlist.sources.push(source);
        let fixture = Fixture::new(config);
        let now = fixture.now;
        let snapshot = fixture.state.snapshot();
        startup_backfill(&snapshot, &fixture.state.task_store, now, false).expect("回填");
        let report = crate::subscription::sync_source(&fixture.state, "s1", false)
            .await
            .expect("首次同步");
        assert!(!report.blocked);
        let rows = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert_eq!(rows.len(), 1);
        let row = rows[0].clone();
        let planned_key = row.planned_key.clone();
        let stored = StoredMeasurement {
            reachable: true,
            probe_error: false,
            error: None,
            http_status: Some(200),
            delay_ms: Some(10),
            speed_mib: Some(5.0),
            width: None,
            height: None,
            bytes: 128,
            complete: true,
        };
        let ledger = LedgerRow {
            source_id: "s1".to_string(),
            incarnation: row.incarnation.clone(),
            candidate_fingerprint: row.candidate_fingerprint.clone(),
            source_key: planned_key.clone(),
            url_hash: url_hash_hex("http://up/media.m3u8"),
            rule_hash: "rule".to_string(),
            probe_fingerprint: "probe".to_string(),
            status: LedgerStatus::Admitted,
            attempts: 0,
            checked_at: now,
            next_check_at: now.saturating_add(6 * 3_600),
            measurement: serde_json::to_string(&stored).expect("序列化测量"),
        };
        fixture
            .tx(|tx| TaskStore::ledger_put_tx(tx, &ledger))
            .expect("写账本");

        // 模拟重启：新的 AppState 共享同一数据库与缓存目录，内存队列为空。
        let state2 = Arc::new(
            AppState::new(
                fixture.dir.join("tvb.db"),
                (*fixture.state.snapshot()).clone(),
                Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("重建状态"),
        );
        let prober = Arc::new(CountingProber::default());
        state2.prober.store(Arc::new(prober.clone()));
        startup_recover(state2.clone()).await;
        assert_eq!(server.hits("list.m3u8"), 2);
        let dispatched = state2
            .quality_queue
            .try_dispatch(crate::schedule::now_epoch())
            .expect("准入任务");
        assert_eq!(dispatched.task.kind, TaskKind::AdmissionSync);
        let report = crate::quality::worker::execute_task(&state2, dispatched).await;
        assert_eq!(
            report.disposition,
            crate::quality::queue::TaskDisposition::Done
        );
        assert_eq!(
            prober.calls.load(Ordering::SeqCst),
            0,
            "新鲜账本复用不得调用 Prober"
        );
        let result = state2
            .quality_store
            .get(&format!("sync:s1:{planned_key}"))
            .expect("查询结果")
            .expect("结果已写入");
        assert_eq!(result.action, "admitted");
        assert!(state2
            .task_store
            .pending_for_source("s1")
            .expect("查询")
            .is_empty());
    }

    #[test]
    fn ledger_prune_respects_retention_and_pending_references() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        let fixture = Fixture::new(config);
        let now = fixture.now;
        let s1_state = fixture.seed_source_state("s1", "inc", 1);
        let mut pending = new_pending(&s1_state, "k1", "http://up/k1.m3u8", "组", "g", now);
        pending.candidate_fingerprint = "fp1".to_string();
        fixture.seed_pending("s1", &[pending]);
        let rows = [
            test_ledger_row("s1", "inc", "fp1", now - 8 * 86_400),
            test_ledger_row("s1", "inc", "fp2", now - 8 * 86_400),
            test_ledger_row("s1", "inc", "fp3", now - 6 * 86_400),
            test_ledger_row("s1", "inc", "fp4", now - 7 * 86_400),
        ];
        fixture
            .tx(|tx| {
                for row in &rows {
                    TaskStore::ledger_put_tx(tx, row)?;
                }
                Ok(())
            })
            .expect("写入账本");

        let report = run_daily_maintenance(&fixture.state, now).expect("每日维护");
        assert_eq!(report.pruned_ledger, 1);
        assert!(fixture
            .state
            .task_store
            .ledger_get("s1", "inc", "fp1")
            .expect("查询")
            .is_some());
        assert!(fixture
            .state
            .task_store
            .ledger_get("s1", "inc", "fp2")
            .expect("查询")
            .is_none());
        assert!(fixture
            .state
            .task_store
            .ledger_get("s1", "inc", "fp3")
            .expect("查询")
            .is_some());
        assert!(fixture
            .state
            .task_store
            .ledger_get("s1", "inc", "fp4")
            .expect("查询")
            .is_some());

        let batch_rows: Vec<LedgerRow> = (5..=11)
            .map(|index| test_ledger_row("s1", "inc", &format!("fp{index}"), now - 9 * 86_400))
            .collect();
        fixture
            .tx(|tx| {
                for row in &batch_rows {
                    TaskStore::ledger_put_tx(tx, row)?;
                }
                Ok(())
            })
            .expect("写入批次账本");
        let cutoff = now - 7 * 86_400;
        let pruned = prune_ledger_batches(&fixture.state.task_store, cutoff, 2).expect("分批裁剪");
        assert_eq!(pruned, 7, "必须循环多批直到删完");

        fixture
            .state
            .commit_quality_config_tx(|_tx, config| {
                config.quality.result_retention_days = 0;
                Ok(((), true))
            })
            .expect("关闭保留期");
        let old = test_ledger_row("s1", "inc", "fp12", now - 10 * 86_400);
        fixture
            .tx(|tx| TaskStore::ledger_put_tx(tx, &old))
            .expect("写入旧账本");
        let report = run_daily_maintenance(&fixture.state, now).expect("维护");
        assert_eq!(report.pruned_ledger, 0, "保留期为 0 时不裁剪");
        assert!(fixture
            .state
            .task_store
            .ledger_get("s1", "inc", "fp12")
            .expect("查询")
            .is_some());
    }

    #[tokio::test]
    async fn crash_after_sync_commit_before_enqueue_recovers_via_resync() {
        let server = mock_server(
            &[
                ("s1.m3u8", mock_playlist("http://up/s1.m3u8")),
                ("s2.m3u8", mock_playlist("http://up/s2.m3u8")),
            ],
            &[],
        )
        .await;
        let mut config = quality_config();
        let mut s1 = sync_source("s1", true);
        s1.url = format!("{}/s1.m3u8", server.base);
        let mut s2 = sync_source("s2", true);
        s2.url = format!("{}/s2.m3u8", server.base);
        config.playlist.sources.push(s1);
        config.playlist.sources.push(s2);
        let fixture = Fixture::new(config);
        let now = fixture.now;
        let snapshot = fixture.state.snapshot();
        startup_backfill(&snapshot, &fixture.state.task_store, now, false).expect("回填");
        let report = crate::subscription::sync_source(&fixture.state, "s1", false)
            .await
            .expect("首次同步");
        assert!(!report.blocked);
        assert_eq!(server.hits("s1.m3u8"), 1);
        assert_eq!(
            fixture
                .state
                .task_store
                .source_state("s1")
                .expect("查询")
                .expect("s1 状态")
                .resync_due,
            0
        );
        assert_eq!(
            fixture
                .state
                .task_store
                .pending_for_source("s1")
                .expect("查询")
                .len(),
            1
        );
        // 立即提交后崩溃：pending 与源状态已落库，内存队列为空。
        let _ = fixture.state.quality_queue.clear_all();
        assert_eq!(fixture.state.quality_queue.snapshot(now).queued, 0);

        startup_recover(fixture.state.clone()).await;
        assert_eq!(server.hits("s1.m3u8"), 2, "有 pending 的源应重新同步");
        assert_eq!(server.hits("s2.m3u8"), 0, "无 pending 的源不抓取");
        let snapshot = fixture.state.quality_queue.snapshot(now);
        assert_eq!(snapshot.queued, 1);
        assert_eq!(snapshot.slots[0].slot, SlotKey::Source("s1".into()));
        assert_eq!(
            snapshot.slots[0].queued_kinds,
            vec![TaskKind::AdmissionSync]
        );
        let s1_state = fixture
            .state
            .task_store
            .source_state("s1")
            .expect("查询")
            .expect("s1 状态");
        assert_eq!(s1_state.resync_due, 0);
        assert_eq!(s1_state.recovery_attempts, 0);
        assert_eq!(s1_state.recovery_next_due, 0);
        let s2_state = fixture
            .state
            .task_store
            .source_state("s2")
            .expect("查询")
            .expect("s2 状态");
        assert_eq!(s2_state.generation, 1);
        assert_eq!(s2_state.resync_due, 0);
    }

    #[test]
    fn startup_normalizes_stale_gate_phase() {
        let mut config = quality_config();
        for id in ["s1", "s2", "s3", "s4", "s6"] {
            config.playlist.sources.push(sync_source(id, true));
        }
        let fixture = Fixture::new(config);
        let state = &fixture.state;
        let now = fixture.now;
        let s1_state = fixture.seed_source_state("s1", "inc1", 1);
        let s6_state = fixture.seed_source_state("s6", "inc6", 1);
        fixture.seed_pending(
            "s1",
            &[new_pending(
                &s1_state,
                "k1",
                "http://up/k1.m3u8",
                "组",
                "g",
                now,
            )],
        );
        fixture.seed_pending(
            "s6",
            &[new_pending(
                &s6_state,
                "k6",
                "http://up/k6.m3u8",
                "组",
                "g",
                now,
            )],
        );
        state.sources.set_gate_phase("s1", "gating", now);
        state.sources.set_gate_phase("s2", "queued", now);
        state.sources.set_gate_phase("s3", "paused", now);
        state.sources.update_status("s3", |status| {
            status.gate_paused = true;
            status.gate_pause_reason = "guard".to_string();
        });
        state.sources.set_gate_phase("s4", "cancelled", now);
        let config = state.snapshot();
        crate::source_cache::normalize_gate_phase_at_startup(
            &config,
            &state.task_store,
            &state.sources,
        );
        let statuses = state.sources.statuses();
        assert_eq!(
            statuses["s1"].gate_phase, "queued",
            "有 pending 应归一为 queued"
        );
        assert_eq!(
            statuses["s6"].gate_phase, "queued",
            "缺少状态条目的 pending 源也应归一"
        );
        assert!(
            matches!(statuses["s2"].gate_phase.as_str(), "" | "done"),
            "无 pending 的残留 queued 应清除或 done: {}",
            statuses["s2"].gate_phase
        );
        assert!(
            matches!(statuses["s3"].gate_phase.as_str(), "" | "done"),
            "无 pending 的残留 paused 应清除或 done: {}",
            statuses["s3"].gate_phase
        );
        assert!(!statuses["s3"].gate_paused, "归一化必须清除暂停标记");
        assert_eq!(statuses["s4"].gate_phase, "cancelled", "终态保持不变");
    }

    #[tokio::test]
    async fn startup_recovery_flushes_when_quality_disabled() {
        let mut config = quality_config();
        config.quality.enabled = false;
        config.playlist.sources.push(sync_source("s1", true));
        let fixture = Fixture::new(config);
        let now = fixture.now;
        let snapshot = fixture.state.snapshot();
        startup_backfill(&snapshot, &fixture.state.task_store, now, false).expect("回填");
        let s1_state = fixture
            .state
            .task_store
            .source_state("s1")
            .expect("查询")
            .expect("s1 状态");
        fixture.seed_pending(
            "s1",
            &[new_pending(
                &s1_state,
                "k1",
                "http://up/k1.m3u8",
                "目标组",
                "",
                now,
            )],
        );

        startup_recover(fixture.state.clone()).await;
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询")
            .is_empty());
        let result = fixture
            .state
            .quality_store
            .get("sync:s1:k1")
            .expect("查询")
            .expect("flush 结果");
        assert_eq!(result.action, "admitted");
        assert!(!result.cached);
        assert_eq!(result.source_generation, 1);
        let snapshot = fixture.state.snapshot();
        assert!(snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .any(|channel| channel.source_id == "s1" && channel.source_key == "k1"));
        assert_eq!(
            fixture.state.quality_queue.snapshot(now).queued,
            0,
            "flush 不探测也不入队"
        );
    }

    #[tokio::test]
    async fn startup_recovery_flushes_all_exempt_candidates() {
        let mut config = quality_config();
        let mut source = sync_source("s1", true);
        source.quality_groups.insert("免检组".into(), false);
        config.playlist.sources.push(source);
        let fixture = Fixture::new(config);
        let now = fixture.now;
        let snapshot = fixture.state.snapshot();
        startup_backfill(&snapshot, &fixture.state.task_store, now, false).expect("回填");
        let s1_state = fixture
            .state
            .task_store
            .source_state("s1")
            .expect("查询")
            .expect("s1 状态");
        fixture.seed_pending(
            "s1",
            &[new_pending(
                &s1_state,
                "k1",
                "http://up/k1.m3u8",
                "免检组",
                "",
                now,
            )],
        );

        startup_recover(fixture.state.clone()).await;
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询")
            .is_empty());
        assert!(fixture
            .state
            .quality_store
            .get("sync:s1:k1")
            .expect("查询")
            .is_some());
        assert!(fixture
            .state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .any(|channel| channel.source_id == "s1" && channel.source_key == "k1"));
        assert_eq!(
            fixture
                .state
                .task_store
                .source_state("s1")
                .expect("查询")
                .expect("s1 状态")
                .resync_due,
            0
        );
    }

    #[test]
    fn maintenance_cleans_orphan_pending_and_recovery_markers() {
        let mut config = quality_config();
        config.playlist.sources.push(sync_source("s1", true));
        config.playlist.sources.push(sync_source("s2", false));
        let fixture = Fixture::new(config);
        let now = fixture.now;
        let s1_state = fixture.seed_source_state("s1", "inc1", 1);
        let s2_state = fixture.seed_source_state("s2", "inc2", 1);
        let mut valid = new_pending(&s1_state, "k1", "http://up/k1.m3u8", "组", "g", now);
        valid.candidate_fingerprint = "fp-valid".into();
        fixture.seed_pending("s1", &[valid]);
        fixture.seed_pending(
            "s2",
            &[new_pending(
                &s2_state,
                "k2",
                "http://up/k2.m3u8",
                "组",
                "g",
                now,
            )],
        );
        fixture.seed_pending(
            "ghost",
            &[new_pending(
                &fake_source_state("ghost"),
                "kg",
                "http://up/kg.m3u8",
                "组",
                "g",
                now,
            )],
        );
        let mut ghost_state = fake_source_state("ghost");
        ghost_state.recovery_attempts = 3;
        ghost_state.recovery_next_due = now + 60;
        ghost_state.resync_due = now;
        let mut disabled_state = s2_state.clone();
        disabled_state.recovery_attempts = 2;
        disabled_state.recovery_next_due = now + 120;
        disabled_state.resync_due = now;
        let ghost_ledger = test_ledger_row("ghost", &ghost_state.incarnation, "fpg", now);
        let disabled_ledger = test_ledger_row("s2", &disabled_state.incarnation, "fp2", now);
        fixture
            .tx(|tx| {
                TaskStore::put_source_state_tx(tx, &ghost_state)?;
                TaskStore::put_source_state_tx(tx, &disabled_state)?;
                TaskStore::ledger_put_tx(tx, &ghost_ledger)?;
                TaskStore::ledger_put_tx(tx, &disabled_ledger)
            })
            .expect("准备数据");

        let report = run_daily_maintenance(&fixture.state, now).expect("维护");
        assert_eq!(report.cleaned_sources, 2);
        assert_eq!(report.removed_pending, 2);
        assert!(fixture
            .state
            .task_store
            .pending_for_source("ghost")
            .expect("查询")
            .is_empty());
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s2")
            .expect("查询")
            .is_empty());
        assert_eq!(
            fixture
                .state
                .task_store
                .pending_for_source("s1")
                .expect("查询")
                .len(),
            1,
            "有效源 pending 保留"
        );
        let ghost_after = fixture
            .state
            .task_store
            .source_state("ghost")
            .expect("查询")
            .expect("ghost 状态");
        assert_eq!(ghost_after.recovery_attempts, 0);
        assert_eq!(ghost_after.recovery_next_due, 0);
        assert_eq!(ghost_after.resync_due, 0);
        let s2_after = fixture
            .state
            .task_store
            .source_state("s2")
            .expect("查询")
            .expect("s2 状态");
        assert_eq!(s2_after.recovery_attempts, 0);
        assert_eq!(s2_after.recovery_next_due, 0);
        assert_eq!(s2_after.resync_due, 0);
        assert!(fixture
            .state
            .task_store
            .ledger_get("ghost", &ghost_state.incarnation, "fpg")
            .expect("查询")
            .is_none());
        assert!(fixture
            .state
            .task_store
            .ledger_get("s2", &s2_after.incarnation, "fp2")
            .expect("查询")
            .is_none());
    }

    #[tokio::test]
    async fn startup_recovery_does_not_flush_url_change_with_channel_participate_override() {
        let server = mock_server(
            &[(
                "list.m3u8",
                "#EXTM3U\n#EXTINF:-1 tvg-id=\"a\" group-title=\"免检组\",c1\nhttp://up/new.m3u8\n"
                    .to_string(),
            )],
            &[],
        )
        .await;
        let mut config = quality_config();
        let mut source = sync_source("s1", true);
        source.url = format!("{}/list.m3u8", server.base);
        source.quality_groups.insert("免检组".into(), false);
        config.playlist.sources.push(source);
        let mut existing = channel("c1", "s1", "k-old", "http://up/old.m3u8");
        existing.quality = Some(QualityOverride {
            enabled: Some(true),
            ..QualityOverride::default()
        });
        config.groups.push(Group {
            id: "g1".into(),
            name: "免检组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            source_group: "免检组".into(),
            channels: vec![existing],
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        let now = fixture.now;
        let snapshot = fixture.state.snapshot();
        startup_backfill(&snapshot, &fixture.state.task_store, now, false).expect("回填");
        let s1_state = fixture
            .state
            .task_store
            .source_state("s1")
            .expect("查询")
            .expect("s1 状态");
        fixture.seed_pending(
            "s1",
            &[url_change_pending(
                &s1_state,
                "g1",
                "c1",
                "k-old",
                "http://up/old.m3u8",
                "k-new",
                "http://up/new.m3u8",
                "免检组",
                "g1",
                now,
            )],
        );
        let config = fixture.state.snapshot();
        let source = config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == "s1")
            .expect("s1 配置");
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert!(
            !pending_row_exempt(&config, source, &pending[0]),
            "频道级 Participate 覆盖优先于源分组免检"
        );

        startup_recover(fixture.state.clone()).await;
        assert_eq!(
            server.hits("list.m3u8"),
            1,
            "非免检 URL 变化必须重新同步而非无探测 flush"
        );
        assert!(
            fixture
                .state
                .quality_store
                .get("sync:s1:k-new")
                .expect("查询结果")
                .is_none(),
            "不得直接 flush 准入"
        );
    }

    #[tokio::test]
    async fn startup_recovery_flushes_exempt_url_change_without_probe() {
        let server = mock_server(&[("list.m3u8", mock_playlist("http://up/new.m3u8"))], &[]).await;
        let mut config = quality_config();
        let mut source = sync_source("s1", true);
        source.url = format!("{}/list.m3u8", server.base);
        config.playlist.sources.push(source);
        let mut existing = channel("c1", "s1", "k-old", "http://up/old.m3u8");
        existing.quality = Some(QualityOverride {
            enabled: Some(false),
            ..QualityOverride::default()
        });
        config.groups.push(Group {
            id: "g1".into(),
            name: "免检组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            source_group: "免检组".into(),
            channels: vec![existing],
            ..Group::default()
        });
        let fixture = Fixture::new(config);
        let now = fixture.now;
        let snapshot = fixture.state.snapshot();
        startup_backfill(&snapshot, &fixture.state.task_store, now, false).expect("回填");
        let s1_state = fixture
            .state
            .task_store
            .source_state("s1")
            .expect("查询")
            .expect("s1 状态");
        fixture.seed_pending(
            "s1",
            &[url_change_pending(
                &s1_state,
                "g1",
                "c1",
                "k-old",
                "http://up/old.m3u8",
                "k-new",
                "http://up/new.m3u8",
                "免检组",
                "g1",
                now,
            )],
        );
        let config = fixture.state.snapshot();
        let source = config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == "s1")
            .expect("s1 配置");
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert!(
            pending_row_exempt(&config, source, &pending[0]),
            "频道级免检的 URL 变化 pending 应无探测 flush"
        );

        startup_recover(fixture.state.clone()).await;
        assert_eq!(server.hits("list.m3u8"), 0, "免检 URL 变化不应抓取或探测");
        assert!(fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询")
            .is_empty());
        let snapshot = fixture.state.snapshot();
        let channel = snapshot
            .group("g1")
            .and_then(|group| group.channels.iter().find(|channel| channel.id == "c1"))
            .expect("频道保留");
        assert_eq!(channel.url, "http://up/new.m3u8");
        assert_eq!(channel.source_key, "k-new");
        let result = fixture
            .state
            .quality_store
            .get("sync:s1:k-new")
            .expect("查询")
            .expect("flush 结果");
        assert_eq!(result.action, "admitted");
        assert!(!result.cached);
    }
}

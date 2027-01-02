//! 定时订阅：抓取 M3U，把条目物化进 `config.groups`。
//!
//! 导出的内容与手工内容共存。同步只改 `source_id` 指向本源的分组与频道。
//! 手工分组与手工频道永不删除。
//!
//! 流程：抓取 → 选择 → 生成计划 → 保护检查 → 一次写入 → 记录状态。

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    config::model::{Channel, Config, Group, PlaylistCfg, PlaylistSource, QualityOverride},
    m3u::{self, Entry},
    quality::{
        admission::url_hash_hex,
        gate::{filter_plan, select_targets, GateOutcome},
        identity::{self, PendingKind, PENDING_PAYLOAD_VERSION},
        queue::{SlotKey, Task},
        store::QualityResult,
        task_store::{
            GuardScope, NewPending, PendingPayload, PendingRow, PendingState, SourceState,
            TaskStore, LEASE_SECS,
        },
    },
    state::AppState,
    subs::{self, PreviewSource, SourceStatus},
};

/// M3U 正文上限。
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// 计划中的一个分组。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedGroup {
    /// 上游原分组名（合并组取第一个上游分组）。
    pub original: String,
    /// 分组身份。合并组为 `merge:<目标名>`，`merge_into` 为 `gid:<id>`，
    /// 其余为 `group:<上游分组>`。
    pub target: String,
    /// 显示名，含源前缀。
    pub name: String,
    /// `merge_into` 指定的已有分组 id；空值表示按源独立建组。
    pub merge_id: String,
    pub count: usize,
    /// 现有目标分组的质量覆盖。新分组为 `None`。
    pub quality: Option<QualityOverride>,
}

/// 计划中的一个频道。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedChannel {
    pub key: String,
    pub id_base: String,
    pub name: String,
    /// 上游显示名。名称规则与 EPG 匹配的基线。
    pub source_name: String,
    /// 规则定位键。
    pub rule_key: String,
    /// 是否从输出播放列表/EPG 隐藏。频道仍是计划成员。
    pub output_hidden: bool,
    /// 命中的全局频道匹配规则 id。空表示不是规则命中。
    #[serde(default)]
    pub match_rule: String,
    pub url: String,
    /// 上游原分组名。写入 `group_title`，用于显示。
    pub source_group: String,
    /// 目标分组身份，与 [`PlannedGroup::target`] 对应。
    pub target: String,
    pub tvg_id: Option<String>,
    pub tvg_name: Option<String>,
    pub tvg_logo: Option<String>,
    pub headers: Vec<Value>,
    pub dash: bool,
}

impl Plan {
    /// 只保留指定稳定键的频道，并重建分组计数。
    pub fn retain_keys(&self, keep: &HashSet<String>) -> Plan {
        let channels: Vec<PlannedChannel> = self
            .channels
            .iter()
            .filter(|channel| keep.contains(&channel.key))
            .cloned()
            .collect();
        let groups = self
            .groups
            .iter()
            .filter_map(|group| {
                let count = channels
                    .iter()
                    .filter(|channel| channel.target == group.target)
                    .count();
                (count > 0).then(|| PlannedGroup {
                    count,
                    ..group.clone()
                })
            })
            .collect();
        Plan {
            channels,
            groups,
            duplicates: self.duplicates,
            trace: self.trace.clone(),
        }
    }
}

/// 一次同步的计划。
#[derive(Debug, Clone)]
pub struct Plan {
    pub channels: Vec<PlannedChannel>,
    pub groups: Vec<PlannedGroup>,
    pub duplicates: usize,
    pub trace: subs::Trace,
}

/// 应用结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyStats {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub skipped_removals: usize,
    pub groups_created: usize,
    pub groups_removed: usize,
    pub channels: usize,
    pub groups: usize,
    /// 同步键迁移：`(旧 source_key, 新 source_key)`。结果行需要跟着迁移。
    pub migrations: Vec<(String, String)>,
    /// 应用后本源的频道位置：`(source_key, gid, cid, 分组名)`。
    pub locations: Vec<(String, String, String, String)>,
}

/// 同步保持的现有频道身份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldIdentity {
    pub gid: String,
    pub cid: String,
    pub key: String,
}

/// 本次立即应用需要保持的现有频道与延迟候选计划键。
#[derive(Debug, Clone, Default)]
pub struct HoldSet {
    pub existing: Vec<HoldIdentity>,
    pub planned_keys: HashSet<String>,
}

impl HoldSet {
    /// 现有频道身份（gid、cid、源键）是否在保持集合内。
    pub fn contains_existing(&self, gid: &str, cid: &str, key: &str) -> bool {
        self.existing
            .iter()
            .any(|item| item.gid == gid && item.cid == cid && item.key == key)
    }

    /// 计划键是否为延迟候选。
    pub fn holds_planned(&self, key: &str) -> bool {
        self.planned_keys.contains(key)
    }
}

/// 替换映射指向的旧频道。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingChannelRef {
    pub gid: String,
    pub cid: String,
    pub source_key: String,
    pub url_hash: String,
}

/// 延迟新候选与旧频道的替换关系。
#[derive(Debug, Clone, Default)]
pub struct ReplacementMap {
    /// 计划键 -> 旧频道。
    pub url_changes: HashMap<String, ExistingChannelRef>,
    /// 歧义时不立即移出的旧 `source_key`。
    pub protected_existing: HashSet<String>,
}

/// 定向应用的写回结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppliedTargets {
    pub applied: bool,
    pub gid: String,
    pub cid: String,
    pub new_key: String,
    /// `(旧 source_key, 新 source_key)`。
    pub migrations: Vec<(String, String)>,
    /// 未应用原因。空表示没有额外说明。
    pub reason: String,
}

/// 预检差异。只读，不写配置。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Diff {
    pub add: usize,
    pub update: usize,
    pub remove: usize,
    pub groups_add: usize,
    pub groups_remove: usize,
    pub groups_rename: usize,
    pub skipped_duplicates: usize,
}

/// 一次同步的结果。
#[derive(Debug, Clone, Default)]
pub struct SyncReport {
    pub blocked: bool,
    pub stats: ApplyStats,
    pub shrink_permille: u64,
    pub gate_paused: bool,
    pub gate_admitted: usize,
    pub gate_rejected: usize,
    pub gate_removed: usize,
    pub gate_truncated: bool,
}

/// 队列同步的分割输入。
///
/// `plan` 为待分割的完整计划；`plan_hash` 为当前配置的源级规划指纹。
#[derive(Debug, Clone)]
pub struct SplitContext<'a> {
    pub config: &'a Config,
    pub source: &'a PlaylistSource,
    pub plan: &'a Plan,
    pub state: &'a SourceState,
    pub plan_hash: &'a str,
    pub ffprobe_ready: bool,
    pub now: i64,
}

/// 队列同步的分割结果。
#[derive(Debug, Clone)]
pub struct SplitOutcome {
    pub plan: Plan,
    pub hold: HoldSet,
    pub pending: Vec<NewPending>,
    /// 由 `sync_commit` 在事务内与旧 pending 行比较后回填。
    pub pending_changed: bool,
    pub replacements: ReplacementMap,
}

/// 由源配置生成预检参数。
pub fn preview_source(config: &Config, source: &PlaylistSource) -> PreviewSource {
    PreviewSource {
        group_map: source.group_map.clone(),
        group_mode: source.group_mode.clone(),
        merge_group: source.merge_group.clone(),
        merge_into: source.merge_into.clone(),
        merge_new: source.merge_new.clone(),
        unlisted_groups: source.unlisted_groups.clone(),
        include: source.include.clone(),
        exclude: source.exclude.clone(),
        group_include: source.group_include.clone(),
        name_rules: source.name_rules.clone(),
        global_name_rules: Vec::new(),
        channel_overrides: source.channel_overrides.clone(),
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
        source_id: source.id.clone(),
        source_mode: source.mode.clone(),
        source_enabled: source.enabled,
        global_group_matches: config.playlist.group_matches.clone(),
        fixed_keys: config
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .filter(|channel| channel.source_id == source.id && !channel.sync_follow)
            .map(crate::naming::channel_rule_key)
            .collect(),
    }
}

/// 分组身份：`merge_into` 的 id 优先，其次 `merge_new` 的新组名，
/// 再其次 merge 模式的目标名，最后原分组名。
///
/// 合并组的多个上游分组必须指向同一身份，否则会建成多个同名分组。
fn group_target(
    source: &PlaylistSource,
    original: &str,
    merge_id: &str,
    merge_new: &str,
) -> String {
    if !merge_id.is_empty() {
        return format!("gid:{merge_id}");
    }
    if !merge_new.is_empty() {
        return format!("new:{merge_new}");
    }
    let merge = source.merge_group.trim();
    if source.group_mode.trim() == "merge" && !merge.is_empty() {
        return format!("merge:{merge}");
    }
    format!("group:{original}")
}

/// 同步写入的显示名基线。管理员改名后，该值保持不变。
const SYNC_NAME_KEY: &str = "sync_name";
/// 同步分组的目标身份，用于合并组在后续同步中重新匹配。
const SYNC_TARGET_KEY: &str = "sync_target";

fn sync_marker<'a>(group: &'a Group, key: &str) -> &'a str {
    group.extra.get(key).and_then(Value::as_str).unwrap_or("")
}

/// 读取同步分组的目标身份标记。无标记时返回空串。
pub(crate) fn sync_target_marker(group: &Group) -> &str {
    sync_marker(group, SYNC_TARGET_KEY)
}

/// 已清理控制字符的源分组前缀。
pub(crate) fn source_group_prefix(source: &PlaylistSource) -> String {
    prefix_for(source)
}

fn set_sync_marker(group: &mut Group, key: &str, value: &str) {
    group
        .extra
        .insert(key.to_string(), Value::String(value.to_string()));
}

fn clear_sync_markers(group: &mut Group) {
    group.extra.remove(SYNC_NAME_KEY);
    group.extra.remove(SYNC_TARGET_KEY);
}

/// 生成同步计划。纯函数：不抓取、不写配置。
pub fn plan(config: &Config, source: &PlaylistSource, entries: &[Entry]) -> Plan {
    let selection = subs::select_entries(
        entries,
        &preview_source(config, source),
        &config.playlist.global_exclude,
    );
    let resolver = crate::naming::Resolver::new(source, &config.playlist.name_rules);
    let rule_active = !resolver.is_empty();

    // 其他来源（含手工）已占用的地址。隐藏频道不占用地址，
    // 避免它压掉其他源的可见副本。
    let output_index = crate::naming::OutputIndex::new(config);
    let mut external_urls: HashSet<&str> = HashSet::new();
    for group in &config.groups {
        for channel in &group.channels {
            if channel.source_id != source.id
                && !channel.url.trim().is_empty()
                && !output_index.hidden(channel)
            {
                external_urls.insert(channel.url.trim());
            }
        }
    }

    // 可见成员的地址集合。隐藏成员与可见成员同址时让可见成员优先。
    let visible_urls: HashSet<&str> = selection
        .kept
        .iter()
        .filter(|item| !item.output_hidden)
        .map(|item| item.entry.url.trim())
        .filter(|url| !url.is_empty())
        .collect();

    let prefix = prefix_for(source);
    let mut channels: Vec<PlannedChannel> = Vec::new();
    let mut groups: Vec<PlannedGroup> = Vec::new();
    let mut duplicates = 0usize;

    // 先过滤，再分配键：同基键的条目需要知道整组的数量。
    let mut accepted: Vec<&subs::Selected<'_>> = Vec::new();
    let mut seen_urls: HashSet<String> = HashSet::new();
    for item in &selection.kept {
        let url = item.entry.url.trim();
        if url.is_empty() || external_urls.contains(url) {
            duplicates += 1;
            continue;
        }
        if item.output_hidden && visible_urls.contains(url) {
            duplicates += 1;
            continue;
        }
        if !seen_urls.insert(url.to_string()) {
            duplicates += 1;
            continue;
        }
        accepted.push(item);
    }
    let mut base_counts: HashMap<String, usize> = HashMap::new();
    for item in &accepted {
        *base_counts
            .entry(stable_key(item.entry, &item.original))
            .or_insert(0) += 1;
    }
    let mut used_keys: HashSet<String> = HashSet::new();

    for item in accepted {
        let url = item.entry.url.trim().to_string();
        let base_key = stable_key(item.entry, &item.original);
        // 重复键按 URL 派生后缀：与上游顺序无关，重排或删除同组条目
        // 都不会互换身份。
        let duplicate = base_counts.get(&base_key).copied().unwrap_or(0) > 1;
        let mut key = if duplicate {
            format!("{base_key}#{}", key_suffix(&url))
        } else {
            base_key.clone()
        };
        let mut attempt = 1;
        while !used_keys.insert(key.clone()) {
            attempt += 1;
            key = format!("{base_key}#{}-{attempt}", key_suffix(&url));
        }

        let group_merge_id = source
            .merge_into
            .get(&item.original)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_default();
        // 已有组优先。同一上游分组只认一个显式目标。
        let group_merge_new = if group_merge_id.is_empty() {
            source
                .merge_new
                .get(&item.original)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let group_identity =
            group_target(source, &item.original, &group_merge_id, &group_merge_new);
        let group_display = if group_merge_new.is_empty() {
            item.group.clone()
        } else {
            group_merge_new.clone()
        };
        let (merge_id, target, display_group) = match &item.channel_target {
            Some(channel) if channel.mode == "existing" => {
                let id = channel.value.clone();
                let display = if channel.display == "（目标分组已删除）" {
                    item.original.clone()
                } else {
                    channel.display.clone()
                };
                (id.clone(), format!("gid:{id}"), display)
            }
            Some(channel) if channel.mode == "new" => {
                let name = channel.value.clone();
                (String::new(), format!("new:{name}"), name)
            }
            Some(channel) if channel.mode == "map" && !channel.inherit_group_target => {
                let name = channel.value.clone();
                (
                    String::new(),
                    format!("cmap:{}\u{1f}{name}", item.original),
                    name,
                )
            }
            _ => match &item.global_match {
                Some(hit) => (
                    hit.target_group.clone(),
                    format!("mgid:{}", hit.target_group),
                    hit.target_name.clone(),
                ),
                None => (group_merge_id, group_identity, group_display),
            },
        };
        let name = if target.starts_with("mgid:") {
            display_group.clone()
        } else {
            format!("{prefix}{display_group}")
        };
        match groups.iter_mut().find(|group| group.target == target) {
            Some(group) => group.count += 1,
            None => groups.push(PlannedGroup {
                original: item.original.clone(),
                target: target.clone(),
                name,
                merge_id,
                count: 1,
                quality: None,
            }),
        }

        let dash = crate::config::model::is_dash_url(&url);
        let source_name = display_name(item.entry);
        let (name, rule_key) = if rule_active {
            let resolution = resolver.resolve_entry(item.entry, &item.original);
            let name = if resolution.name.trim().is_empty() {
                source_name.clone()
            } else {
                resolution.name
            };
            (name, resolution.key)
        } else {
            (
                source_name.clone(),
                crate::naming::rule_key(item.entry, &item.original),
            )
        };
        channels.push(PlannedChannel {
            id_base: channel_id_base(item.entry, &base_key),
            key,
            name,
            source_name,
            rule_key,
            output_hidden: item.output_hidden,
            match_rule: item
                .global_match
                .as_ref()
                .map(|hit| hit.rule_id.clone())
                .unwrap_or_default(),
            url,
            source_group: item.original.clone(),
            target,
            tvg_id: trim_opt(item.entry.tvg_id.as_deref()),
            tvg_name: trim_opt(item.entry.tvg_name.as_deref()),
            tvg_logo: trim_opt(item.entry.tvg_logo.as_deref()),
            headers: entry_headers(item.entry),
            dash,
        });
    }

    for group in &mut groups {
        if let Some(index) = find_target_group(&config.groups, source, group) {
            group.quality = config.groups[index].quality.clone();
        }
    }

    Plan {
        channels,
        groups,
        duplicates,
        trace: selection.trace,
    }
}

/// 查找计划分组对应的现有分组。`apply` 与 `plan` 共用同一套匹配。
pub(crate) fn find_target_group(
    groups: &[Group],
    source: &PlaylistSource,
    planned: &PlannedGroup,
) -> Option<usize> {
    // 全局匹配目标只按手工分组 id 精确查找，禁止标记回退。
    if planned.target.starts_with("mgid:") {
        let id = planned.merge_id.trim();
        if id.is_empty() {
            return None;
        }
        return groups
            .iter()
            .position(|group| group.id == id && group.origin != "sync");
    }
    let explicit = !planned.merge_id.is_empty();
    if explicit {
        let by_id = groups.iter().position(|g| g.id == planned.merge_id);
        return by_id.or_else(|| {
            groups.iter().position(|group| {
                group.origin == "sync"
                    && group.source_id == source.id
                    && sync_marker(group, SYNC_TARGET_KEY) == planned.target
            })
        });
    }
    if planned.target.starts_with("new:") {
        // 新组身份只认标记。首次同步不复用按 source_group 匹配的分组，
        // 否则频道留在原位，合并后的顺序不再按上游条目。
        return groups.iter().position(|group| {
            group.origin == "sync"
                && group.source_id == source.id
                && sync_marker(group, SYNC_TARGET_KEY) == planned.target
        });
    }
    // 按身份标记找，避免同名分组抢先命中导致分组 ID 漂移。
    groups.iter().position(|group| {
        group.origin == "sync"
            && group.source_id == source.id
            && sync_marker(group, SYNC_TARGET_KEY) == planned.target
    })
}

/// 解析或创建目标分组。全量 `apply` 与定向 helper 共用。
///
/// 返回分组 id 与是否新建。显式目标保留名称与设置，不写同步标记。
fn ensure_target_group(
    groups: &mut Vec<Group>,
    source: &PlaylistSource,
    playlist: &PlaylistCfg,
    planned: &PlannedGroup,
    dash: bool,
) -> (String, bool) {
    let name = planned.name.clone();
    let explicit = !planned.merge_id.is_empty();
    match find_target_group(groups, source, planned) {
        Some(idx) => {
            if !explicit {
                // 配置改名只作用于未被管理员改过名的分组。
                let baseline = sync_marker(&groups[idx], SYNC_NAME_KEY).to_string();
                if groups[idx].name == baseline && groups[idx].name != name {
                    groups[idx].name = name.clone();
                    set_sync_marker(&mut groups[idx], SYNC_NAME_KEY, &name);
                }
                set_sync_marker(&mut groups[idx], SYNC_TARGET_KEY, &planned.target);
            }
            (groups[idx].id.clone(), false)
        }
        None => {
            if planned.target.starts_with("mgid:") {
                return (String::new(), false);
            }
            let mut group = Group {
                id: unique_group_id(groups, &name),
                name,
                mode: mode_for(source, dash),
                access: "public".into(),
                format: format_for(source, dash),
                origin: "sync".into(),
                source_id: source.id.clone(),
                source_group: planned.original.clone(),
                ..Group::default()
            };
            let id = group.id.clone();
            let display = group.name.clone();
            set_sync_marker(&mut group, SYNC_NAME_KEY, &display);
            set_sync_marker(&mut group, SYNC_TARGET_KEY, &planned.target);
            let position = position_for(source, playlist);
            let at = if position == "top" {
                groups
                    .iter()
                    .position(|group| group.origin != "sync")
                    .unwrap_or(groups.len())
            } else {
                groups.len()
            };
            groups.insert(at, group);
            (id, true)
        }
    }
}

/// 改写频道同步键。返回真实发生的迁移。
fn migrate_source_key(channel: &mut Channel, new_key: &str) -> Option<(String, String)> {
    let old_key = std::mem::replace(&mut channel.source_key, new_key.to_string());
    (old_key != new_key).then(|| (old_key, new_key.to_string()))
}

/// 从各分组移出匹配的源频道。保持原相对顺序。
fn detach_source_channels(
    groups: &mut [Group],
    source_id: &str,
    keys: &HashSet<String>,
) -> Vec<Channel> {
    let mut moved = Vec::new();
    for group in groups {
        let mut kept = Vec::with_capacity(group.channels.len());
        for channel in group.channels.drain(..) {
            if channel.source_id == source_id && keys.contains(&channel.source_key) {
                moved.push(channel);
            } else {
                kept.push(channel);
            }
        }
        group.channels = kept;
    }
    moved
}

/// 把移动后的频道写入目标分组。保留原 id，并更新上游字段。
fn place_moved_channel(
    groups: &mut [Group],
    source: &PlaylistSource,
    gidx: usize,
    mut channel: Channel,
    planned: &PlannedChannel,
) -> String {
    update_fields(source, &mut channel, planned);
    // 保留原 id：公开播放地址与录制引用都以它为准。
    let base = if channel.id.trim().is_empty() {
        planned.id_base.clone()
    } else {
        channel.id.clone()
    };
    channel.id = unique_channel_id(&groups[gidx], &base);
    let id = channel.id.clone();
    groups[gidx].channels.push(channel);
    id
}

/// 分组是否含 hold 现有频道。
fn group_has_held_channel(group: &Group, hold: &HoldSet) -> bool {
    group
        .channels
        .iter()
        .any(|channel| hold.contains_existing(&group.id, &channel.id, &channel.source_key))
}

/// 同步空组是否可删除。hold 频道、hold 目标与 pending 保留目标均不可删。
///
/// `target` 为 `Some` 时只匹配该目标；为 `None` 时由 hold 目标集合决定。
fn is_removable_empty_sync_group(
    group: &Group,
    source_id: &str,
    target: Option<&str>,
    hold: &HoldSet,
    held_targets: &HashSet<String>,
) -> bool {
    if group.origin != "sync" || group.source_id != source_id || !group.channels.is_empty() {
        return false;
    }
    let marker = sync_marker(group, SYNC_TARGET_KEY);
    if let Some(target) = target {
        if target.is_empty() || marker != target {
            return false;
        }
    }
    if group_has_held_channel(group, hold) || held_targets.contains(marker) {
        return false;
    }
    true
}

/// 配对到固定频道的计划频道键。创建目标组与预检差异共用。
fn fixed_planned_keys(groups: &[Group], source: &PlaylistSource, plan: &Plan) -> HashSet<String> {
    let mut refs: Vec<ExistingRef<'_>> = Vec::new();
    let mut fixed: Vec<bool> = Vec::new();
    for group in groups {
        for channel in &group.channels {
            if channel.source_id != source.id || channel.source_key.is_empty() {
                continue;
            }
            refs.push(ExistingRef {
                key: &channel.source_key,
                name: &channel.name,
                url: &channel.url,
            });
            fixed.push(!channel.sync_follow);
        }
    }
    let pairs = pair_channels(&refs, plan);
    let mut keys = HashSet::new();
    for (slot, pair) in pairs.iter().enumerate() {
        if !fixed[slot] {
            continue;
        }
        if let Some(index) = pair {
            keys.insert(plan.channels[*index].key.clone());
        }
    }
    keys
}

/// 当前分组是否已是计划目标分组。
fn group_matches_planned_target(
    group: &Group,
    source: &PlaylistSource,
    planned: &PlannedGroup,
) -> bool {
    if !planned.merge_id.is_empty() {
        return group.id == planned.merge_id;
    }
    let marker = sync_marker(group, SYNC_TARGET_KEY);
    if !marker.is_empty() {
        return marker == planned.target;
    }
    planned.target.starts_with("group:")
        && group.origin == "sync"
        && group.source_id == source.id
        && group.source_group == planned.original
}

/// 应用计划。一次改写 `config.groups`。
///
/// 调用方必须在配置写锁内调用。计划与当前源不一致时应先中止。
pub fn apply(
    config: &mut Config,
    source: &PlaylistSource,
    plan: &Plan,
    hold: &HoldSet,
) -> ApplyStats {
    let playlist = config.playlist.clone();
    let mut stats = ApplyStats::default();
    let mut groups = std::mem::take(&mut config.groups);

    // 配对到固定频道的计划频道不会被移动，不能触发目标组创建。
    let fixed_planned_keys = fixed_planned_keys(&groups, source, plan);

    // 阶段一：解析或创建目标分组。记录分组 id，不记索引，避免插入后错位。
    // 合并组的多个上游分组共用同一身份，只建一次。
    let mut target_ids: HashMap<String, String> = HashMap::new();
    for planned in &plan.groups {
        if target_ids.contains_key(&planned.target) {
            continue;
        }
        let existing = find_target_group(&groups, source, planned);
        let is_immediate = |channel: &PlannedChannel| {
            channel.target == planned.target
                && !hold.holds_planned(&channel.key)
                && !fixed_planned_keys.contains(&channel.key)
        };
        let has_immediate = plan.channels.iter().any(is_immediate);
        // 只含 hold 或固定频道候选且目标组不存在时不创建分组。
        if existing.is_none() && !has_immediate {
            continue;
        }
        let sample = plan
            .channels
            .iter()
            .find(|channel| is_immediate(channel))
            .or_else(|| {
                plan.channels
                    .iter()
                    .find(|channel| channel.target == planned.target)
            });
        let dash = sample.map(|channel| channel.dash).unwrap_or(false);
        let (id, created) = ensure_target_group(&mut groups, source, &playlist, planned, dash);
        if id.is_empty() {
            continue;
        }
        if created {
            stats.groups_created += 1;
        }
        target_ids.insert(planned.target.clone(), id);
    }

    let index_by_id: HashMap<String, usize> = groups
        .iter()
        .enumerate()
        .map(|(idx, group)| (group.id.clone(), idx))
        .collect();
    let target_index: HashMap<String, usize> = target_ids
        .iter()
        .filter_map(|(original, id)| index_by_id.get(id).map(|idx| (original.clone(), *idx)))
        .collect();

    let plan_index: HashMap<String, usize> = plan
        .channels
        .iter()
        .enumerate()
        .map(|(idx, channel)| (channel.key.clone(), idx))
        .collect();
    let mut existing_keys: HashSet<String> = HashSet::new();
    let mut remove_keys: HashSet<String> = HashSet::new();
    let mut move_keys: HashSet<String> = HashSet::new();

    // 阶段二：就地更新。移动与删除留到之后处理，避免索引失效。
    // 先做只读配对，再按索引写回。
    let mut slots: Vec<(usize, usize)> = Vec::new();
    let pairs = {
        let mut refs: Vec<ExistingRef<'_>> = Vec::new();
        for (gidx, group) in groups.iter().enumerate() {
            for (cidx, channel) in group.channels.iter().enumerate() {
                if channel.source_id != source.id || channel.source_key.is_empty() {
                    continue;
                }
                slots.push((gidx, cidx));
                refs.push(ExistingRef {
                    key: &channel.source_key,
                    name: &channel.name,
                    url: &channel.url,
                });
            }
        }
        pair_channels(&refs, plan)
    };
    for (slot, pair) in pairs.iter().enumerate() {
        let (gidx, cidx) = slots[slot];
        let gid = groups[gidx].id.clone();
        let channel = &mut groups[gidx].channels[cidx];
        let Some(pidx) = *pair else {
            // 阶段三：hold 现有身份不加入移出集合。
            if hold.contains_existing(&gid, &channel.id, &channel.source_key) {
                continue;
            }
            if channel.sync_follow {
                remove_keys.insert(channel.source_key.clone());
            } else {
                channel.extra.remove("match_rule");
                stats.skipped_removals += 1;
            }
            continue;
        };
        let planned = &plan.channels[pidx];
        let planned_key = planned.key.clone();
        let held = hold.holds_planned(&planned_key)
            || hold.contains_existing(&gid, &channel.id, &channel.source_key);
        // 已配对计划键均视为已消费，避免阶段五重复新增。
        existing_keys.insert(planned_key.clone());
        if held {
            // hold 频道不更新字段，不替换 source_key。
            continue;
        }
        // 键变化时同步到计划键。后续同步按计划键精确匹配。
        if let Some(migration) = migrate_source_key(channel, &planned_key) {
            stats.migrations.push(migration);
        }
        let wanted = target_index.get(&planned.target).copied();
        if !channel.sync_follow {
            // 固定频道不移动。规则不再命中或目标已变时清除来源标记。
            if planned.match_rule.trim().is_empty() || wanted != Some(gidx) {
                channel.extra.remove("match_rule");
            } else {
                set_extra(channel, "match_rule", Some(planned.match_rule.as_str()));
            }
            continue;
        }
        if wanted.is_none() && planned.target.starts_with("mgid:") {
            // 目标分组缺失：保持频道原地，等下一次同步恢复。
            channel.extra.remove("match_rule");
            continue;
        }
        let wanted = wanted.unwrap_or(gidx);
        if wanted != gidx {
            move_keys.insert(planned_key);
        } else if update_fields(source, channel, planned) {
            stats.updated += 1;
        }
    }

    // 阶段三：删除计划外且跟随上游的频道。
    if !remove_keys.is_empty() {
        for group in &mut groups {
            let before = group.channels.len();
            group.channels.retain(|channel| {
                !(channel.source_id == source.id && remove_keys.contains(&channel.source_key))
            });
            stats.removed += before - group.channels.len();
        }
    }

    // 阶段四：移动频道到目标分组。按原顺序收集，避免组内顺序反转。
    if !move_keys.is_empty() {
        let mut moved = detach_source_channels(&mut groups, &source.id, &move_keys);
        // 多个来源分组合并到同一目标时，按计划顺序落位。
        moved.sort_by_key(|channel| {
            plan_index
                .get(&channel.source_key)
                .copied()
                .unwrap_or(usize::MAX)
        });
        for channel in moved {
            let Some(&pidx) = plan_index.get(&channel.source_key) else {
                continue;
            };
            let planned = &plan.channels[pidx];
            let Some(&gidx) = target_index.get(&planned.target) else {
                if planned.target.starts_with("mgid:") {
                    // 全局匹配目标丢失：本候选作废，等待下一次同步恢复。
                    continue;
                }
                // 目标分组丢失：放回最后一个分组，避免丢数据。
                let mut channel = channel;
                update_fields(source, &mut channel, planned);
                if let Some(last) = groups.last_mut() {
                    last.channels.push(channel);
                }
                continue;
            };
            place_moved_channel(&mut groups, source, gidx, channel, planned);
            stats.updated += 1;
        }
    }

    // 阶段五：新增计划内、当前不存在的频道。
    for planned in &plan.channels {
        if existing_keys.contains(&planned.key) || hold.holds_planned(&planned.key) {
            continue;
        }
        let Some(&gidx) = target_index.get(&planned.target) else {
            continue;
        };
        let id = unique_channel_id(&groups[gidx], &planned.id_base);
        let channel = build_channel(source, planned, id);
        groups[gidx].channels.push(channel);
        stats.added += 1;
    }

    // 阶段六：分组清理。手工分组不动。
    let held_targets: HashSet<String> = plan
        .channels
        .iter()
        .filter(|channel| hold.holds_planned(&channel.key))
        .map(|channel| channel.target.clone())
        .collect();
    let mut idx = groups.len();
    while idx > 0 {
        idx -= 1;
        if groups[idx].origin != "sync" || groups[idx].source_id != source.id {
            continue;
        }
        if groups[idx].channels.is_empty() {
            if is_removable_empty_sync_group(&groups[idx], &source.id, None, hold, &held_targets) {
                groups.remove(idx);
                stats.groups_removed += 1;
            }
            continue;
        }
        // 含 hold 频道或 hold 目标的组保留。
        let held_target = held_targets.contains(sync_marker(&groups[idx], SYNC_TARGET_KEY));
        if group_has_held_channel(&groups[idx], hold) || held_target {
            continue;
        }
        // 只要还有跟随本源的频道，分组就继续归本源管理。
        let has_following = groups[idx]
            .channels
            .iter()
            .any(|channel| channel.source_id == source.id && channel.sync_follow);
        if has_following {
            continue;
        }
        let other = groups[idx]
            .channels
            .iter()
            .find(|channel| !channel.source_id.is_empty() && channel.source_id != source.id)
            .map(|channel| channel.source_id.clone());
        match other {
            Some(source_id) => {
                groups[idx].source_id = source_id;
                groups[idx].source_group.clear();
                clear_sync_markers(&mut groups[idx]);
            }
            None => {
                groups[idx].origin = "manual".into();
                groups[idx].source_id.clear();
                groups[idx].source_group.clear();
                clear_sync_markers(&mut groups[idx]);
            }
        }
    }

    stats.locations = groups
        .iter()
        .flat_map(|group| {
            group
                .channels
                .iter()
                .filter(|channel| channel.source_id == source.id && !channel.source_key.is_empty())
                .map(move |channel| {
                    (
                        channel.source_key.clone(),
                        group.id.clone(),
                        channel.id.clone(),
                        group.name.clone(),
                    )
                })
        })
        .collect();
    stats.channels = groups
        .iter()
        .flat_map(|group| group.channels.iter())
        .filter(|channel| channel.source_id == source.id)
        .count();
    stats.groups = groups
        .iter()
        .filter(|group| group.origin == "sync" && group.source_id == source.id)
        .count();

    config.groups = groups;
    stats
}

/// 旧频道所属分组的替换定位键。无法确认时返回 `None`。
fn replacement_group_key(
    config: &Config,
    group: &Group,
    source: &PlaylistSource,
    channel: &Channel,
) -> Option<String> {
    let explicit = !group.id.is_empty()
        && (source.references_group_id(&group.id)
            || crate::quality::identity::rule_targets_group(config, source, &group.id));
    if explicit {
        return Some(format!("gid:{}", group.id));
    }
    let marker = sync_marker(group, SYNC_TARGET_KEY);
    if !marker.is_empty() {
        return Some(marker.to_string());
    }
    let upstream = extra_str(channel, "group_title");
    if !upstream.is_empty() {
        return Some(format!("group:{upstream}"));
    }
    None
}

/// 计算延迟新候选与计划外旧频道的替换映射。纯函数：不写配置。
pub fn match_replacements(
    config: &Config,
    source: &PlaylistSource,
    plan: &Plan,
    paired: &[Option<(&Group, &Channel)>],
) -> ReplacementMap {
    let mut map = ReplacementMap::default();
    let targets = select_targets(config, source, plan, None, 0);
    if targets.new_all.is_empty() {
        return map;
    }
    let delayed: HashSet<&str> = targets.new_all.iter().map(String::as_str).collect();
    let mut plan_counts: HashMap<&str, usize> = HashMap::new();
    let mut plan_ordinals: Vec<usize> = Vec::with_capacity(plan.channels.len());
    for channel in &plan.channels {
        let count = plan_counts.entry(channel.target.as_str()).or_insert(0);
        plan_ordinals.push(*count);
        *count += 1;
    }
    let paired_old: HashSet<(String, String, String)> = paired
        .iter()
        .filter_map(|item| item.as_ref())
        .map(|(group, channel)| {
            (
                group.id.clone(),
                channel.id.clone(),
                channel.source_key.clone(),
            )
        })
        .collect();

    // 延迟新候选：paired 为 None 且 select_targets 归为 new。
    let candidates: Vec<(usize, &PlannedChannel)> = plan
        .channels
        .iter()
        .enumerate()
        .filter(|(idx, channel)| {
            paired.get(*idx).is_none_or(|item| item.is_none())
                && delayed.contains(channel.key.as_str())
        })
        .collect();
    if candidates.is_empty() {
        return map;
    }

    struct OldChannel<'a> {
        group_id: &'a str,
        channel: &'a Channel,
        group_key: Option<String>,
        ordinal: Option<usize>,
        rule_key: String,
        base_key: String,
        tvg_id: String,
        upstream_name: String,
        name: String,
    }

    let mut olds: Vec<OldChannel<'_>> = Vec::new();
    let mut group_counts: HashMap<String, usize> = HashMap::new();
    for group in &config.groups {
        for channel in &group.channels {
            if channel.source_id != source.id || channel.source_key.is_empty() {
                continue;
            }
            let group_key = replacement_group_key(config, group, source, channel);
            let ordinal = match group_key.as_ref() {
                Some(key) => {
                    let count = group_counts.entry(key.clone()).or_insert(0);
                    let value = *count;
                    *count += 1;
                    Some(value)
                }
                None => None,
            };
            if !channel.sync_follow {
                continue;
            }
            let id = (
                group.id.clone(),
                channel.id.clone(),
                channel.source_key.clone(),
            );
            if paired_old.contains(&id) {
                continue;
            }
            let source_name = channel.source_name.trim();
            let upstream_name = if source_name.is_empty() {
                channel.name.trim()
            } else {
                source_name
            };
            olds.push(OldChannel {
                group_id: &group.id,
                channel,
                group_key,
                ordinal,
                rule_key: crate::naming::channel_rule_key(channel),
                base_key: key_base(&channel.source_key).to_string(),
                tvg_id: extra_str(channel, "tvg_id").to_lowercase(),
                upstream_name: upstream_name.to_string(),
                name: channel.name.trim().to_string(),
            });
        }
    }
    if olds.is_empty() {
        return map;
    }

    let strong_match = |planned: &PlannedChannel, old: &OldChannel<'_>| -> bool {
        let planned_rule = planned.rule_key.trim();
        if !planned_rule.is_empty() && old.rule_key == planned_rule {
            return true;
        }
        if old.base_key == key_base(&planned.key) {
            return true;
        }
        let planned_tvg = planned
            .tvg_id
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_lowercase();
        if !planned_tvg.is_empty() && old.tvg_id == planned_tvg {
            return true;
        }
        let source_name = planned.source_name.trim();
        let planned_upstream = if source_name.is_empty() {
            planned.name.trim()
        } else {
            source_name
        };
        if !planned_upstream.is_empty() && old.upstream_name == planned_upstream {
            return true;
        }
        let planned_name = planned.name.trim();
        !planned_name.is_empty() && old.name == planned_name
    };

    let mut old_links: Vec<Vec<usize>> = vec![Vec::new(); olds.len()];
    let mut candidate_links: Vec<Vec<usize>> = vec![Vec::new(); candidates.len()];
    for (candidate_idx, (_, planned)) in candidates.iter().enumerate() {
        for (old_idx, old) in olds.iter().enumerate() {
            if strong_match(planned, old) {
                candidate_links[candidate_idx].push(old_idx);
                old_links[old_idx].push(candidate_idx);
            }
        }
    }

    let mut blocked_candidates = vec![false; candidates.len()];
    let mut protected_olds = vec![false; olds.len()];
    for (candidate_idx, links) in candidate_links.iter().enumerate() {
        if links.len() > 1 {
            blocked_candidates[candidate_idx] = true;
            for &old_idx in links {
                protected_olds[old_idx] = true;
            }
        }
    }
    for (old_idx, links) in old_links.iter().enumerate() {
        if links.len() > 1 {
            protected_olds[old_idx] = true;
        }
        if protected_olds[old_idx] {
            for &candidate_idx in links {
                blocked_candidates[candidate_idx] = true;
            }
            map.protected_existing
                .insert(olds[old_idx].channel.source_key.clone());
        }
    }

    let make_ref = |old: &OldChannel<'_>| ExistingChannelRef {
        gid: old.group_id.to_string(),
        cid: old.channel.id.clone(),
        source_key: old.channel.source_key.clone(),
        url_hash: crate::quality::admission::url_hash_hex(&old.channel.url),
    };

    let mut used_olds = vec![false; olds.len()];
    for (candidate_idx, links) in candidate_links.iter().enumerate() {
        if blocked_candidates[candidate_idx] || links.len() != 1 {
            continue;
        }
        let old_idx = links[0];
        if protected_olds[old_idx] || old_links[old_idx].len() != 1 {
            continue;
        }
        let planned = candidates[candidate_idx].1;
        map.url_changes
            .insert(planned.key.clone(), make_ref(&olds[old_idx]));
        blocked_candidates[candidate_idx] = true;
        used_olds[old_idx] = true;
    }

    // 无强匹配时，按目标/上游分组内的位置配对。
    // 无法确认分组归属的旧频道保守保留。
    for (old_idx, old) in olds.iter().enumerate() {
        if protected_olds[old_idx] || used_olds[old_idx] {
            continue;
        }
        if old.group_key.is_none() || old.ordinal.is_none() {
            protected_olds[old_idx] = true;
            map.protected_existing
                .insert(old.channel.source_key.clone());
        }
    }
    let mut old_by_slot: HashMap<(String, usize), Vec<usize>> = HashMap::new();
    for (old_idx, old) in olds.iter().enumerate() {
        if protected_olds[old_idx] || used_olds[old_idx] {
            continue;
        }
        let Some(key) = old.group_key.as_deref() else {
            continue;
        };
        let Some(ordinal) = old.ordinal else {
            continue;
        };
        old_by_slot
            .entry((key.to_string(), ordinal))
            .or_default()
            .push(old_idx);
    }
    for (candidate_idx, &(plan_index, planned)) in candidates.iter().enumerate() {
        if blocked_candidates[candidate_idx] || map.url_changes.contains_key(&planned.key) {
            continue;
        }
        let Some(ordinal) = plan_ordinals.get(plan_index).copied() else {
            continue;
        };
        let Some(links) = old_by_slot.get(&(planned.target.clone(), ordinal)) else {
            continue;
        };
        let available: Vec<usize> = links
            .iter()
            .copied()
            .filter(|&old_idx| !protected_olds[old_idx] && !used_olds[old_idx])
            .collect();
        match available.as_slice() {
            [old_idx] => {
                map.url_changes
                    .insert(planned.key.clone(), make_ref(&olds[*old_idx]));
                blocked_candidates[candidate_idx] = true;
                used_olds[*old_idx] = true;
            }
            [] => {}
            many => {
                blocked_candidates[candidate_idx] = true;
                for &old_idx in many {
                    protected_olds[old_idx] = true;
                    map.protected_existing
                        .insert(olds[old_idx].channel.source_key.clone());
                }
            }
        }
    }

    map
}

/// 按源键定位本源已物化频道。
fn locate_source_channel<'a>(
    config: &'a Config,
    source_id: &str,
    key: &str,
) -> Option<(&'a Group, &'a Channel)> {
    if key.is_empty() {
        return None;
    }
    config.groups.iter().find_map(|group| {
        group
            .channels
            .iter()
            .find(|channel| channel.source_id == source_id && channel.source_key == key)
            .map(|channel| (group, channel))
    })
}

/// 按分组 id 与频道 id 定位本源已物化频道。
fn locate_source_channel_by_ids<'a>(
    config: &'a Config,
    source_id: &str,
    gid: &str,
    cid: &str,
) -> Option<(&'a Group, &'a Channel)> {
    if gid.is_empty() || cid.is_empty() {
        return None;
    }
    let group = config.groups.iter().find(|group| group.id == gid)?;
    let channel = group
        .channels
        .iter()
        .find(|channel| channel.id == cid && channel.source_id == source_id)?;
    Some((group, channel))
}

/// 向 hold 加入现有频道身份。重复身份只保留一次。
fn push_hold_existing(hold: &mut HoldSet, gid: &str, cid: &str, key: &str) {
    if gid.is_empty() && cid.is_empty() && key.is_empty() {
        return;
    }
    if !hold.contains_existing(gid, cid, key) {
        hold.existing.push(HoldIdentity {
            gid: gid.to_string(),
            cid: cid.to_string(),
            key: key.to_string(),
        });
    }
}

/// 对 `new` 或 `url_change` 候选构造 pending 行。
///
/// 指纹复用 worker 读取 pending 时的同一套输入，避免写入与执行指纹不一致。
#[allow(clippy::too_many_arguments)]
fn build_new_pending(
    ctx: &SplitContext<'_>,
    kind: PendingKind,
    planned: &PlannedChannel,
    planned_group: &PlannedGroup,
    existing_gid: &str,
    existing_cid: &str,
    existing_key: &str,
    existing_url_hash: &str,
) -> anyhow::Result<NewPending> {
    let payload = PendingPayload {
        channel: planned.clone(),
        group: planned_group.clone(),
    };
    let payload_text = serde_json::to_string(&payload)?;
    let next_due = ctx.now.saturating_add(LEASE_SECS);
    let temp_row = PendingRow {
        id: 0,
        source_id: ctx.source.id.clone(),
        incarnation: ctx.state.incarnation.clone(),
        generation: ctx.state.generation,
        kind,
        existing_gid: existing_gid.to_string(),
        existing_cid: existing_cid.to_string(),
        existing_key: existing_key.to_string(),
        existing_url_hash: existing_url_hash.to_string(),
        planned_key: planned.key.clone(),
        candidate_fingerprint: String::new(),
        payload_version: PENDING_PAYLOAD_VERSION,
        payload: payload_text.clone(),
        plan_hash: ctx.plan_hash.to_string(),
        state: PendingState::AwaitingProbe,
        attempts: 0,
        guard_scope: GuardScope::Source,
        next_due,
        updated_at: ctx.now,
    };
    let fingerprint =
        identity::pending_candidate_fingerprint(ctx.config, &temp_row, &payload, ctx.ffprobe_ready);
    if fingerprint.is_empty() {
        bail!("无法计算候选指纹: {}", planned.key);
    }
    Ok(NewPending {
        source_id: ctx.source.id.clone(),
        incarnation: ctx.state.incarnation.clone(),
        generation: ctx.state.generation,
        kind,
        existing_gid: existing_gid.to_string(),
        existing_cid: existing_cid.to_string(),
        existing_key: existing_key.to_string(),
        existing_url_hash: existing_url_hash.to_string(),
        planned_key: planned.key.clone(),
        candidate_fingerprint: fingerprint,
        payload_version: PENDING_PAYLOAD_VERSION,
        payload: payload_text,
        plan_hash: ctx.plan_hash.to_string(),
        state: PendingState::AwaitingProbe,
        attempts: 0,
        guard_scope: GuardScope::Source,
        next_due,
    })
}

fn pending_sort_key(row: &NewPending) -> (String, String, String, String, String) {
    (
        row.kind.as_str().to_string(),
        row.existing_gid.clone(),
        row.existing_cid.clone(),
        row.existing_key.clone(),
        row.planned_key.clone(),
    )
}

/// 旧 pending 行与新 pending 列表的集合是否不同。
///
/// 对比按 `(kind, existing_gid, existing_cid, existing_key, planned_key)` 排序后的集合并比较指纹。
fn pending_set_changed(old: &[PendingRow], new: &[NewPending]) -> bool {
    let mut before: Vec<(String, String, String, String, String, String, String)> = old
        .iter()
        .map(|row| {
            (
                row.kind.as_str().to_string(),
                row.existing_gid.clone(),
                row.existing_cid.clone(),
                row.existing_key.clone(),
                row.planned_key.clone(),
                row.candidate_fingerprint.clone(),
                row.payload_version.to_string(),
            )
        })
        .collect();
    let mut after: Vec<(String, String, String, String, String, String, String)> = new
        .iter()
        .map(|row| {
            (
                row.kind.as_str().to_string(),
                row.existing_gid.clone(),
                row.existing_cid.clone(),
                row.existing_key.clone(),
                row.planned_key.clone(),
                row.candidate_fingerprint.clone(),
                row.payload_version.to_string(),
            )
        })
        .collect();
    before.sort();
    after.sort();
    before != after
}

/// 把计划拆成立即应用部分与延迟准入候选。
///
/// 延迟集合包含门控选中的新候选与 URL 变化候选。替换映射把改名等新候选
/// 改写为 URL 变化，并把旧频道身份加入 hold。
pub fn split_plan(
    ctx: &SplitContext<'_>,
    paired: &[Option<(&Group, &Channel)>],
) -> anyhow::Result<SplitOutcome> {
    let plan = ctx.plan;
    let targets = select_targets(ctx.config, ctx.source, plan, None, 0);
    let replacements = match_replacements(ctx.config, ctx.source, plan, paired);
    let planned_index: HashMap<&str, usize> = plan
        .channels
        .iter()
        .enumerate()
        .map(|(index, channel)| (channel.key.as_str(), index))
        .collect();
    let planned_group_for = |planned: &PlannedChannel| -> anyhow::Result<&PlannedGroup> {
        plan.groups
            .iter()
            .find(|group| group.target == planned.target)
            .ok_or_else(|| anyhow::anyhow!("计划缺少目标分组: {}", planned.target))
    };

    let mut pending: Vec<NewPending> = Vec::new();
    let mut hold = HoldSet::default();

    // 正常配对的 URL 变化频道。
    for candidate in &targets.url_changed {
        let Some(&index) = planned_index.get(candidate.key.as_str()) else {
            bail!("URL 变化候选不在计划中: {}", candidate.key);
        };
        let planned = &plan.channels[index];
        let planned_group = planned_group_for(planned)?;
        let existing = paired
            .get(index)
            .and_then(|item| *item)
            .or_else(|| {
                locate_source_channel_by_ids(
                    ctx.config,
                    &ctx.source.id,
                    &candidate.gid,
                    &candidate.cid,
                )
            })
            .ok_or_else(|| anyhow::anyhow!("URL 变化候选缺少现有频道: {}", planned.key))?;
        let (group, channel) = existing;
        let existing_url_hash = url_hash_hex(&channel.url);
        pending.push(build_new_pending(
            ctx,
            PendingKind::UrlChange,
            planned,
            planned_group,
            &group.id,
            &channel.id,
            &channel.source_key,
            &existing_url_hash,
        )?);
        push_hold_existing(&mut hold, &group.id, &channel.id, &channel.source_key);
        hold.planned_keys.insert(planned.key.clone());
    }

    // 未配对的新候选。替换映射命中的候选改写为 URL 变化。
    for candidate in &targets.new {
        let Some(&index) = planned_index.get(candidate.key.as_str()) else {
            bail!("新候选不在计划中: {}", candidate.key);
        };
        let planned = &plan.channels[index];
        let planned_group = planned_group_for(planned)?;
        hold.planned_keys.insert(planned.key.clone());
        if let Some(reference) = replacements.url_changes.get(&planned.key) {
            pending.push(build_new_pending(
                ctx,
                PendingKind::UrlChange,
                planned,
                planned_group,
                &reference.gid,
                &reference.cid,
                &reference.source_key,
                &reference.url_hash,
            )?);
            push_hold_existing(
                &mut hold,
                &reference.gid,
                &reference.cid,
                &reference.source_key,
            );
        } else {
            pending.push(build_new_pending(
                ctx,
                PendingKind::New,
                planned,
                planned_group,
                "",
                "",
                "",
                "",
            )?);
        }
    }

    // 歧义或位置无法确认的旧频道保守保留。
    for key in &replacements.protected_existing {
        if let Some((group, channel)) = locate_source_channel(ctx.config, &ctx.source.id, key) {
            push_hold_existing(&mut hold, &group.id, &channel.id, &channel.source_key);
        }
    }

    pending.sort_by_key(pending_sort_key);
    hold.existing.sort_by(|left, right| {
        (&left.gid, &left.cid, &left.key).cmp(&(&right.gid, &right.cid, &right.key))
    });

    Ok(SplitOutcome {
        plan: plan.clone(),
        hold,
        pending,
        pending_changed: false,
        replacements,
    })
}

/// 清理指定目标下已空的同步分组。手工分组与其他源的组保留。
pub fn cleanup_empty_groups(config: &mut Config, source_id: &str, target: &str) {
    if target.is_empty() {
        return;
    }
    let hold = HoldSet::default();
    let held_targets = HashSet::new();
    config.groups.retain(|group| {
        !is_removable_empty_sync_group(group, source_id, Some(target), &hold, &held_targets)
    });
}

/// 移出单个源频道。分组因此变空且属于该源时一并清理。
pub fn remove_source_channel(config: &mut Config, source_id: &str, gid: &str, cid: &str) -> bool {
    let Some(gidx) = config.groups.iter().position(|group| group.id == gid) else {
        return false;
    };
    let group = &mut config.groups[gidx];
    let Some(pos) = group
        .channels
        .iter()
        .position(|channel| channel.id == cid && channel.source_id == source_id)
    else {
        return false;
    };
    group.channels.remove(pos);
    if !group.channels.is_empty() {
        return true;
    }
    let marker = sync_marker(group, SYNC_TARGET_KEY).to_string();
    let removable = group.origin == "sync" && group.source_id == source_id;
    if removable {
        config.groups.remove(gidx);
    } else if !marker.is_empty() {
        cleanup_empty_groups(config, source_id, &marker);
    }
    true
}

/// 同一地址是否已被其他可见频道占用。
fn visible_url_conflict(config: &Config, source_id: &str, source_key: &str, url: &str) -> bool {
    let url = url.trim();
    if url.is_empty() {
        return false;
    }
    let index = crate::naming::OutputIndex::new(config);
    config
        .groups
        .iter()
        .flat_map(|group| group.channels.iter())
        .any(|channel| {
            channel.url.trim() == url
                && !(channel.source_id == source_id && channel.source_key == source_key)
                && !index.hidden(channel)
        })
}

/// 应用通过判定的新候选。创建目标分组并回填 `gid/cid`。
pub fn apply_new_candidate(
    config: &mut Config,
    source: &PlaylistSource,
    channel: &PlannedChannel,
    group: &PlannedGroup,
) -> anyhow::Result<AppliedTargets> {
    let exists = config.groups.iter().any(|group| {
        group
            .channels
            .iter()
            .any(|item| item.source_id == source.id && item.source_key == channel.key)
    });
    if exists {
        return Ok(AppliedTargets::default());
    }
    if group.target.starts_with("mgid:")
        && visible_url_conflict(config, &source.id, &channel.key, &channel.url)
    {
        return Ok(AppliedTargets {
            reason: "url_duplicate".into(),
            ..AppliedTargets::default()
        });
    }
    let playlist = config.playlist.clone();
    let (gid, _) = ensure_target_group(&mut config.groups, source, &playlist, group, channel.dash);
    if gid.is_empty() {
        return Ok(AppliedTargets {
            reason: "target_missing".into(),
            ..AppliedTargets::default()
        });
    }
    let Some(gidx) = config.groups.iter().position(|item| item.id == gid) else {
        bail!("目标分组不存在");
    };
    let id = unique_channel_id(&config.groups[gidx], &channel.id_base);
    let item = build_channel(source, channel, id);
    let cid = item.id.clone();
    config.groups[gidx].channels.push(item);
    Ok(AppliedTargets {
        applied: true,
        gid,
        cid,
        new_key: channel.key.clone(),
        migrations: Vec::new(),
        reason: String::new(),
    })
}

/// 应用通过判定的 URL 变化。更新字段、换组、迁移键并回填 `gid/cid`。
pub fn apply_url_change(
    config: &mut Config,
    source: &PlaylistSource,
    existing_key: &str,
    channel: &PlannedChannel,
    group: &PlannedGroup,
) -> anyhow::Result<AppliedTargets> {
    let found = config.groups.iter().enumerate().find_map(|(gidx, item)| {
        item.channels
            .iter()
            .position(|current| {
                current.source_id == source.id && current.source_key == existing_key
            })
            .map(|cidx| (gidx, cidx))
    });
    let Some((old_gidx, _)) = found else {
        return Ok(AppliedTargets::default());
    };
    let old_gid = config.groups[old_gidx].id.clone();
    let old_marker = sync_marker(&config.groups[old_gidx], SYNC_TARGET_KEY).to_string();
    if group.target.starts_with("mgid:")
        && visible_url_conflict(config, &source.id, existing_key, &channel.url)
    {
        return Ok(AppliedTargets {
            reason: "url_duplicate".into(),
            ..AppliedTargets::default()
        });
    }
    let playlist = config.playlist.clone();
    let (target_gid, _) =
        ensure_target_group(&mut config.groups, source, &playlist, group, channel.dash);
    if target_gid.is_empty() {
        return Ok(AppliedTargets {
            reason: "target_missing".into(),
            ..AppliedTargets::default()
        });
    }
    let mut migrations = Vec::new();
    let (gid, cid) = if old_gid == target_gid {
        let mut result = None;
        for item in &mut config.groups {
            let Some(idx) = item.channels.iter().position(|current| {
                current.source_id == source.id && current.source_key == existing_key
            }) else {
                continue;
            };
            let current = &mut item.channels[idx];
            if let Some(migration) = migrate_source_key(current, &channel.key) {
                migrations.push(migration);
            }
            update_fields(source, current, channel);
            result = Some((item.id.clone(), current.id.clone()));
            break;
        }
        result.unwrap_or_default()
    } else {
        let mut keys = HashSet::new();
        keys.insert(existing_key.to_string());
        let mut moved = detach_source_channels(&mut config.groups, &source.id, &keys);
        let Some(mut item) = moved.pop() else {
            return Ok(AppliedTargets::default());
        };
        if let Some(migration) = migrate_source_key(&mut item, &channel.key) {
            migrations.push(migration);
        }
        let Some(gidx) = config.groups.iter().position(|item| item.id == target_gid) else {
            bail!("目标分组不存在");
        };
        let cid = place_moved_channel(&mut config.groups, source, gidx, item, channel);
        (target_gid.clone(), cid)
    };
    if old_gid != target_gid {
        if !old_marker.is_empty() {
            cleanup_empty_groups(config, &source.id, &old_marker);
        } else if let Some(idx) = config.groups.iter().position(|item| item.id == old_gid) {
            if config.groups[idx].origin == "sync"
                && config.groups[idx].source_id == source.id
                && config.groups[idx].channels.is_empty()
            {
                config.groups.remove(idx);
            }
        }
    }
    Ok(AppliedTargets {
        applied: true,
        gid,
        cid,
        new_key: channel.key.clone(),
        migrations,
        reason: String::new(),
    })
}

/// 预检差异。与 [`apply`] 使用同一套匹配规则。
pub fn diff(config: &Config, source: &PlaylistSource, plan: &Plan) -> Diff {
    let mut out = Diff {
        skipped_duplicates: plan.duplicates,
        ..Diff::default()
    };
    let mut refs: Vec<ExistingRef<'_>> = Vec::new();
    for group in &config.groups {
        for channel in &group.channels {
            if channel.source_id != source.id || channel.source_key.is_empty() {
                continue;
            }
            refs.push(ExistingRef {
                key: &channel.source_key,
                name: &channel.name,
                url: &channel.url,
            });
        }
    }
    let pairs = pair_channels(&refs, plan);
    let fixed = fixed_planned_keys(&config.groups, source, plan);
    let planned_groups: HashMap<&str, &PlannedGroup> = plan
        .groups
        .iter()
        .map(|planned| (planned.target.as_str(), planned))
        .collect();
    let mut matched: HashSet<usize> = HashSet::new();
    let mut slot = 0;
    for group in &config.groups {
        for channel in &group.channels {
            if channel.source_id != source.id || channel.source_key.is_empty() {
                continue;
            }
            match pairs[slot] {
                Some(idx) => {
                    matched.insert(idx);
                    if channel.sync_follow {
                        let planned = &plan.channels[idx];
                        let moved =
                            planned_groups
                                .get(planned.target.as_str())
                                .is_some_and(|target| {
                                    !group_matches_planned_target(group, source, target)
                                });
                        if !same_upstream(channel, planned) || moved {
                            out.update += 1;
                        }
                    }
                }
                None => {
                    if channel.sync_follow {
                        out.remove += 1;
                    }
                }
            }
            slot += 1;
        }
    }
    out.add = plan.channels.len().saturating_sub(matched.len());

    for planned_group in &plan.groups {
        let has_immediate = plan
            .channels
            .iter()
            .any(|channel| channel.target == planned_group.target && !fixed.contains(&channel.key));
        let explicit = !planned_group.merge_id.is_empty();
        let existing = if explicit {
            let by_id = config
                .groups
                .iter()
                .position(|group| group.id == planned_group.merge_id);
            by_id.or_else(|| {
                config.groups.iter().position(|group| {
                    group.origin == "sync"
                        && group.source_id == source.id
                        && sync_marker(group, SYNC_TARGET_KEY) == planned_group.target
                })
            })
        } else if planned_group.target.starts_with("new:") {
            // 与 apply 一致：新组身份只认标记。
            config.groups.iter().position(|group| {
                group.origin == "sync"
                    && group.source_id == source.id
                    && sync_marker(group, SYNC_TARGET_KEY) == planned_group.target
            })
        } else {
            config.groups.iter().position(|group| {
                group.origin == "sync"
                    && group.source_id == source.id
                    && sync_marker(group, SYNC_TARGET_KEY) == planned_group.target
            })
        };
        match existing {
            None => {
                // 与 apply 一致：只含固定频道的目标组不创建。
                if has_immediate {
                    out.groups_add += 1;
                }
            }
            Some(idx) => {
                // 与 apply 一致：显式已有组不改名。
                if explicit {
                    continue;
                }
                let group = &config.groups[idx];
                let baseline = sync_marker(group, SYNC_NAME_KEY);
                // 与 apply 一致：只改未被管理员改过名的分组。
                if !baseline.is_empty()
                    && group.name == baseline
                    && group.name != planned_group.name
                {
                    out.groups_rename += 1;
                }
            }
        }
    }
    for group in &config.groups {
        if group.origin != "sync" || group.source_id != source.id {
            continue;
        }
        let planned_group = plan.groups.iter().any(|planned| {
            (!planned.merge_id.is_empty() && planned.merge_id == group.id)
                || sync_marker(group, SYNC_TARGET_KEY) == planned.target
        });
        if planned_group {
            continue;
        }
        let all_follow = group
            .channels
            .iter()
            .filter(|channel| channel.source_id == source.id)
            .all(|channel| channel.sync_follow);
        if all_follow {
            out.groups_remove += 1;
        }
    }
    out
}

/// 聚合源单次抓取上限。订阅请求会同步等待，不能套用同步源的长超时。
pub const AGGREGATE_FETCH_TIMEOUT_SECS: u64 = 25;

/// 抓取源正文。复用源级代理与请求头，超时取同步设置。
pub async fn fetch(
    state: &AppState,
    source: &PlaylistSource,
    playlist: &PlaylistCfg,
) -> anyhow::Result<String> {
    let timeout = playlist.sync_fetch_timeout_secs.clamp(1, 600);
    fetch_bounded(state, source, Duration::from_secs(timeout), MAX_BODY_BYTES).await
}

/// 抓取正文并指定超时与字节上限。聚合源与预检共用。
pub async fn fetch_bounded(
    state: &AppState,
    source: &PlaylistSource,
    timeout: Duration,
    max_bytes: usize,
) -> anyhow::Result<String> {
    let client = match source.proxy.as_ref() {
        Some(proxy) => state.client_for_proxy(proxy),
        None => state.http.clone(),
    };
    let mut request = client.get(source.url.trim()).timeout(timeout);
    for raw in &source.headers {
        if let Some((name, value)) = split_header(raw) {
            request = request.header(name, value);
        }
    }
    let mut response = request.send().await.context("抓取失败")?;
    let status = response.status();
    if !status.is_success() {
        bail!("上游返回 {status}");
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if let Some(length) = response.content_length() {
        if length > max_bytes as u64 {
            bail!("正文超过 {} MiB", max_bytes / 1024 / 1024);
        }
    }
    // 流式累计，先拦上限再扩容，避免无 Content-Length 的大响应占满内存。
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.context("读取失败")? {
        if bytes.len() + chunk.len() > max_bytes {
            bail!("正文超过 {} MiB", max_bytes / 1024 / 1024);
        }
        bytes.extend_from_slice(&chunk);
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let looks_like_playlist =
        crate::m3u::looks_like_m3u(&text) || crate::m3u::looks_like_tvlist(&text);
    let bad_content_type = content_type.contains("json")
        || content_type.contains("javascript")
        || content_type.contains("xml");
    let has_body = !text.trim().is_empty();
    if bad_content_type
        || crate::proxy::modes::looks_like_html(&text)
        || (!looks_like_playlist && has_body)
        || (crate::proxy::modes::is_html_content_type(&content_type) && !looks_like_playlist)
    {
        bail!("上游返回 HTML 或文本错误页");
    }
    Ok(text)
}

/// 记录源频道，供同步后判断哪些频道被上游移除。
struct SourceChannelSnapshot {
    key: String,
    gid: String,
    cid: String,
    name: String,
    target_group: String,
    url_hash: String,
    url: String,
}

/// 一个源的全部质量结果键。用于源转手工或删除时清理。
pub fn source_result_keys(config: &Config, source_id: &str) -> Vec<String> {
    config
        .groups
        .iter()
        .flat_map(|group| group.channels.iter())
        .filter(|channel| channel.source_id == source_id)
        .map(|channel| format!("sync:{source_id}:{}", channel.source_key))
        .collect()
}

/// 一个分组内全部频道的质量结果键。用于导入覆盖或转手工时清理。
pub fn group_result_keys(config: &Config, gid: &str) -> Vec<String> {
    let Some(group) = config.group(gid) else {
        return Vec::new();
    };
    group
        .channels
        .iter()
        .map(|channel| {
            if channel.source_id.is_empty() {
                format!("channel:{gid}/{}", channel.id)
            } else {
                format!("sync:{}:{}", channel.source_id, channel.source_key)
            }
        })
        .collect()
}

/// 单个频道的质量结果键。
pub fn channel_result_keys(config: &Config, gid: &str, cid: &str) -> Vec<String> {
    let Some(channel) = config
        .group(gid)
        .and_then(|group| group.channels.iter().find(|channel| channel.id == cid))
    else {
        return Vec::new();
    };
    if channel.source_id.is_empty() {
        vec![format!("channel:{gid}/{cid}")]
    } else {
        vec![format!("sync:{}:{}", channel.source_id, channel.source_key)]
    }
}

/// 把旧键结果迁移到新键。新键已有结果时只删除旧行。
fn migrate_result_key(
    store: &crate::quality::store::QualityStore,
    old_key: &str,
    new_key: &str,
    new_source_key: &str,
) -> anyhow::Result<()> {
    if old_key == new_key {
        return Ok(());
    }
    let new_exists = store.get(new_key)?.is_some();
    let Some(mut result) = store.get(old_key)? else {
        return Ok(());
    };
    if !new_exists {
        result.key = new_key.to_string();
        result.source_key = new_source_key.to_string();
        store.upsert(&result)?;
    }
    store.delete(old_key)?;
    Ok(())
}

/// 暂停结果提交前复核：源仍启用，已存在频道仍属于该源。
fn paused_result_current(config: &Config, result: &QualityResult) -> bool {
    let Some(source) = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == result.source_id)
    else {
        return false;
    };
    if !source.enabled {
        return false;
    }
    if result.gid.is_empty() || result.cid.is_empty() {
        return true;
    }
    config.group(&result.gid).is_some_and(|group| {
        group
            .channels
            .iter()
            .any(|channel| channel.id == result.cid && channel.source_id == source.id)
    })
}

fn source_channel_snapshot(config: &Config, source_id: &str) -> Vec<SourceChannelSnapshot> {
    let mut items = Vec::new();
    for group in &config.groups {
        for channel in &group.channels {
            if channel.source_id == source_id && !channel.source_key.is_empty() {
                items.push(SourceChannelSnapshot {
                    key: channel.source_key.clone(),
                    gid: group.id.clone(),
                    cid: channel.id.clone(),
                    name: channel.name.clone(),
                    target_group: group.name.clone(),
                    url_hash: crate::quality::admission::url_hash_hex(&channel.url),
                    url: channel.url.clone(),
                });
            }
        }
    }
    items
}

fn source_channel_keys(config: &Config, source_id: &str) -> HashSet<String> {
    config
        .groups
        .iter()
        .flat_map(|group| {
            group
                .channels
                .iter()
                .filter(|channel| channel.source_id == source_id && !channel.source_key.is_empty())
                .map(|channel| channel.source_key.clone())
        })
        .collect()
}

/// 频道是否仍在源中。键迁移也算保留。
///
/// 只比较 `(gid, cid)` 会把移组当成删除；只比较键会把键迁移当成删除。
fn source_channel_survived(
    key: &str,
    after: &HashSet<String>,
    migrations: &[(String, String)],
) -> bool {
    if after.contains(key) {
        return true;
    }
    migrations
        .iter()
        .any(|(from, to)| from == key && after.contains(to))
}

/// 队列同步的源冲突检查。返回冲突消息。
fn sync_source_conflict(
    config: &Config,
    source: &PlaylistSource,
    fetched_url: &str,
) -> Option<&'static str> {
    if !config.quality.enabled || !config.quality.queue_enabled {
        return Some("配置已变更，下一轮重试");
    }
    if source.mode != "sync" || !source.enabled || source.url.trim() != fetched_url.trim() {
        return Some("源配置已变更，下一轮重试");
    }
    None
}

/// 同步计划的数量与空清单门限检查。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanGuard {
    Ok,
    EmptyBlocked,
    TooMany { planned: usize, max: u64 },
}

fn check_plan_guard(
    config: &Config,
    source: &PlaylistSource,
    plan: &Plan,
    existing: usize,
    force: bool,
) -> PlanGuard {
    let max_channels = if source.max_channels > 0 {
        source.max_channels
    } else {
        config.playlist.sync_max_channels
    };
    if max_channels > 0 && plan.channels.len() as u64 > max_channels {
        return PlanGuard::TooMany {
            planned: plan.channels.len(),
            max: max_channels,
        };
    }
    if plan.channels.is_empty() && existing > 0 && !config.playlist.sync_allow_empty && !force {
        return PlanGuard::EmptyBlocked;
    }
    PlanGuard::Ok
}

/// 队列同步提交的抓取快照。
struct SyncFetch {
    /// 抓取完成后的规划配置快照。
    config: Config,
    source: PlaylistSource,
    entries: Vec<Entry>,
    plan: Plan,
    body: Option<String>,
    /// 抓取实际使用的源地址。地址变化时必须返回冲突。
    fetched_url: String,
    /// 是否强制放行空清单。
    force: bool,
}

/// 队列同步事务结果。
#[derive(Debug, Clone, Default)]
struct SyncCommitOutcome {
    /// 最新配置触发空清单拦截，事务未提交。
    blocked: bool,
    stats: ApplyStats,
    pending_count: usize,
    pending_changed: bool,
    generation: u64,
    incarnation: String,
    source_removed: usize,
    /// 事务内应用前的现有频道数。
    existing: usize,
}

/// 读取同步提交所需的 ffprobe 可用性。
///
/// 调用方必须在取得 `admission_lock` 前调用，避免持锁做进程 I/O。
/// 未启用 ffprobe 时直接返回 `false`，不做可用性探测。
async fn sync_ffprobe_ready(state: &AppState, config: &Config) -> bool {
    if config.quality.ffprobe {
        state.ffprobe_ready().await
    } else {
        false
    }
}

/// 在调用方已持 `admission_lock` 时提交队列同步。
///
/// 调用方在锁外算好 `ffprobe_ready` 传入；本函数不做阻塞等待。
/// 自行取 `write_lock` 与连接锁并开事务。不调用外部配置钩子入口。
fn sync_commit(
    state: &Arc<AppState>,
    id: &str,
    fetched: SyncFetch,
    ffprobe_ready: bool,
) -> anyhow::Result<SyncCommitOutcome> {
    let now = crate::schedule::now_epoch();
    let SyncFetch {
        config: fetched_config,
        source: fetched_source,
        entries,
        plan: fetched_plan,
        body,
        fetched_url,
        force,
    } = fetched;
    let fetched_plan_hash = identity::plan_hash(&fetched_config, &fetched_source);
    drop(fetched_config);
    drop(fetched_source);

    let outcome = state.commit_quality_config_tx(
        |tx, config| -> anyhow::Result<(SyncCommitOutcome, bool)> {
            let Some(current_source) = config
                .playlist
                .sources
                .iter()
                .find(|source| source.id == id)
                .cloned()
            else {
                bail!("源已删除");
            };
            if let Some(message) = sync_source_conflict(config, &current_source, &fetched_url) {
                bail!("{message}");
            }
            let current_plan_hash = identity::plan_hash(config, &current_source);
            let plan = if current_plan_hash != fetched_plan_hash {
                plan(config, &current_source, &entries)
            } else {
                fetched_plan
            };
            // 事务内按最新配置重跑门限检查。触发时事务不写入任何数据。
            let existing = count_source_channels(config, id);
            match check_plan_guard(config, &current_source, &plan, existing, force) {
                PlanGuard::Ok => {}
                PlanGuard::TooMany { planned, max } => {
                    bail!("计划 {planned} 条，超过上限 {max}");
                }
                PlanGuard::EmptyBlocked => {
                    return Ok((
                        SyncCommitOutcome {
                            blocked: true,
                            existing,
                            ..SyncCommitOutcome::default()
                        },
                        false,
                    ));
                }
            }
            let paired = pair_source_channels(config, id, &plan);
            let (state_row, is_new_state) = match TaskStore::source_state_tx(tx, id)? {
                Some(existing) => (existing, false),
                None => {
                    let fresh = SourceState {
                        source_id: id.to_string(),
                        incarnation: uuid::Uuid::new_v4().to_string(),
                        generation: 1,
                        plan_hash: current_plan_hash.clone(),
                        resync_due: 0,
                        recovery_attempts: 0,
                        recovery_next_due: 0,
                        updated_at: now,
                    };
                    // 新 incarnation 从 generation=1 开始。先清除该源旧代次结果，
                    // 否则旧行会在 upsert 比较中拒绝本次新结果。
                    crate::quality::hooks::put_fresh_state_tx(tx, &fresh)?;
                    (fresh, true)
                }
            };
            let ctx = SplitContext {
                config,
                source: &current_source,
                plan: &plan,
                state: &state_row,
                plan_hash: &current_plan_hash,
                ffprobe_ready,
                now,
            };
            let mut split = split_plan(&ctx, &paired)?;
            let old_pending = TaskStore::all_pending_tx(tx, Some(id))?;
            split.pending_changed = pending_set_changed(&old_pending, &split.pending);

            let before = source_channel_snapshot(config, id);
            let stats = apply(config, &current_source, &split.plan, &split.hold);
            // 立即应用会改变相关分组与频道，源级规划指纹按提交后的配置重算。
            // 代次同样按提交后的指纹判断，覆盖 pending 集合未变但立即应用改写规划的场景。
            let final_plan_hash = identity::plan_hash(config, &current_source);
            let final_generation = if is_new_state {
                1
            } else if split.pending_changed || state_row.plan_hash != final_plan_hash {
                state_row.generation.saturating_add(1)
            } else {
                state_row.generation
            };
            for row in &mut split.pending {
                row.generation = final_generation;
                row.plan_hash = final_plan_hash.clone();
            }
            let after = source_channel_keys(config, id);
            let protected = |item: &SourceChannelSnapshot| {
                split
                    .hold
                    .contains_existing(&item.gid, &item.cid, &item.key)
                    || split.hold.holds_planned(&item.key)
                    || split.pending.iter().any(|row| {
                        row.kind == PendingKind::UrlChange
                            && ((!row.existing_gid.is_empty()
                                && row.existing_gid == item.gid
                                && row.existing_cid == item.cid)
                                || (!row.existing_key.is_empty() && row.existing_key == item.key))
                    })
            };
            let mut results = Vec::new();
            let mut source_removed = 0usize;
            for item in before {
                if protected(&item) {
                    continue;
                }
                if source_channel_survived(&item.key, &after, &stats.migrations) {
                    continue;
                }
                let key = format!("sync:{id}:{}", item.key);
                if results
                    .iter()
                    .any(|result: &QualityResult| result.key == key)
                {
                    continue;
                }
                results.push(QualityResult {
                    key,
                    scope: "sync".into(),
                    source_id: id.to_string(),
                    source_key: item.key,
                    gid: item.gid,
                    cid: item.cid,
                    name: item.name,
                    target_group: item.target_group,
                    url_hash: item.url_hash,
                    url: item.url,
                    action: "source_removed".into(),
                    reason: "source_removed".into(),
                    ok: false,
                    checked_at: now,
                    measured_at: now,
                    cached: false,
                    source_generation: final_generation,
                    attempts: 0,
                    guard_scope: "source".into(),
                    ..QualityResult::default()
                });
                source_removed += 1;
            }

            if !results.is_empty() {
                state.quality_store.upsert_many_tx(tx, &results)?;
            }
            TaskStore::replace_source_pending_tx(tx, id, &split.pending)?;
            let saved_state = SourceState {
                source_id: id.to_string(),
                incarnation: state_row.incarnation.clone(),
                generation: final_generation,
                plan_hash: final_plan_hash,
                resync_due: 0,
                recovery_attempts: 0,
                recovery_next_due: 0,
                updated_at: now,
            };
            TaskStore::put_source_state_tx(tx, &saved_state)?;
            Ok((
                SyncCommitOutcome {
                    stats,
                    pending_count: split.pending.len(),
                    pending_changed: split.pending_changed,
                    generation: final_generation,
                    incarnation: state_row.incarnation,
                    source_removed,
                    existing,
                    blocked: false,
                },
                true,
            ))
        },
    )?;
    if outcome.blocked {
        return Ok(outcome);
    }

    // 键迁移后把旧结果行搬到新键，与既有同步逻辑一致。
    for (old, new) in &outcome.stats.migrations {
        let new_key = format!("sync:{id}:{new}");
        let old_key = format!("sync:{id}:{old}");
        if let Err(error) = migrate_result_key(&state.quality_store, &old_key, &new_key, new) {
            tracing::warn!(source = id, %error, "迁移结果失败");
        }
    }
    if let Err(error) = state
        .quality_store
        .update_sync_locations(id, &outcome.stats.locations)
    {
        tracing::warn!(source = id, %error, "更新结果位置失败");
    }
    // 提交后仍持 admission_lock：替换或取消该源槽的任务。
    if outcome.pending_count > 0 {
        let task = Task::admission_sync(
            SlotKey::Source(id.to_string()),
            id,
            &outcome.incarnation,
            outcome.generation,
            body,
            false,
            now,
        );
        state.quality_queue.enqueue(task, now);
        state.sources.set_gate_phase(id, "queued", now);
    } else {
        state.quality_queue.cancel_source(id);
        let slot = SlotKey::Source(id.to_string());
        if !state.quality_queue.slot_busy(&slot) {
            state.sources.set_gate_phase(id, "done", now);
        }
    }
    Ok(outcome)
}

/// 队列同步路径。抓取、解析与上限拦截在锁外，提交在 `admission_lock` 内。
#[allow(clippy::too_many_arguments)]
async fn sync_queue_path(
    state: &Arc<AppState>,
    id: &str,
    force: bool,
    config: Arc<Config>,
    fetched_source: &PlaylistSource,
    text: String,
    entries: Vec<Entry>,
    started: Instant,
) -> anyhow::Result<SyncReport> {
    let Some(source) = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == id)
        .cloned()
    else {
        finish_error(state, id, "源已删除".into());
        bail!("源已删除");
    };
    if let Some(message) = sync_source_conflict(&config, &source, &fetched_source.url) {
        finish_error(state, id, message.to_string());
        bail!("{message}");
    }
    let plan = plan(&config, &source, &entries);
    let existing = count_source_channels(&config, id);
    match check_plan_guard(&config, &source, &plan, existing, force) {
        PlanGuard::Ok => {}
        PlanGuard::TooMany { planned, max } => {
            let message = format!("计划 {planned} 条，超过上限 {max}");
            finish_error(state, id, message.clone());
            bail!("{message}");
        }
        PlanGuard::EmptyBlocked => {
            state.sources.update_status(id, |status| {
                status.syncing = false;
                status.needs_review = true;
                status.zero_blocked = true;
                status.error = None;
                status.duration_ms = started.elapsed().as_millis() as u64;
            });
            return Ok(SyncReport {
                blocked: true,
                ..SyncReport::default()
            });
        }
    }

    let ffprobe_ready = sync_ffprobe_ready(state, config.as_ref()).await;
    let fetched = SyncFetch {
        config: (*config).clone(),
        source: source.clone(),
        entries,
        plan,
        body: Some(text),
        fetched_url: fetched_source.url.clone(),
        force,
    };
    let result = {
        let _admission = state.admission_lock.lock().await;
        sync_commit(state, id, fetched, ffprobe_ready)
    };
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => {
            let message = format!("{error:#}");
            finish_error(state, id, message);
            return Err(error);
        }
    };
    if outcome.blocked {
        state.sources.update_status(id, |status| {
            status.syncing = false;
            status.needs_review = true;
            status.zero_blocked = true;
            status.error = None;
            status.duration_ms = started.elapsed().as_millis() as u64;
        });
        return Ok(SyncReport {
            blocked: true,
            ..SyncReport::default()
        });
    }
    let shrink_permille = if outcome.existing == 0 {
        0
    } else {
        (outcome.stats.removed as u64).saturating_mul(1000) / outcome.existing as u64
    };
    let finished = now_secs();
    let snapshot = state.snapshot();
    let next_sync = snapshot
        .playlist
        .sources
        .iter()
        .find(|source| source.id == id)
        .map(|source| {
            next_run_at(
                &snapshot.playlist,
                source,
                finished,
                snapshot.server.timezone_offset_hours,
            )
        })
        .unwrap_or(0);
    let pending = outcome.pending_count > 0;
    let slot_busy = state
        .quality_queue
        .slot_busy(&SlotKey::Source(id.to_string()));
    state.sources.update_status(id, |status| {
        status.syncing = false;
        status.mode = "sync".into();
        status.channels = outcome.stats.channels;
        status.groups = outcome.stats.groups;
        status.last_try = finished;
        status.last_ok = finished;
        status.last_sync = finished;
        status.added = outcome.stats.added;
        status.updated = outcome.stats.updated;
        status.removed = outcome.stats.removed;
        status.skipped_removals = outcome.stats.skipped_removals;
        status.needs_review = false;
        status.zero_blocked = false;
        status.shrink_permille = shrink_permille;
        status.duration_ms = started.elapsed().as_millis() as u64;
        status.error = None;
        status.next_sync = next_sync;
        if pending || slot_busy {
            // 保留 queued/gating 等队列进度，不用同步结果覆盖。
            return;
        }
        status.gate_phase = "done".into();
        status.gate_tested = 0;
        status.gate_admitted = 0;
        status.gate_rejected = 0;
        status.gate_removed = 0;
        status.gate_paused = false;
        status.gate_pause_reason.clear();
        status.gate_truncated = false;
        status.gate_cursor.clear();
        status.gate_remaining = 0;
        status.gate_last_at = finished;
    });
    tracing::info!(
        source = id,
        added = outcome.stats.added,
        updated = outcome.stats.updated,
        removed = outcome.stats.removed,
        skipped = outcome.stats.skipped_removals,
        pending = outcome.pending_count,
        pending_changed = outcome.pending_changed,
        generation = outcome.generation,
        source_removed = outcome.source_removed,
        "订阅同步完成（队列模式）"
    );
    Ok(SyncReport {
        blocked: false,
        stats: outcome.stats,
        shrink_permille,
        gate_paused: false,
        gate_admitted: 0,
        gate_rejected: 0,
        gate_removed: 0,
        gate_truncated: false,
    })
}

/// 同步一个源。调用方应已持有全局同步锁。
pub async fn sync_locked(
    state: &Arc<AppState>,
    id: &str,
    force: bool,
) -> anyhow::Result<SyncReport> {
    let started = Instant::now();
    let initial_config = state.snapshot();
    let Some(initial_source) = initial_config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == id)
        .cloned()
    else {
        bail!("订阅源不存在");
    };
    if initial_source.mode != "sync" {
        bail!("该源不是托管模式");
    }

    state.sources.update_status(id, |status| {
        status.mode = "sync".into();
        status.syncing = true;
        status.last_try = now_secs();
    });

    let text = match fetch(state, &initial_source, &initial_config.playlist).await {
        Ok(text) => text,
        Err(error) => {
            let message = format!("{error:#}");
            state.sources.update_status(id, |status| {
                status.syncing = false;
                status.error = Some(message.clone());
            });
            return Err(error);
        }
    };
    let entries = m3u::parse_auto(&text);
    // 抓取期间配置可能变化。取最新快照，重新规划并用它做门控。
    // 门控探测是网络 I/O，不持 admission_lock，避免阻塞质量校验。
    // 应用前再取锁，并用 revision 复核。
    let config = state.snapshot();
    if config.quality.queue_enabled && config.quality.enabled {
        return sync_queue_path(
            state,
            id,
            force,
            config,
            &initial_source,
            text,
            entries,
            started,
        )
        .await;
    }
    let Some(source) = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == id)
        .cloned()
    else {
        finish_error(state, id, "源已删除".into());
        bail!("源已删除");
    };
    if source != initial_source {
        finish_error(state, id, "源配置已变更，下一轮重试".into());
        bail!("源配置已变更，下一轮重试");
    }
    let revision = config.revision;
    let plan = plan(&config, &source, &entries);
    let existing = count_source_channels(&config, id);
    let max_channels = if source.max_channels > 0 {
        source.max_channels
    } else {
        config.playlist.sync_max_channels
    };
    if max_channels > 0 && plan.channels.len() as u64 > max_channels {
        let message = format!("计划 {} 条，超过上限 {max_channels}", plan.channels.len());
        finish_error(state, id, message.clone());
        bail!("{message}");
    }

    if plan.channels.is_empty() && existing > 0 && !config.playlist.sync_allow_empty && !force {
        state.sources.update_status(id, |status| {
            status.syncing = false;
            status.needs_review = true;
            status.zero_blocked = true;
            status.error = None;
            status.duration_ms = started.elapsed().as_millis() as u64;
        });
        return Ok(SyncReport {
            blocked: true,
            ..SyncReport::default()
        });
    }

    let gate = filter_plan(state, &config, &source, plan).await;
    // 源被停用或删除时，门控立即返回取消。先处理，不等待准入锁。
    if let GateOutcome::Paused { reason, stats, .. } = &gate {
        if reason == "cancelled" {
            let stats = stats.clone();
            let now = now_secs();
            state.sources.update_status(id, |status| {
                status.syncing = false;
                status.mode = "sync".into();
                status.last_try = now;
                status.duration_ms = started.elapsed().as_millis() as u64;
                status.error = None;
                status.gate_phase = "cancelled".into();
                status.gate_tested = stats.tested;
                status.gate_admitted = stats.admitted;
                status.gate_rejected = stats.rejected;
                status.gate_removed = 0;
                status.gate_paused = false;
                status.gate_pause_reason.clear();
                status.gate_truncated = false;
                status.gate_remaining = 0;
                status.gate_last_at = now;
            });
            tracing::info!(source = id, "同步门控已中止");
            return Ok(SyncReport {
                blocked: false,
                gate_paused: false,
                gate_admitted: stats.admitted,
                gate_rejected: stats.rejected,
                ..SyncReport::default()
            });
        }
    }
    // 探测结束后才拿准入锁。锁内只做结果提交与成员变更。
    let _admission = state.admission_lock.lock().await;
    let state_generation = state.task_store.source_generation_for(id);
    let max_existing = state
        .quality_store
        .max_source_generation(id)
        .unwrap_or_else(|error| {
            tracing::warn!(source = id, %error, "读取源结果代次失败");
            0
        });
    let removal_generation = state_generation.max(max_existing).saturating_add(1);
    let (plan, gate_results, mut gate_stats, gate_cursor, gate_truncated, gate_remaining) =
        match gate {
            GateOutcome::Paused {
                reason,
                results,
                stats,
            } => {
                let mut stale = false;
                if let Err(error) = state.commit_quality_results(&[], results, |config, results| {
                    // 探测期间配置可能被保存或质量任务修改。旧结果不得写入。
                    if config.revision != revision {
                        stale = true;
                        results.clear();
                        return Vec::new();
                    }
                    results.retain(|result| paused_result_current(config, result));
                    Vec::new()
                }) {
                    let message = format!("写入质量结果失败: {error:#}");
                    finish_error(state, id, message);
                    return Err(error);
                }
                if stale {
                    finish_error(state, id, "配置已变更，下一轮重试".into());
                    bail!("配置已变更，下一轮重试");
                }
                let still_current = state
                    .snapshot()
                    .playlist
                    .sources
                    .iter()
                    .any(|source| source.id == id && source.enabled);
                if !still_current {
                    // 门控期间源被停用或删除。保留其状态与结果，不覆盖。
                    state
                        .sources
                        .update_status(id, |status| status.syncing = false);
                    return Ok(SyncReport {
                        blocked: false,
                        gate_paused: true,
                        gate_admitted: stats.admitted,
                        gate_rejected: stats.rejected,
                        gate_removed: 0,
                        gate_truncated: false,
                        ..SyncReport::default()
                    });
                }
                let now = now_secs();
                state.sources.update_status(id, |status| {
                    status.syncing = false;
                    status.mode = "sync".into();
                    status.last_try = now;
                    status.duration_ms = started.elapsed().as_millis() as u64;
                    status.error = None;
                    status.gate_phase = "paused".into();
                    status.gate_tested = stats.tested;
                    status.gate_admitted = stats.admitted;
                    status.gate_rejected = stats.rejected;
                    status.gate_removed = 0;
                    status.gate_paused = true;
                    status.gate_pause_reason = reason.clone();
                    status.gate_truncated = false;
                    status.gate_remaining = 0;
                    status.gate_last_at = now;
                });
                tracing::warn!(
                    source = id,
                    reason,
                    tested = stats.tested,
                    "同步门控暂停，成员未变"
                );
                return Ok(SyncReport {
                    blocked: false,
                    gate_paused: true,
                    gate_admitted: stats.admitted,
                    gate_rejected: stats.rejected,
                    gate_removed: 0,
                    gate_truncated: false,
                    ..SyncReport::default()
                });
            }
            GateOutcome::Apply {
                plan,
                results,
                stats,
                cursor,
                truncated,
                remaining,
            } => (plan, results, stats, cursor, truncated, remaining),
        };

    let expected = source.clone();
    let mut applied: Option<ApplyStats> = None;
    let written = match state.mutate_admission_locked_without_hooks(&[], |config| {
        if config.revision != revision {
            bail!("配置已变更，下一轮重试");
        }
        let current = config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == id)
            .cloned();
        let Some(current) = current else {
            bail!("源已删除");
        };
        if current != expected {
            bail!("源配置已变更，下一轮重试");
        }
        let before = config
            .quality
            .enabled
            .then(|| source_channel_snapshot(config, id));
        applied = Some(apply(config, &current, &plan, &HoldSet::default()));
        let mut results = gate_results;
        // 新候选在探测时还没有 gid/cid。准入后按源键回填，结果页才能跳转。
        for result in &mut results {
            if result.scope != "sync" || (!result.gid.is_empty() && !result.cid.is_empty()) {
                continue;
            }
            let key = result.source_key.clone();
            let found = config.groups.iter().find_map(|group| {
                group
                    .channels
                    .iter()
                    .find(|channel| channel.source_id == id && channel.source_key == key)
                    .map(|channel| (group, channel))
            });
            if let Some((group, channel)) = found {
                result.gid = group.id.clone();
                result.cid = channel.id.clone();
            }
        }
        if let Some(before) = before {
            let after = source_channel_keys(config, id);
            let migrations = applied
                .as_ref()
                .map(|stats| stats.migrations.as_slice())
                .unwrap_or(&[]);
            for item in before {
                if source_channel_survived(&item.key, &after, migrations) {
                    continue;
                }
                let key = format!("sync:{id}:{}", item.key);
                if results.iter().any(|result| result.key == key) {
                    // 门控已经记录了本次移出（例如 URL 变化后 404）。
                    // 同键覆盖会丢失真实原因与指标。
                    continue;
                }
                let checked_at = now_secs() as i64;
                results.push(QualityResult {
                    key,
                    scope: "sync".into(),
                    source_id: id.to_string(),
                    source_key: item.key,
                    gid: item.gid,
                    cid: item.cid,
                    name: item.name,
                    target_group: item.target_group,
                    url_hash: item.url_hash,
                    url: item.url,
                    action: "source_removed".into(),
                    reason: "source_removed".into(),
                    ok: false,
                    checked_at,
                    measured_at: checked_at,
                    cached: false,
                    source_generation: removal_generation,
                    attempts: 0,
                    guard_scope: "source".into(),
                    ..QualityResult::default()
                });
                gate_stats.source_removed += 1;
            }
        }
        Ok(results)
    }) {
        Ok(written) => written,
        Err(error) => {
            let message = format!("{error:#}");
            finish_error(state, id, message.clone());
            return Err(error);
        }
    };
    if written
        .iter()
        .any(|result| result.action == "source_removed")
    {
        if let Err(error) =
            state
                .task_store
                .raise_source_generation(id, removal_generation, now_secs() as i64)
        {
            tracing::warn!(source = id, %error, "对齐源代次失败");
        }
    }
    let stats = applied.unwrap_or_default();
    // 键迁移后把旧结果行搬到新键，避免结果页出现重复或过期准入。
    for (old, new) in &stats.migrations {
        let new_key = format!("sync:{id}:{new}");
        let old_key = format!("sync:{id}:{old}");
        if let Err(error) = migrate_result_key(&state.quality_store, &old_key, &new_key, new) {
            tracing::warn!(source = id, %error, "迁移结果失败");
        }
    }
    if let Err(error) = state
        .quality_store
        .update_sync_locations(id, &stats.locations)
    {
        tracing::warn!(source = id, %error, "更新结果位置失败");
    }
    let shrink_permille = if existing == 0 {
        0
    } else {
        (stats.removed as u64).saturating_mul(1000) / existing as u64
    };
    let preserve_gate = state
        .quality_queue
        .slot_busy(&SlotKey::Source(id.to_string()));
    state.sources.update_status(id, |status| {
        let now = now_secs();
        status.syncing = false;
        status.mode = "sync".into();
        status.channels = stats.channels;
        status.groups = stats.groups;
        status.last_try = now;
        status.last_ok = now;
        status.last_sync = now;
        status.added = stats.added;
        status.updated = stats.updated;
        status.removed = stats.removed;
        status.skipped_removals = stats.skipped_removals;
        status.needs_review = false;
        status.zero_blocked = false;
        status.shrink_permille = shrink_permille;
        status.duration_ms = started.elapsed().as_millis() as u64;
        status.error = None;
        if preserve_gate && matches!(status.gate_phase.as_str(), "queued" | "gating" | "paused") {
            return;
        }
        status.gate_phase = "done".into();
        status.gate_tested = gate_stats.tested;
        status.gate_admitted = gate_stats.admitted;
        status.gate_rejected = gate_stats.rejected;
        status.gate_removed = gate_stats.removed;
        status.gate_paused = false;
        status.gate_pause_reason.clear();
        status.gate_truncated = gate_truncated;
        status.gate_cursor = gate_cursor.unwrap_or_default();
        status.gate_remaining = gate_remaining;
        status.gate_last_at = now;
        status.next_sync = next_run_at(
            &config.playlist,
            &expected,
            now,
            config.server.timezone_offset_hours,
        );
    });

    tracing::info!(
        source = id,
        added = stats.added,
        updated = stats.updated,
        removed = stats.removed,
        skipped = stats.skipped_removals,
        gate_tested = gate_stats.tested,
        gate_admitted = gate_stats.admitted,
        gate_rejected = gate_stats.rejected,
        gate_removed = gate_stats.removed,
        "订阅同步完成"
    );
    Ok(SyncReport {
        blocked: false,
        stats,
        shrink_permille,
        gate_paused: false,
        gate_admitted: gate_stats.admitted,
        gate_rejected: gate_stats.rejected,
        gate_removed: gate_stats.removed,
        gate_truncated,
    })
}

/// 同步一个源。内部获取全局同步锁。
pub async fn sync_source(
    state: &Arc<AppState>,
    id: &str,
    force: bool,
) -> anyhow::Result<SyncReport> {
    let _guard = state.sync_lock.lock().await;
    sync_locked(state, id, force).await
}

/// 启动调度器。每 60 秒检查一次，启动后等待 30 秒。
pub fn spawn(state: Arc<AppState>) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let mut failures: HashMap<String, u32> = HashMap::new();
        loop {
            run_due(&state, &mut failures).await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

async fn run_due(state: &Arc<AppState>, failures: &mut HashMap<String, u32>) {
    let config = state.snapshot();
    if !config.playlist.sync_enabled {
        return;
    }
    let now = now_secs();
    let statuses = state.sources.statuses();
    let offset = config.server.timezone_offset_hours;
    let mut due: Vec<(String, bool)> = Vec::new();
    for source in &config.playlist.sources {
        if !source.enabled || source.mode != "sync" {
            continue;
        }
        let status = statuses.get(&source.id).cloned().unwrap_or_default();
        let source_state = state.task_store.source_state(&source.id).ok().flatten();
        let resync_due = source_state
            .as_ref()
            .is_some_and(|row| row.resync_due != 0 && row.resync_due <= now as i64);
        if resync_due {
            let recovery_wait = source_state.as_ref().is_some_and(|row| {
                row.recovery_next_due != 0 && row.recovery_next_due > now as i64
            });
            if recovery_wait {
                continue;
            }
            due.push((source.id.clone(), true));
            continue;
        }
        if status.error.is_none() {
            failures.remove(&source.id);
        }
        if matches!(schedule_of(&config.playlist, source), Schedule::Interval(_))
            && status.last_try > 0
            && status.error.is_some()
        {
            let attempt = *failures.get(&source.id).unwrap_or(&0);
            let backoff = backoff_secs(attempt);
            if now < status.last_try.saturating_add(backoff) {
                continue;
            }
        } else if now < next_run_at(&config.playlist, source, status.last_try, offset) {
            continue;
        }
        due.push((source.id.clone(), false));
    }

    for (id, is_resync) in due {
        match sync_source(state, &id, false).await {
            Ok(report) if report.blocked => {
                failures.remove(&id);
                if is_resync {
                    let attempts = state
                        .task_store
                        .record_recovery_failure(&id, now_secs() as i64)
                        .unwrap_or(0);
                    tracing::warn!(
                        source = %id,
                        attempt = attempts,
                        "空清单拦截，恢复同步退避等待确认"
                    );
                } else {
                    tracing::warn!(source = %id, "空清单拦截，等待确认");
                }
            }
            Ok(_) => {
                failures.remove(&id);
                if is_resync {
                    if let Err(error) = state.task_store.clear_recovery(&id, now_secs() as i64) {
                        tracing::warn!(source = %id, %error, "清除源恢复标记失败");
                    }
                }
            }
            Err(error) => {
                if is_resync {
                    let attempts = state
                        .task_store
                        .record_recovery_failure(&id, now_secs() as i64)
                        .unwrap_or(0);
                    tracing::warn!(
                        source = %id,
                        %error,
                        attempt = attempts,
                        "恢复同步失败"
                    );
                } else {
                    let attempt = failures.entry(id.clone()).or_insert(0);
                    *attempt += 1;
                    tracing::warn!(source = %id, %error, attempt = *attempt, "订阅同步失败");
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// 调度种类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Schedule {
    Interval(u64),
    /// 当天分钟数，升序去重。
    Daily(Vec<u32>),
}

/// 取源的生效调度。`inherit` 用全局默认。
pub fn schedule_of(playlist: &PlaylistCfg, source: &PlaylistSource) -> Schedule {
    let kind = match source.schedule.trim() {
        "interval" | "daily" => source.schedule.trim(),
        _ => playlist.sync_schedule.trim(),
    };
    if kind == "daily" {
        let mut times: Vec<u32> = crate::config::effective_daily_times(playlist, source)
            .iter()
            .filter_map(|value| parse_hhmm(value).map(|(hour, minute)| hour * 60 + minute))
            .collect();
        times.sort_unstable();
        times.dedup();
        return Schedule::Daily(times);
    }
    let secs = if source.sync_interval_secs > 0 {
        source.sync_interval_secs
    } else {
        playlist.sync_interval_secs
    }
    .max(300);
    Schedule::Interval(secs)
}

/// 下一次计划执行时间。`last_try = 0` 表示从未执行，返回 0。
pub fn next_run_at(
    playlist: &PlaylistCfg,
    source: &PlaylistSource,
    last_try: u64,
    offset_hours: i32,
) -> u64 {
    if last_try == 0 {
        return 0;
    }
    match schedule_of(playlist, source) {
        Schedule::Interval(secs) => last_try.saturating_add(secs),
        Schedule::Daily(times) => next_daily_after(last_try, offset_hours, &times),
    }
}

/// 每天多个时间点的下一次本地时间，返回 Unix 秒。
///
/// 取严格晚于 `last` 的最近时刻；全部已过则取明天最早。
pub fn next_daily_after(last: u64, offset_hours: i32, times: &[u32]) -> u64 {
    if times.is_empty() {
        return last.saturating_add(86_400);
    }
    let offset = i64::from(offset_hours) * 3600;
    let local = last as i64 + offset;
    let day = local.div_euclid(86_400);
    let mut best: Option<i64> = None;
    for minute in times {
        let mut target = day * 86_400 + i64::from(*minute) * 60;
        if target <= local {
            target += 86_400;
        }
        best = Some(best.map_or(target, |current| current.min(target)));
    }
    let unix = best.unwrap_or(local) - offset;
    unix.max(0) as u64
}

/// 失败退避：1、2、4… 分钟，上限 60 分钟。
pub fn backoff_secs(attempts: u32) -> u64 {
    let shift = attempts.min(6);
    60u64.saturating_mul(1u64 << shift).min(3600)
}

pub(crate) fn parse_hhmm(value: &str) -> Option<(u32, u32)> {
    let (hour, minute) = value.trim().split_once(':')?;
    let hour = hour.parse::<u32>().ok()?;
    let minute = minute.parse::<u32>().ok()?;
    (hour < 24 && minute < 60).then_some((hour, minute))
}

/// 本源当前物化的频道数。
pub fn content_count(config: &Config, id: &str) -> usize {
    count_source_channels(config, id)
}

/// 把源的内容转为手工。保留分组与频道，只断开来源关系。
pub fn detach_source(config: &mut Config, id: &str) -> usize {
    let mut count = 0;
    for group in &mut config.groups {
        for channel in &mut group.channels {
            if channel.source_id == id {
                channel.source_id.clear();
                channel.source_key.clear();
                channel.sync_follow = true;
                channel.extra.remove("match_rule");
                channel.set_mode_source(crate::config::model::MODE_SOURCE_MANUAL);
                count += 1;
            }
        }
    }
    cleanup_sync_groups(&mut config.groups);
    count
}

/// 删除源的内容，并清理空分组。
pub fn remove_source_content(config: &mut Config, id: &str) -> usize {
    let mut count = 0;
    for group in &mut config.groups {
        let before = group.channels.len();
        group.channels.retain(|channel| channel.source_id != id);
        count += before - group.channels.len();
    }
    cleanup_sync_groups(&mut config.groups);
    count
}

/// 把一个频道的来源清空，转为手工。
pub fn detach_channel(config: &mut Config, gid: &str, cid: &str) -> bool {
    let mut found = false;
    if let Some(group) = config.group_mut(gid) {
        if let Some(channel) = group.channels.iter_mut().find(|channel| channel.id == cid) {
            channel.source_id.clear();
            channel.source_key.clear();
            channel.sync_follow = true;
            channel.extra.remove("match_rule");
            channel.set_mode_source(crate::config::model::MODE_SOURCE_MANUAL);
            found = true;
        }
    }
    if found {
        cleanup_sync_groups(&mut config.groups);
    }
    found
}

/// 把一个分组转为手工。只断开本分组的来源频道。
///
/// 多源并入同一组时，其他源的频道保持跟随，不能一起断开。
pub fn detach_group(config: &mut Config, gid: &str) -> bool {
    let Some(group) = config.group_mut(gid) else {
        return false;
    };
    // 旧分组可能没有归属源。组内只有一个来源时按它断开；多源时保守处理。
    let owner = if group.source_id.is_empty() {
        let mut ids: HashSet<&str> = group
            .channels
            .iter()
            .filter(|channel| !channel.source_id.is_empty())
            .map(|channel| channel.source_id.as_str())
            .collect();
        if ids.len() == 1 {
            ids.drain().next().unwrap_or_default().to_string()
        } else {
            String::new()
        }
    } else {
        group.source_id.clone()
    };
    group.origin = "manual".into();
    group.source_id.clear();
    group.source_group.clear();
    clear_sync_markers(group);
    for channel in &mut group.channels {
        if owner.is_empty() || channel.source_id != owner {
            continue;
        }
        channel.source_id.clear();
        channel.source_key.clear();
        channel.sync_follow = true;
        channel.extra.remove("match_rule");
        channel.set_mode_source(crate::config::model::MODE_SOURCE_MANUAL);
    }
    true
}

/// 两个频道的上游字段是否不同。
pub fn upstream_differs(a: &Channel, b: &Channel) -> bool {
    a.name != b.name
        || a.url != b.url
        || a.headers != b.headers
        || extra_str(a, "tvg_id") != extra_str(b, "tvg_id")
        || extra_str(a, "tvg_name") != extra_str(b, "tvg_name")
        || extra_str(a, "tvg_logo") != extra_str(b, "tvg_logo")
        || extra_str(a, "group_title") != extra_str(b, "group_title")
}

/// 把一个频道键加入源排除列表。重复时不写。
///
/// 同源内 `tvg-id` 不唯一时改用 `idname:`（id + 名称）；名称也相同时
/// 才退回 `url:`。这样上游换地址或被手工改地址后，已删频道不会回流。
pub fn exclude_channel(config: &mut Config, channel: &Channel) {
    let index = exclude_index(config);
    exclude_with_index(config, channel, &index);
}

/// 批量写入排除键。先建一次索引，删除大组时避免 O(频道数²)。
pub fn exclude_channels(config: &mut Config, channels: &[Channel]) {
    let index = exclude_index(config);
    for channel in channels {
        exclude_with_index(config, channel, &index);
    }
}

/// 排除判定需要的计数：同源同 id、同源同 id 同名称。
#[derive(Default)]
struct ExcludeIndex {
    ids: HashMap<(String, String), usize>,
    names: HashMap<(String, String, String), usize>,
}

fn exclude_index(config: &Config) -> ExcludeIndex {
    let mut index = ExcludeIndex::default();
    for group in &config.groups {
        for channel in &group.channels {
            if channel.source_id.is_empty() {
                continue;
            }
            let Some(id) = trim_opt(channel.extra.get("tvg_id").and_then(Value::as_str)) else {
                continue;
            };
            let id = id.to_lowercase();
            *index
                .ids
                .entry((channel.source_id.clone(), id.clone()))
                .or_insert(0) += 1;
            let name = crate::naming::channel_upstream_name(channel)
                .trim()
                .to_lowercase();
            if !name.is_empty() {
                *index
                    .names
                    .entry((channel.source_id.clone(), id, name))
                    .or_insert(0) += 1;
            }
        }
    }
    index
}

fn exclude_with_index(config: &mut Config, channel: &Channel, index: &ExcludeIndex) {
    if channel.source_id.is_empty() || channel.source_key.is_empty() {
        return;
    }
    let tvg_id = trim_opt(channel.extra.get("tvg_id").and_then(Value::as_str));
    let pattern = match tvg_id {
        Some(id) => {
            let source_id = channel.source_id.clone();
            let lower = id.to_lowercase();
            let name = crate::naming::channel_upstream_name(channel)
                .trim()
                .to_lowercase();
            if index
                .ids
                .get(&(source_id.clone(), lower.clone()))
                .copied()
                .unwrap_or(0)
                <= 1
            {
                Some(format!("id:{}", subs::escape_glob(&lower)))
            } else if !name.is_empty()
                && index
                    .names
                    .get(&(source_id, lower.clone(), name.clone()))
                    .copied()
                    .unwrap_or(0)
                    <= 1
            {
                Some(format!("idname:{lower}\u{1f}{name}"))
            } else {
                let url = channel.url.trim();
                (!url.is_empty()).then(|| format!("url:{url}"))
            }
        }
        None => {
            let url = channel.url.trim();
            (!url.is_empty()).then(|| format!("url:{url}"))
        }
    };
    let Some(pattern) = pattern else {
        return;
    };
    let source_id = channel.source_id.clone();
    if let Some(source) = config
        .playlist
        .sources
        .iter_mut()
        .find(|source| source.id == source_id)
    {
        // 删除频道时清除该频道的保留/排除/名称覆盖。
        // 否则旧的 `keep` 会盖过刚写入的 `exclude`，让频道复活。
        crate::naming::remove_override_for_channel(source, channel);
        if !source.exclude.iter().any(|item| item == &pattern) {
            source.exclude.push(pattern);
        }
    }
}

/// 同步分组清理。
///
/// 空组删除。只剩手工或固定频道的组转为手工。归属源已消失时改挂第一个
/// 仍在跟随的来源。
fn cleanup_sync_groups(groups: &mut Vec<Group>) {
    let mut idx = groups.len();
    while idx > 0 {
        idx -= 1;
        if groups[idx].origin != "sync" {
            continue;
        }
        if groups[idx].channels.is_empty() {
            groups.remove(idx);
            continue;
        }
        let following = groups[idx]
            .channels
            .iter()
            .find(|channel| channel.sync_follow && !channel.source_id.is_empty())
            .map(|channel| channel.source_id.clone());
        match following {
            Some(source_id) => {
                if groups[idx].source_id != source_id {
                    groups[idx].source_id = source_id;
                    groups[idx].source_group.clear();
                    clear_sync_markers(&mut groups[idx]);
                }
            }
            None => {
                groups[idx].origin = "manual".into();
                groups[idx].source_id.clear();
                groups[idx].source_group.clear();
                clear_sync_markers(&mut groups[idx]);
            }
        }
    }
}

fn finish_error(state: &Arc<AppState>, id: &str, message: String) {
    state.sources.update_status(id, |status| {
        status.syncing = false;
        status.last_try = now_secs();
        status.error = Some(message);
    });
}

fn count_source_channels(config: &Config, id: &str) -> usize {
    config
        .groups
        .iter()
        .flat_map(|group| group.channels.iter())
        .filter(|channel| channel.source_id == id)
        .count()
}

/// 分组显示名前缀。空值表示保留源里的原名。
///
/// 控制字符会截断 `#EXTINF`，所以在这里再清一次。
fn prefix_for(source: &PlaylistSource) -> String {
    let prefix: String = source
        .group_prefix
        .chars()
        .filter(|ch| !ch.is_control())
        .collect();
    if prefix.trim().is_empty() {
        String::new()
    } else {
        prefix
    }
}

fn position_for<'a>(source: &'a PlaylistSource, playlist: &'a PlaylistCfg) -> &'a str {
    if source.position.trim().is_empty() {
        playlist.merge_position.trim()
    } else {
        source.position.trim()
    }
}

fn mode_for(source: &PlaylistSource, dash: bool) -> String {
    crate::config::model::mode_for_source(&source.playback_mode, dash)
}

/// 频道模式的来源标记。记录创建时的源模式。
fn source_mode_marker(source: &PlaylistSource) -> String {
    crate::config::model::source_mode_marker(&source.playback_mode)
}

/// 源仍是 `auto` 时，只在 URL 类型变化后重算频道模式。
fn refresh_source_mode(
    source: &PlaylistSource,
    channel: &mut Channel,
    planned: &PlannedChannel,
    old_dash: bool,
) {
    if channel.mode_source() != "sync:auto" {
        return;
    }
    if !matches!(source.playback_mode.trim(), "" | "auto") {
        return;
    }
    if old_dash == planned.dash {
        return;
    }
    channel.mode = Some(mode_for(source, planned.dash));
}

/// 按源默认回填未设置模式的同步频道。
pub fn backfill_modes(
    config: &mut Config,
    source_id: &str,
) -> (usize, std::collections::BTreeMap<String, usize>) {
    let Some(source) = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == source_id && source.mode == "sync")
    else {
        return (0, std::collections::BTreeMap::new());
    };
    let marker = source_mode_marker(source);
    let mut updated = 0;
    let mut modes = std::collections::BTreeMap::new();
    for group in &mut config.groups {
        for channel in &mut group.channels {
            if !is_backfill_candidate(channel, source_id) {
                continue;
            }
            let mode = mode_for(source, crate::config::model::is_dash_url(&channel.url));
            channel.mode = Some(mode.clone());
            channel.set_mode_source(&marker);
            *modes.entry(mode).or_insert(0) += 1;
            updated += 1;
        }
    }
    (updated, modes)
}

/// 回填候选：同源、未设模式、仍在跟随、未由管理员接管。
fn is_backfill_candidate(channel: &Channel, source_id: &str) -> bool {
    channel.source_id == source_id
        && channel.mode.is_none()
        && channel.sync_follow
        && channel.mode_source() != crate::config::model::MODE_SOURCE_MANUAL
}

/// 当前配置下可回填的频道数。面板显示按钮前使用。
pub fn backfill_count(config: &Config, source_id: &str) -> usize {
    let sync_source = config
        .playlist
        .sources
        .iter()
        .any(|source| source.id == source_id && source.mode == "sync");
    if !sync_source {
        return 0;
    }
    config
        .groups
        .iter()
        .flat_map(|group| group.channels.iter())
        .filter(|channel| is_backfill_candidate(channel, source_id))
        .count()
}

fn format_for(source: &PlaylistSource, dash: bool) -> String {
    match source.format.trim() {
        "" | "auto" => {
            if dash {
                "mpd".into()
            } else {
                "hls".into()
            }
        }
        other => other.to_string(),
    }
}

fn stable_key(entry: &Entry, original: &str) -> String {
    if let Some(id) = trim_opt(entry.tvg_id.as_deref()) {
        return format!("id:{}", id.to_lowercase());
    }
    let name = entry.name.trim();
    if !name.is_empty() {
        return format!(
            "name:{}\u{1f}{}",
            original.trim().to_lowercase(),
            name.to_lowercase()
        );
    }
    format!("url:{}", url_digest(entry.url.trim()))
}

/// URL 的十六进制摘要。结果与稳定键不保存完整地址。
fn url_digest(url: &str) -> String {
    hex::encode(Sha256::digest(url.trim().as_bytes()))
}

/// 重复键的稳定后缀：URL 前 8 位十六进制摘要。
///
/// 用 URL 而不是序号，上游重排或删除同组条目时身份不互换。
fn key_suffix(url: &str) -> String {
    let digest = Sha256::digest(url.as_bytes());
    hex::encode(&digest[..4])
}

/// 重复键去掉 `#<8 位 hex>` 后缀。
///
/// 后缀由 URL 生成。上游地址变化时后缀跟着变，用基键配对可保留频道身份。
fn key_base(key: &str) -> &str {
    if let Some((head, tail)) = key.rsplit_once('#') {
        if tail.len() == 8 && tail.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return head;
        }
    }
    key
}

/// 已物化频道的最小匹配信息。
#[derive(Clone, Copy)]
struct ExistingRef<'a> {
    key: &'a str,
    name: &'a str,
    url: &'a str,
}

/// 给每个已物化频道配对计划下标。
///
/// 顺序：精确键 → 键族内名称与地址相同 → 键族内按顺序。
/// 内容匹配优先，删除同 id 的其他条目时不会把存活频道的身份换掉。
fn pair_channels(existing: &[ExistingRef<'_>], plan: &Plan) -> Vec<Option<usize>> {
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut families: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, channel) in plan.channels.iter().enumerate() {
        families
            .entry(key_base(&channel.key).to_string())
            .or_default()
            .push(idx);
        index.insert(channel.key.clone(), idx);
    }

    let mut pairs = vec![None; existing.len()];
    let mut matched: HashSet<usize> = HashSet::new();
    for (slot, item) in existing.iter().enumerate() {
        if let Some(&idx) = index.get(item.key) {
            if matched.insert(idx) {
                pairs[slot] = Some(idx);
            }
        }
    }
    for slot in 0..existing.len() {
        if pairs[slot].is_some() {
            continue;
        }
        let family = key_base(existing[slot].key);
        let Some(candidates) = families.get(family) else {
            continue;
        };
        let item = existing[slot];
        if let Some(&idx) = candidates.iter().find(|&&idx| {
            !matched.contains(&idx)
                && plan.channels[idx].name == item.name
                && plan.channels[idx].url == item.url
        }) {
            matched.insert(idx);
            pairs[slot] = Some(idx);
        }
    }
    for slot in 0..existing.len() {
        if pairs[slot].is_some() {
            continue;
        }
        let family = key_base(existing[slot].key);
        let Some(candidates) = families.get(family) else {
            continue;
        };
        if let Some(&idx) = candidates.iter().find(|&&idx| !matched.contains(&idx)) {
            matched.insert(idx);
            pairs[slot] = Some(idx);
        }
    }
    pairs
}

/// 给门控与 apply 共用的现有频道配对。
///
/// 键族、基键与名称+URL 的配对逻辑只能有一份。否则重复键变化或键迁移时，
/// 门控会把已准入频道当成新候选，apply 却仍按旧频道更新。
pub(crate) fn pair_source_channels<'a>(
    config: &'a Config,
    source_id: &str,
    plan: &Plan,
) -> Vec<Option<(&'a Group, &'a Channel)>> {
    let mut refs: Vec<ExistingRef<'a>> = Vec::new();
    let mut channels: Vec<(&'a Group, &'a Channel)> = Vec::new();
    for group in &config.groups {
        for channel in &group.channels {
            if channel.source_id != source_id || channel.source_key.is_empty() {
                continue;
            }
            refs.push(ExistingRef {
                key: &channel.source_key,
                name: &channel.name,
                url: &channel.url,
            });
            channels.push((group, channel));
        }
    }
    // `pair_channels` 按现有频道槽位索引，值是计划频道下标。
    // 门控按计划频道遍历，因此要反转为计划下标索引。
    let mut paired = vec![None; plan.channels.len()];
    for (slot, pair) in pair_channels(&refs, plan).into_iter().enumerate() {
        if let Some(plan_index) = pair {
            paired[plan_index] = Some(channels[slot]);
        }
    }
    paired
}

fn channel_id_base(entry: &Entry, key: &str) -> String {
    if let Some(id) = trim_opt(entry.tvg_id.as_deref()) {
        if id.len() <= 64
            && id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        {
            return id.to_string();
        }
    }
    format!("s-{}", short_hash(key))
}

fn display_name(entry: &Entry) -> String {
    // `#EXTINF` 逗号后的名称是播放器与面板的显示名。
    // `tvg-name` 是 EPG 匹配用的元数据，可能丢掉 `(字幕)`、`4K` 等后缀。
    let name = entry.name.trim();
    if !name.is_empty() {
        return name.to_string();
    }
    trim_opt(entry.tvg_name.as_deref()).unwrap_or_else(|| {
        let digest = url_digest(entry.url.trim());
        format!("频道-{}", &digest[..8])
    })
}

fn trim_opt(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn split_header(raw: &str) -> Option<(&str, &str)> {
    let (name, value) = raw.split_once(':')?;
    let name = name.trim();
    let value = value.trim();
    (!name.is_empty() && !value.is_empty()).then_some((name, value))
}

fn entry_headers(entry: &Entry) -> Vec<Value> {
    let mut headers = Vec::new();
    let mut push = |name: &str, value: &str| {
        headers.push(serde_json::json!({ "name": name, "value": value }));
    };
    if let Some(value) = trim_opt(entry.user_agent.as_deref()) {
        push("User-Agent", &value);
    }
    if let Some(value) = trim_opt(entry.referer.as_deref()) {
        push("Referer", &value);
    }
    for (name, value) in &entry.headers {
        push(name, value);
    }
    headers
}

fn short_hash(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    hex::encode(&hasher.finalize()[..4])
}

fn unique_group_id(groups: &[Group], name: &str) -> String {
    let base = {
        let id = m3u::group_id(name);
        if id.is_empty() {
            format!("s-{}", short_hash(name))
        } else {
            id
        }
    };
    let mut id = base.clone();
    let mut suffix = 2;
    while groups.iter().any(|group| group.id == id) {
        id = format!("{base}-{suffix}");
        suffix += 1;
    }
    id
}

fn unique_channel_id(group: &Group, base: &str) -> String {
    let mut id = base.to_string();
    let mut suffix = 2;
    while group.channels.iter().any(|channel| channel.id == id) {
        id = format!("{base}-{suffix}");
        suffix += 1;
    }
    id
}

fn build_channel(source: &PlaylistSource, planned: &PlannedChannel, id: String) -> Channel {
    let mut channel = Channel {
        id,
        name: planned.name.clone(),
        source_name: planned.source_name.clone(),
        url: planned.url.clone(),
        mode: Some(mode_for(source, planned.dash)),
        headers: planned.headers.clone(),
        source_id: source.id.clone(),
        source_key: planned.key.clone(),
        sync_follow: true,
        ..Channel::default()
    };
    channel.set_mode_source(&source_mode_marker(source));
    write_upstream(&mut channel, planned);
    channel
}

fn planned_epg_fields(planned: &PlannedChannel) -> (Option<String>, Option<String>) {
    crate::naming::synced_epg_names(
        &planned.name,
        &planned.source_name,
        planned.tvg_name.as_deref(),
    )
}

fn write_upstream(channel: &mut Channel, planned: &PlannedChannel) {
    channel.name = planned.name.clone();
    channel.source_name = planned.source_name.clone();
    channel.url = planned.url.clone();
    channel.headers = planned.headers.clone();
    let (tvg_name, source_tvg_name) = planned_epg_fields(planned);
    set_extra(channel, "tvg_id", planned.tvg_id.as_deref());
    set_extra(channel, "tvg_name", tvg_name.as_deref());
    match source_tvg_name {
        Some(value) => {
            channel.extra.insert(
                crate::naming::SOURCE_TVG_NAME_KEY.to_string(),
                Value::String(value),
            );
        }
        None => {
            channel.extra.remove(crate::naming::SOURCE_TVG_NAME_KEY);
        }
    }
    set_extra(channel, "tvg_logo", planned.tvg_logo.as_deref());
    set_extra(channel, "group_title", Some(planned.source_group.as_str()));
    set_extra(channel, "match_rule", Some(planned.match_rule.as_str()));
}

fn set_extra(channel: &mut Channel, key: &str, value: Option<&str>) {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => {
            channel
                .extra
                .insert(key.to_string(), Value::String(value.to_string()));
        }
        None => {
            channel.extra.remove(key);
        }
    }
}

fn extra_str<'a>(channel: &'a Channel, key: &str) -> &'a str {
    channel
        .extra
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
}

fn update_fields(source: &PlaylistSource, channel: &mut Channel, planned: &PlannedChannel) -> bool {
    let old_dash = crate::config::model::is_dash_url(&channel.url);
    let changed = !same_upstream(channel, planned);
    if changed {
        write_upstream(channel, planned);
    }
    refresh_source_mode(source, channel, planned, old_dash);
    changed
}

fn same_upstream(channel: &Channel, planned: &PlannedChannel) -> bool {
    let (tvg_name, source_tvg_name) = planned_epg_fields(planned);
    channel.name == planned.name
        && channel.source_name == planned.source_name
        && channel.url == planned.url
        && channel.headers == planned.headers
        && extra_str(channel, "tvg_id") == planned.tvg_id.as_deref().unwrap_or("")
        && extra_str(channel, "tvg_name") == tvg_name.as_deref().unwrap_or("")
        && channel
            .extra
            .get(crate::naming::SOURCE_TVG_NAME_KEY)
            .and_then(Value::as_str)
            == source_tvg_name.as_deref()
        && extra_str(channel, "tvg_logo") == planned.tvg_logo.as_deref().unwrap_or("")
        && extra_str(channel, "group_title") == planned.source_group
        && extra_str(channel, "match_rule") == planned.match_rule.trim()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

/// 读源状态。缺省值带 `mode`。
pub fn status_of(statuses: &HashMap<String, SourceStatus>, id: &str, mode: &str) -> SourceStatus {
    let mut status = statuses.get(id).cloned().unwrap_or_default();
    if status.mode.is_empty() {
        status.mode = mode.to_string();
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, group: &str, id: &str, url: &str) -> Entry {
        Entry {
            name: name.into(),
            url: url.into(),
            tvg_id: Some(id.into()),
            group_title: Some(group.into()),
            ..Entry::default()
        }
    }

    fn source() -> PlaylistSource {
        PlaylistSource {
            id: "s1".into(),
            name: "上游".into(),
            url: "http://up/source.m3u".into(),
            mode: "sync".into(),
            unlisted_groups: "keep".into(),
            ..PlaylistSource::default()
        }
    }

    fn config_with_source() -> Config {
        let mut config = Config::default();
        config.playlist.sources.push(source());
        config
    }

    fn urls(entries: &[(&str, &str, &str)]) -> Vec<Entry> {
        entries
            .iter()
            .map(|(name, group, url)| entry(name, group, name, url))
            .collect()
    }

    /// 生成计划并应用。测试辅助：避免同时借用配置。
    fn run(config: &mut Config, source: &PlaylistSource, entries: &[Entry]) -> ApplyStats {
        let plan = plan(config, source, entries);
        apply(config, source, &plan, &HoldSet::default())
    }

    #[test]
    fn sync_creates_channel_with_source_mode() {
        let mut config = config_with_source();
        let mut source = source();
        source.playback_mode = "redirect".into();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);

        let channel = &config.groups[0].channels[0];
        assert_eq!(channel.mode.as_deref(), Some("redirect"));
        assert_eq!(channel.mode_source(), "sync:redirect");
    }

    #[test]
    fn sync_creates_passthrough_channel_and_group() {
        let mut config = config_with_source();
        let mut source = source();
        source.playback_mode = "passthrough".into();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);

        assert_eq!(config.groups[0].mode, "passthrough");
        let channel = &config.groups[0].channels[0];
        assert_eq!(channel.mode.as_deref(), Some("passthrough"));
        assert_eq!(channel.mode_source(), "sync:passthrough");
    }

    #[test]
    fn passthrough_source_does_not_rewrite_existing_channel_mode() {
        let mut config = config_with_source();
        let mut source = source();
        run(
            &mut config,
            &source,
            &urls(&[("c1", "央视", "http://up/c1.m3u8")]),
        );
        assert_eq!(config.groups[0].channels[0].mode.as_deref(), Some("proxy"));

        source.playback_mode = "passthrough".into();
        run(
            &mut config,
            &source,
            &urls(&[("c1", "央视", "http://up/c1.m3u8")]),
        );
        let channel = &config.groups[0].channels[0];
        assert_eq!(channel.mode.as_deref(), Some("proxy"));
        assert_eq!(channel.mode_source(), "sync:auto");
    }

    #[test]
    fn auto_mode_recomputes_only_on_url_type_change() {
        let mut config = config_with_source();
        let mut source = source();
        source.playback_mode = "auto".into();
        let hls = urls(&[("hls", "混合", "http://up/live.m3u8")]);
        run(&mut config, &source, &hls);
        assert_eq!(config.groups[0].channels[0].mode.as_deref(), Some("proxy"));

        // 安全修复写入的 redirect 不应在 URL 未变时被改成 proxy。
        config.groups[0].channels[0].mode = Some("redirect".into());
        run(&mut config, &source, &hls);
        assert_eq!(
            config.groups[0].channels[0].mode.as_deref(),
            Some("redirect")
        );

        // URL 类型变化后按新类型重算。
        let dash = urls(&[("hls", "混合", "http://up/live.mpd")]);
        run(&mut config, &source, &dash);
        assert_eq!(config.groups[0].channels[0].mode.as_deref(), Some("dash"));
        assert_eq!(config.groups[0].channels[0].mode_source(), "sync:auto");
    }

    #[test]
    fn auto_source_stamps_each_channel_by_url() {
        let mut config = config_with_source();
        let mut source = source();
        source.playback_mode = "auto".into();
        let entries = urls(&[
            ("hls", "混合", "http://up/live.m3u8"),
            ("dash", "混合", "http://up/live.mpd"),
        ]);
        run(&mut config, &source, &entries);

        let modes: Vec<_> = config.groups[0]
            .channels
            .iter()
            .map(|channel| channel.mode.as_deref().unwrap_or(""))
            .collect();
        assert!(modes.contains(&"proxy"), "{modes:?}");
        assert!(modes.contains(&"dash"), "{modes:?}");
        assert!(config.groups[0]
            .channels
            .iter()
            .all(|channel| channel.mode_source() == "sync:auto"));
    }

    #[test]
    fn auto_mode_reevaluates_when_source_stays_auto() {
        let mut config = config_with_source();
        let mut source = source();
        source.playback_mode = "auto".into();
        run(
            &mut config,
            &source,
            &urls(&[("c1", "央视", "http://up/c1.m3u8")]),
        );
        assert_eq!(config.groups[0].channels[0].mode.as_deref(), Some("proxy"));

        run(
            &mut config,
            &source,
            &urls(&[("c1", "央视", "http://up/c1.mpd")]),
        );
        assert_eq!(config.groups[0].channels[0].mode.as_deref(), Some("dash"));
    }

    #[test]
    fn source_mode_change_does_not_rewrite_existing_auto_channel() {
        let mut config = config_with_source();
        let mut source = source();
        source.playback_mode = "auto".into();
        run(
            &mut config,
            &source,
            &urls(&[("c1", "央视", "http://up/c1.m3u8")]),
        );
        assert_eq!(config.groups[0].channels[0].mode.as_deref(), Some("proxy"));

        source.playback_mode = "redirect".into();
        run(
            &mut config,
            &source,
            &urls(&[("c1", "央视", "http://up/c1.m3u8")]),
        );
        assert_eq!(config.groups[0].channels[0].mode.as_deref(), Some("proxy"));
    }

    #[test]
    fn sync_does_not_overwrite_manual_mode() {
        let mut config = config_with_source();
        let source = source();
        run(
            &mut config,
            &source,
            &urls(&[("c1", "央视", "http://up/c1.m3u8")]),
        );
        config.groups[0].channels[0].mode = Some("rewrite".into());
        config.groups[0].channels[0].set_mode_source("manual");

        run(
            &mut config,
            &source,
            &urls(&[("c1", "央视", "http://up/c1.mpd")]),
        );
        assert_eq!(
            config.groups[0].channels[0].mode.as_deref(),
            Some("rewrite")
        );
    }

    #[test]
    fn detach_channel_marks_mode_manual() {
        let mut config = config_with_source();
        let source = source();
        run(
            &mut config,
            &source,
            &urls(&[("c1", "央视", "http://up/c1.m3u8")]),
        );
        let gid = config.groups[0].id.clone();
        assert!(detach_channel(&mut config, &gid, "c1"));
        let channel = &config.groups[0].channels[0];
        assert_eq!(channel.mode_source(), "manual");
        assert!(channel.mode.is_some());
    }

    #[test]
    fn backfill_passthrough_stamps_unset_channels() {
        let mut config = config_with_source();
        let mut source = source();
        source.playback_mode = "passthrough".into();
        config.playlist.sources = vec![source];
        config.groups.push(Group {
            id: "g".into(),
            mode: "rewrite".into(),
            channels: vec![Channel {
                id: "unset".into(),
                url: "http://up/a.m3u8".into(),
                source_id: "s1".into(),
                sync_follow: true,
                ..Channel::default()
            }],
            ..Group::default()
        });

        let (updated, modes) = backfill_modes(&mut config, "s1");

        assert_eq!(updated, 1);
        assert_eq!(modes.get("passthrough"), Some(&1));
        let channel = &config.groups[0].channels[0];
        assert_eq!(channel.mode.as_deref(), Some("passthrough"));
        assert_eq!(channel.mode_source(), "sync:passthrough");
    }

    #[test]
    fn backfill_stamps_only_pre_feature_channels() {
        let mut config = config_with_source();
        let mut source = source();
        source.playback_mode = "redirect".into();
        config.playlist.sources = vec![source.clone()];
        config.groups.push(Group {
            id: "g".into(),
            mode: "rewrite".into(),
            channels: vec![
                Channel {
                    id: "unset".into(),
                    url: "http://up/a.m3u8".into(),
                    source_id: "s1".into(),
                    sync_follow: true,
                    ..Channel::default()
                },
                Channel {
                    id: "manual-inherit".into(),
                    url: "http://up/b.m3u8".into(),
                    source_id: "s1".into(),
                    sync_follow: true,
                    ..Channel::default()
                },
                Channel {
                    id: "override".into(),
                    url: "http://up/c.m3u8".into(),
                    mode: Some("proxy".into()),
                    source_id: "s1".into(),
                    sync_follow: true,
                    ..Channel::default()
                },
            ],
            ..Group::default()
        });
        config.groups[0].channels[1].set_mode_source("manual");

        assert_eq!(backfill_count(&config, "s1"), 1);
        let (updated, modes) = backfill_modes(&mut config, "s1");

        assert_eq!(updated, 1);
        assert_eq!(backfill_count(&config, "s1"), 0);
        assert_eq!(modes.get("redirect"), Some(&1));
        assert_eq!(
            config.groups[0].channels[0].mode.as_deref(),
            Some("redirect")
        );
        assert!(config.groups[0].channels[1].mode.is_none());
        assert_eq!(config.groups[0].channels[2].mode.as_deref(), Some("proxy"));
    }

    #[test]
    fn backfill_uses_auto_resolution_and_is_idempotent() {
        let mut config = config_with_source();
        let mut source = source();
        source.playback_mode = "auto".into();
        config.playlist.sources = vec![source];
        config.groups.push(Group {
            id: "g".into(),
            mode: "rewrite".into(),
            channels: vec![
                Channel {
                    id: "hls".into(),
                    url: "http://up/a.m3u8".into(),
                    source_id: "s1".into(),
                    sync_follow: true,
                    ..Channel::default()
                },
                Channel {
                    id: "dash".into(),
                    url: "http://up/a.mpd".into(),
                    source_id: "s1".into(),
                    sync_follow: true,
                    ..Channel::default()
                },
            ],
            ..Group::default()
        });

        let (updated, modes) = backfill_modes(&mut config, "s1");
        assert_eq!(updated, 2);
        assert_eq!(modes.get("proxy"), Some(&1));
        assert_eq!(modes.get("dash"), Some(&1));

        let (again, _) = backfill_modes(&mut config, "s1");
        assert_eq!(again, 0);
    }

    #[test]
    fn plan_fills_rule_key_without_name_rules() {
        let config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        let plan = plan(&config, &source, &entries);
        assert_eq!(
            plan.channels[0].rule_key,
            crate::naming::rule_key(&entries[0], "央视"),
            "默认源也必须填实规则键"
        );
    }

    #[test]
    fn first_sync_adds_channels_and_group() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[
            ("c1", "央视", "http://up/c1.m3u8"),
            ("c2", "央视", "http://up/c2.m3u8"),
        ]);
        let plan = plan(&config, &source, &entries);
        let stats = apply(&mut config, &source, &plan, &HoldSet::default());
        assert_eq!(stats.added, 2);
        assert_eq!(stats.groups_created, 1);
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].name, "央视");
        assert_eq!(config.groups[0].origin, "sync");
        assert_eq!(config.groups[0].source_id, "s1");
        assert_eq!(config.groups[0].access, "public");
    }

    #[test]
    fn plan_applies_global_name_rule_when_source_misses() {
        let mut config = config_with_source();
        config
            .playlist
            .name_rules
            .push(crate::config::model::NameRule::single(
                "literal",
                "c1",
                "全局新名",
            ));
        let source = source();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        let plan = plan(&config, &source, &entries);
        assert_eq!(plan.channels[0].name, "全局新名");
    }

    #[test]
    fn plan_copies_existing_group_quality() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        config.groups[0].quality = Some(QualityOverride {
            min_speed_mib: Some(3.0),
            ..QualityOverride::default()
        });
        let plan = plan(&config, &source, &entries);
        assert_eq!(
            plan.groups[0]
                .quality
                .as_ref()
                .and_then(|quality| quality.min_speed_mib),
            Some(3.0)
        );
    }

    #[test]
    fn display_name_keeps_extinf_suffix() {
        let mut item = entry("翡翠台(字幕)", "港台", "a", "http://up/a.m3u8");
        item.tvg_name = Some("翡翠台".into());
        assert_eq!(display_name(&item), "翡翠台(字幕)");

        let mut fallback = Entry {
            url: "http://up/b.m3u8".into(),
            ..Entry::default()
        };
        fallback.tvg_name = Some("翡翠台4K".into());
        assert_eq!(display_name(&fallback), "翡翠台4K");

        let url_only = Entry {
            url: "http://up/c.m3u8".into(),
            ..Entry::default()
        };
        let name = display_name(&url_only);
        assert!(name.starts_with("频道-"), "{name}");
        assert!(!name.contains("http"), "显示名不能带完整地址: {name}");
    }

    #[test]
    fn sync_keeps_channel_name_suffixes() {
        let mut config = config_with_source();
        let source = source();
        let mut first = entry("翡翠台(字幕)", "港台", "a", "http://up/a.m3u8");
        first.tvg_name = Some("翡翠台".into());
        let mut second = entry("翡翠台4K(字幕)", "港台", "b", "http://up/b.m3u8");
        second.tvg_name = Some("翡翠台".into());
        run(&mut config, &source, &[first, second]);
        let names: Vec<&str> = config.groups[0]
            .channels
            .iter()
            .map(|channel| channel.name.as_str())
            .collect();
        assert_eq!(names, ["翡翠台(字幕)", "翡翠台4K(字幕)"]);
        assert_eq!(
            config.groups[0].channels[0].extra["tvg_name"], "翡翠台",
            "tvg-name 仍保留为元数据"
        );
    }

    #[test]
    fn renamed_channel_uses_renamed_name_for_epg() {
        let mut config = config_with_source();
        let mut source = source();
        source.name_rules = vec![rule("翡翠台(字幕)", "TVB 翡翠台")];
        let mut item = entry("翡翠台(字幕)", "港台", "a", "http://up/a.m3u8");
        item.tvg_name = Some("翡翠台".into());
        run(&mut config, &source, &[item]);
        let channel = &config.groups[0].channels[0];
        assert_eq!(channel.name, "TVB 翡翠台");
        assert_eq!(channel.extra["tvg_name"], "TVB 翡翠台");
        assert_eq!(channel.extra["source_tvg_name"], "翡翠台");
    }

    #[test]
    fn custom_group_prefix_is_kept() {
        let mut config = config_with_source();
        let mut source = source();
        source.group_prefix = "我的 · ".into();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        assert_eq!(config.groups[0].name, "我的 · 央视");
    }

    #[test]
    fn group_prefix_drops_control_chars() {
        let mut config = config_with_source();
        let mut source = source();
        source.group_prefix = "我的\n · ".into();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        assert_eq!(config.groups[0].name, "我的 · 央视");
    }

    #[test]
    fn second_sync_is_idempotent() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        let first = plan(&config, &source, &entries);
        apply(&mut config, &source, &first, &HoldSet::default());
        assert_eq!(config.groups.len(), 1);

        let second = plan(&config, &source, &entries);
        let stats = apply(&mut config, &source, &second, &HoldSet::default());
        assert_eq!(
            (stats.added, stats.updated, stats.removed),
            (0, 0, 0),
            "第二次同步不应有变化"
        );
        assert_eq!(config.groups[0].channels.len(), 1);
    }

    #[test]
    fn updates_url_and_name() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);

        let changed = vec![entry("新名字", "央视", "c1", "http://up/new.m3u8")];
        let stats = run(&mut config, &source, &changed);
        assert_eq!(stats.updated, 1);
        let channel = &config.groups[0].channels[0];
        assert_eq!(channel.name, "新名字");
        assert_eq!(channel.url, "http://up/new.m3u8");
    }

    #[test]
    fn fixed_channel_keeps_fields_and_survives_removal() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[
            ("c1", "央视", "http://up/c1.m3u8"),
            ("c2", "央视", "http://up/c2.m3u8"),
        ]);
        run(&mut config, &source, &entries);
        config.groups[0].channels[0].name = "手工改名".into();
        config.groups[0].channels[0].sync_follow = false;

        let stats = run(&mut config, &source, &entries[1..]);
        assert_eq!(stats.skipped_removals, 1);
        assert_eq!(config.groups[0].channels.len(), 2);
        assert_eq!(config.groups[0].channels[0].name, "手工改名");
    }

    #[test]
    fn removal_drops_following_channel() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[
            ("c1", "央视", "http://up/c1.m3u8"),
            ("c2", "央视", "http://up/c2.m3u8"),
        ]);
        run(&mut config, &source, &entries);
        let stats = run(&mut config, &source, &entries[..1]);
        assert_eq!(stats.removed, 1);
        assert_eq!(config.groups[0].channels.len(), 1);
    }

    #[test]
    fn manual_channel_never_removed() {
        let mut config = config_with_source();
        let manual = Group {
            id: "manual".into(),
            name: "手工组".into(),
            origin: "manual".into(),
            channels: vec![Channel {
                id: "m1".into(),
                name: "手工频道".into(),
                url: "http://up/manual.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        };
        config.groups.push(manual);
        let source = source();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        run(&mut config, &source, &[]);
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].id, "manual");
        assert_eq!(config.groups[0].channels.len(), 1);
        assert_eq!(config.groups[0].origin, "manual");
    }

    #[test]
    fn duplicate_urls_are_dropped() {
        let config = config_with_source();
        let source = source();
        let entries = vec![
            entry("c1", "央视", "c1", "http://up/same.m3u8"),
            entry("c2", "央视", "c2", "http://up/same.m3u8"),
        ];
        let plan = plan(&config, &source, &entries);
        assert_eq!(plan.channels.len(), 1);
        assert_eq!(plan.duplicates, 1);
    }

    #[test]
    fn manual_url_wins_over_source_entry() {
        let mut config = config_with_source();
        config.groups.push(Group {
            id: "manual".into(),
            name: "手工组".into(),
            origin: "manual".into(),
            channels: vec![Channel {
                id: "m1".into(),
                name: "手工频道".into(),
                url: "http://up/c1.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let source = source();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        let plan = plan(&config, &source, &entries);
        assert!(plan.channels.is_empty());
        assert_eq!(plan.duplicates, 1);
    }

    #[test]
    fn merge_into_puts_channel_in_manual_group() {
        let mut config = config_with_source();
        config.groups.push(Group {
            id: "manual".into(),
            name: "手工组".into(),
            origin: "manual".into(),
            ..Group::default()
        });
        let mut source = source();
        source.merge_into.insert("央视".into(), "manual".into());
        config.playlist.sources[0] = source.clone();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        let stats = run(&mut config, &source, &entries);
        assert_eq!(stats.added, 1);
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].id, "manual");
        assert_eq!(config.groups[0].channels.len(), 1);
        assert!(config.groups[0].channels[0].source_id == "s1");
    }

    #[test]
    fn merge_new_shares_one_group_and_keeps_upstream_order() {
        let mut config = config_with_source();
        let mut source = source();
        source.merge_new.insert("新闻".into(), "合集".into());
        source.merge_new.insert("体育".into(), "合集".into());
        let entries = urls(&[
            ("c1", "新闻", "http://up/c1.m3u8"),
            ("c2", "体育", "http://up/c2.m3u8"),
            ("c3", "新闻", "http://up/c3.m3u8"),
        ]);
        let stats = run(&mut config, &source, &entries);
        assert_eq!(stats.groups_created, 1);
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].name, "合集");
        assert_eq!(sync_marker(&config.groups[0], SYNC_TARGET_KEY), "new:合集");
        let ids: Vec<&str> = config.groups[0]
            .channels
            .iter()
            .map(|channel| channel.id.as_str())
            .collect();
        assert_eq!(ids, ["c1", "c2", "c3"], "合并组保留上游条目顺序");

        let stats = run(&mut config, &source, &entries);
        assert_eq!(stats.groups_created, 0, "二次同步不重复建组");
        assert_eq!(config.groups.len(), 1);
    }

    #[test]
    fn merge_new_bypasses_unlisted_drop() {
        let mut config = config_with_source();
        let mut source = source();
        source.group_mode = "map".into();
        source.group_map.insert("已列出".into(), "已列出".into());
        source.unlisted_groups = "drop".into();
        source.merge_new.insert("新闻".into(), "合集".into());
        let entries = urls(&[
            ("c1", "新闻", "http://up/c1.m3u8"),
            ("c2", "其他", "http://up/c2.m3u8"),
        ]);
        let stats = run(&mut config, &source, &entries);
        assert_eq!(stats.added, 1, "显式目标不应被映射外丢弃");
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].name, "合集");
    }

    #[test]
    fn merge_new_and_existing_targets_coexist() {
        let mut config = config_with_source();
        config.groups.push(Group {
            id: "manual".into(),
            name: "手工组".into(),
            origin: "manual".into(),
            ..Group::default()
        });
        let mut source = source();
        source.merge_into.insert("体育".into(), "manual".into());
        source.merge_new.insert("新闻".into(), "新闻合集".into());
        let entries = urls(&[
            ("c1", "新闻", "http://up/c1.m3u8"),
            ("c2", "体育", "http://up/c2.m3u8"),
        ]);
        let stats = run(&mut config, &source, &entries);
        assert_eq!(stats.added, 2);
        assert_eq!(config.groups.len(), 2);
        let manual = config
            .groups
            .iter()
            .find(|group| group.id == "manual")
            .expect("手工组应保留");
        assert_eq!(manual.name, "手工组");
        assert_eq!(manual.channels.len(), 1);
        assert!(
            sync_marker(manual, SYNC_TARGET_KEY).is_empty(),
            "显式已有组不写同步标记"
        );
        let merged = config
            .groups
            .iter()
            .find(|group| sync_marker(group, SYNC_TARGET_KEY) == "new:新闻合集")
            .expect("应建立新组");
        assert_eq!(merged.name, "新闻合集");
        assert_eq!(merged.channels.len(), 1);

        let updated = urls(&[
            ("c1", "新闻", "http://up/c1-new.m3u8"),
            ("c2", "体育", "http://up/c2-new.m3u8"),
        ]);
        let stats = run(&mut config, &source, &updated);
        assert_eq!(stats.updated, 2, "两种目标都继续更新频道");
        assert_eq!(config.groups.len(), 2);
    }

    #[test]
    fn merge_into_existing_group_keeps_name_on_prefix_change() {
        let mut config = config_with_source();
        config.groups.push(Group {
            id: "manual".into(),
            name: "新闻".into(),
            origin: "manual".into(),
            ..Group::default()
        });
        let mut source = source();
        source.merge_into.insert("新闻".into(), "manual".into());
        let entries = urls(&[("c1", "新闻", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);

        let mut renamed = source.clone();
        renamed.group_prefix = "源 · ".into();
        run(&mut config, &renamed, &entries);
        let group = config
            .groups
            .iter()
            .find(|group| group.id == "manual")
            .expect("手工组应保留");
        assert_eq!(group.name, "新闻", "显式已有组不跟随源改名");
        assert!(sync_marker(group, SYNC_NAME_KEY).is_empty());
    }

    #[test]
    fn merge_into_existing_group_keeps_settings() {
        let mut config = config_with_source();
        config.groups.push(Group {
            id: "manual".into(),
            name: "目标组".into(),
            origin: "manual".into(),
            mode: "dash".into(),
            format: "mpd".into(),
            access: "archived".into(),
            ..Group::default()
        });
        let mut source = source();
        source.playback_mode = "redirect".into();
        source.format = "hls".into();
        source.merge_into.insert("新闻".into(), "manual".into());
        let entries = urls(&[("c1", "新闻", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        let group = config
            .groups
            .iter()
            .find(|group| group.id == "manual")
            .expect("手工组应保留");
        assert_eq!(group.mode, "dash");
        assert_eq!(group.format, "mpd");
        assert_eq!(group.access, "archived");
        assert_eq!(group.channels.len(), 1);
    }

    #[test]
    fn merge_into_missing_target_reuses_stand_in_group() {
        let mut config = config_with_source();
        let mut source = source();
        source.merge_into.insert("新闻".into(), "gone".into());
        let entries = urls(&[("c1", "新闻", "http://up/c1.m3u8")]);
        let stats = run(&mut config, &source, &entries);
        assert_eq!(stats.groups_created, 1);
        assert_eq!(config.groups.len(), 1);
        assert_eq!(sync_marker(&config.groups[0], SYNC_TARGET_KEY), "gid:gone");
        let stats = run(&mut config, &source, &entries);
        assert_eq!(stats.groups_created, 0, "目标缺失时不得每次新建组");
        assert_eq!(config.groups.len(), 1);
    }

    #[test]
    fn moving_channels_preserves_source_order() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[
            ("c1", "新闻", "http://up/1.m3u8"),
            ("c2", "新闻", "http://up/2.m3u8"),
            ("c3", "新闻", "http://up/3.m3u8"),
        ]);
        run(&mut config, &source, &entries);
        config.groups.push(Group {
            id: "manual".into(),
            name: "目标组".into(),
            origin: "manual".into(),
            ..Group::default()
        });
        let mut moved = source.clone();
        moved.merge_into.insert("新闻".into(), "manual".into());
        run(&mut config, &moved, &entries);

        assert_eq!(config.groups.len(), 1, "旧同步组应清空并删除");
        let ids: Vec<&str> = config.groups[0]
            .channels
            .iter()
            .map(|channel| channel.id.as_str())
            .collect();
        assert_eq!(ids, ["c1", "c2", "c3"], "移动后保持上游顺序");
    }

    #[test]
    fn merging_groups_keeps_plan_order_when_moving() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[
            ("c1", "新闻", "http://up/1.m3u8"),
            ("c2", "体育", "http://up/2.m3u8"),
            ("c3", "新闻", "http://up/3.m3u8"),
        ]);
        run(&mut config, &source, &entries);
        let mut merged = source.clone();
        merged.merge_new.insert("新闻".into(), "合集".into());
        merged.merge_new.insert("体育".into(), "合集".into());
        run(&mut config, &merged, &entries);

        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].name, "合集");
        let ids: Vec<&str> = config.groups[0]
            .channels
            .iter()
            .map(|channel| channel.id.as_str())
            .collect();
        assert_eq!(ids, ["c1", "c2", "c3"], "跨组移动也按计划顺序落位");
    }

    #[test]
    fn merge_new_prefix_renames_without_moving_group() {
        let mut config = config_with_source();
        let mut source = source();
        source.merge_new.insert("新闻".into(), "合集".into());
        let entries = urls(&[("c1", "新闻", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        let gid = config.groups[0].id.clone();
        assert_eq!(config.groups[0].name, "合集");

        let mut prefixed = source.clone();
        prefixed.group_prefix = "A · ".into();
        run(&mut config, &prefixed, &entries);
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].id, gid, "前缀只改显示名");
        assert_eq!(config.groups[0].name, "A · 合集");
        assert_eq!(sync_marker(&config.groups[0], SYNC_TARGET_KEY), "new:合集");
    }

    #[test]
    fn explicit_existing_target_keeps_other_source_marker() {
        let mut config = Config::default();
        let mut first = source();
        first.merge_new.insert("新闻".into(), "合集".into());
        let mut second = source();
        second.id = "s2".into();
        second.name = "上游2".into();
        second.url = "http://up/source2.m3u".into();
        config.playlist.sources.push(first.clone());
        config.playlist.sources.push(second.clone());

        let first_entries = urls(&[("c1", "新闻", "http://up/a.m3u8")]);
        run(&mut config, &first, &first_entries);
        let gid = config.groups[0].id.clone();
        assert_eq!(sync_marker(&config.groups[0], SYNC_TARGET_KEY), "new:合集");

        second.merge_into.insert("体育".into(), gid);
        let second_entries = urls(&[("c2", "体育", "http://up/b.m3u8")]);
        run(&mut config, &second, &second_entries);
        assert_eq!(config.groups.len(), 1);
        assert_eq!(
            sync_marker(&config.groups[0], SYNC_TARGET_KEY),
            "new:合集",
            "第二个源不得覆盖第一个源的目标标记"
        );

        run(&mut config, &first, &first_entries);
        assert_eq!(config.groups.len(), 1, "第一个源仍应找到原组");
        assert_eq!(config.groups[0].channels.len(), 2);
    }

    #[test]
    fn top_position_inserts_before_manual() {
        let mut config = config_with_source();
        config.groups.push(Group {
            id: "manual".into(),
            name: "手工组".into(),
            origin: "manual".into(),
            ..Group::default()
        });
        let mut source = source();
        source.position = "top".into();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        assert_eq!(config.groups[0].origin, "sync");
        assert_eq!(config.groups[1].origin, "manual");
    }

    #[test]
    fn group_turns_manual_after_channel_removal() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        config.groups[0].channels[0].sync_follow = false;
        run(&mut config, &source, &[]);
        assert_eq!(config.groups[0].origin, "manual");
        assert!(config.groups[0].source_id.is_empty());
    }

    #[test]
    fn empty_group_is_removed() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        run(&mut config, &source, &[]);
        assert!(config.groups.is_empty());
    }

    #[test]
    fn other_source_channel_keeps_group() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "共享", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        config.groups[0].channels.push(Channel {
            id: "o1".into(),
            name: "别源".into(),
            url: "http://up/o1.m3u8".into(),
            source_id: "s2".into(),
            source_key: "id:o1".into(),
            ..Channel::default()
        });
        run(&mut config, &source, &[]);
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].source_id, "s2");
        assert_eq!(config.groups[0].origin, "sync");
    }

    #[test]
    fn diff_reports_add_update_remove() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[
            ("c1", "央视", "http://up/c1.m3u8"),
            ("c2", "央视", "http://up/c2.m3u8"),
        ]);
        run(&mut config, &source, &entries);
        let changed = vec![
            entry("c1", "央视", "c1", "http://up/c1-new.m3u8"),
            entry("c3", "央视", "c3", "http://up/c3.m3u8"),
        ];
        let diff = diff(&config, &source, &plan(&config, &source, &changed));
        assert_eq!(diff.add, 1);
        assert_eq!(diff.update, 1);
        assert_eq!(diff.remove, 1);
    }

    #[test]
    fn diff_reports_group_rename_when_prefix_changes() {
        let mut config = config_with_source();
        let mut source = source();
        source.group_prefix = "旧 · ".into();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);

        source.group_prefix.clear();
        let diff = diff(&config, &source, &plan(&config, &source, &entries));
        assert_eq!(diff.groups_rename, 1);
        assert_eq!(diff.groups_add, 0);
    }

    #[test]
    fn diff_reports_group_identity_change_as_add_and_remove() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "新闻", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);

        let mut merged = source.clone();
        merged.group_mode = "merge".into();
        merged.merge_group = "全部".into();
        let changed = diff(&config, &merged, &plan(&config, &merged, &entries));
        assert_eq!(changed.groups_add, 1);
        assert_eq!(changed.groups_remove, 1);
    }

    #[test]
    fn stable_key_prefers_tvg_id_then_name_then_url() {
        let with_id = entry("名字", "组", "abc", "http://up/1");
        assert_eq!(stable_key(&with_id, "组"), "id:abc");
        let mut by_name = entry("名字", "组", "", "http://up/1");
        by_name.tvg_id = None;
        assert_eq!(stable_key(&by_name, "组"), "name:组\u{1f}名字");
        by_name.name.clear();
        let key = stable_key(&by_name, "组");
        assert!(key.starts_with("url:"), "{key}");
        assert!(!key.contains("http"), "结果键不能带完整地址: {key}");
    }

    #[test]
    fn key_base_strips_hash_suffix_only() {
        assert_eq!(key_base("id:same#0123abcd"), "id:same");
        assert_eq!(key_base("id:same#2"), "id:same#2");
        assert_eq!(key_base("id:same"), "id:same");
    }

    #[test]
    fn duplicate_keys_get_url_suffix() {
        let config = config_with_source();
        let source = source();
        let entries = vec![
            entry("c1", "央视", "same", "http://up/1.m3u8"),
            entry("c2", "央视", "same", "http://up/2.m3u8"),
        ];
        let first = plan(&config, &source, &entries);
        for channel in &first.channels {
            assert!(
                channel.key.starts_with("id:same#"),
                "重复键应带 URL 后缀: {}",
                channel.key
            );
        }
        assert_ne!(first.channels[0].key, first.channels[1].key);
        // 上游重排后键不变。
        let reversed = vec![entries[1].clone(), entries[0].clone()];
        let second = plan(&config, &source, &reversed);
        assert_eq!(
            second.channels[0].key,
            "id:same#".to_string() + &key_suffix("http://up/2.m3u8")
        );
        assert_eq!(
            second.channels[1].key,
            "id:same#".to_string() + &key_suffix("http://up/1.m3u8")
        );
    }

    #[test]
    fn ids_avoid_conflicts_inside_group() {
        let config = config_with_source();
        let source = source();
        let entries = vec![
            entry("c1", "央视", "same", "http://up/1.m3u8"),
            entry("c2", "央视", "same", "http://up/2.m3u8"),
        ];
        let mut config = config;
        run(&mut config, &source, &entries);
        let ids: Vec<&str> = config.groups[0]
            .channels
            .iter()
            .map(|channel| channel.id.as_str())
            .collect();
        assert_eq!(ids, vec!["same", "same-2"]);
    }

    #[test]
    fn mpd_urls_use_dash_and_mpd() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("d1", "DASH", "http://up/main.mpd")]);
        run(&mut config, &source, &entries);
        assert_eq!(config.groups[0].mode, "dash");
        assert_eq!(config.groups[0].format, "mpd");
    }

    #[test]
    fn playback_mode_and_format_override_auto() {
        let mut config = config_with_source();
        let mut source = source();
        source.playback_mode = "remux".into();
        source.format = "hls".into();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        assert_eq!(config.groups[0].mode, "remux");
        assert_eq!(config.groups[0].format, "hls");
    }

    #[test]
    fn schedule_inherits_global_values() {
        let playlist = PlaylistCfg::default();
        let source = source();
        assert_eq!(schedule_of(&playlist, &source), Schedule::Interval(21_600));

        let mut daily = source.clone();
        daily.schedule = "daily".into();
        assert_eq!(
            schedule_of(&playlist, &daily),
            Schedule::Daily(vec![3 * 60 + 30])
        );

        daily.sync_daily_times = vec!["06:15".into()];
        assert_eq!(
            schedule_of(&playlist, &daily),
            Schedule::Daily(vec![6 * 60 + 15])
        );
    }

    #[test]
    fn daily_next_time_uses_offset() {
        // 2026-01-01 00:00:00 UTC，东八区是 08:00。
        let now = 1_767_225_600;
        let next = next_daily_after(now, 8, &[9 * 60]);
        assert_eq!(next, now + 3600);
        let next = next_daily_after(now, 8, &[7 * 60]);
        assert_eq!(next, now + 23 * 3600);
    }

    #[test]
    fn daily_next_time_uses_earliest_upcoming_of_many() {
        // 本地 08:00。03:30 已过，09:00 最近，15:00 更晚。
        let now = 1_767_225_600;
        let next = next_daily_after(now, 8, &[15 * 60, 9 * 60, 3 * 60 + 30]);
        assert_eq!(next, now + 3600);
        // 全部已过，取明天最早。
        let next = next_daily_after(now, 8, &[7 * 60, 8 * 60]);
        assert_eq!(next, now + 23 * 3600);
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff_secs(0), 60);
        assert_eq!(backoff_secs(1), 120);
        assert_eq!(backoff_secs(3), 480);
        assert_eq!(backoff_secs(10), 3600);
    }

    #[test]
    fn detach_keeps_content_as_manual() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        config.groups[0].channels[0].extra.insert(
            "match_rule".into(),
            serde_json::Value::String("gm-1".into()),
        );
        let count = detach_source(&mut config, "s1");
        assert_eq!(count, 1);
        assert!(config.groups[0].channels[0]
            .extra
            .get("match_rule")
            .is_none());
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].origin, "manual");
        assert_eq!(config.groups[0].channels.len(), 1);
        assert!(config.groups[0].channels[0].source_id.is_empty());
        assert!(config.groups[0].channels[0].source_key.is_empty());
    }

    #[test]
    fn remove_content_drops_empty_group() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        let count = remove_source_content(&mut config, "s1");
        assert_eq!(count, 1);
        assert!(config.groups.is_empty());
    }

    #[test]
    fn remove_keeps_group_owned_by_other_source() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "共享", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        config.groups[0].channels.push(Channel {
            id: "o1".into(),
            name: "别源".into(),
            url: "http://up/o1.m3u8".into(),
            source_id: "s2".into(),
            source_key: "id:o1".into(),
            ..Channel::default()
        });
        remove_source_content(&mut config, "s1");
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].source_id, "s2");
        assert_eq!(config.groups[0].channels.len(), 1);
    }

    #[test]
    fn empty_plan_with_existing_blocks_in_sync() {
        // 保护逻辑在 `sync_locked`；这里校验判定条件本身。
        let playlist = PlaylistCfg::default();
        assert!(!playlist.sync_allow_empty);
        assert_eq!(playlist.sync_max_channels, 20_000);
    }

    #[test]
    fn group_rename_survives_sync() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        config.groups[0].name = "我的频道".into();
        run(&mut config, &source, &entries);
        assert_eq!(config.groups[0].name, "我的频道");
    }

    #[test]
    fn merged_sources_with_same_key_get_distinct_ids() {
        let mut config = Config::default();
        let mut first = source();
        first.merge_into.insert("共享".into(), "g".into());
        let mut second = source();
        second.id = "s2".into();
        second.name = "上游2".into();
        second.merge_into.insert("共享".into(), "g".into());
        config.playlist.sources.push(first.clone());
        config.playlist.sources.push(second.clone());
        config.groups.push(Group {
            id: "g".into(),
            name: "共享".into(),
            ..Group::default()
        });

        run(
            &mut config,
            &first,
            &[entry("C1", "共享", "same", "http://up/a.m3u8")],
        );
        run(
            &mut config,
            &second,
            &[entry("C1", "共享", "same", "http://up/b.m3u8")],
        );
        let ids: Vec<&str> = config.groups[0]
            .channels
            .iter()
            .map(|channel| channel.id.as_str())
            .collect();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1], "同组内频道 id 必须唯一");
    }

    #[test]
    fn duplicate_tvg_id_excludes_by_id_and_name() {
        let mut config = config_with_source();
        let source = source();
        let entries = vec![
            entry("标清", "央视", "same", "http://up/sd.m3u8"),
            entry("高清", "央视", "same", "http://up/hd.m3u8"),
        ];
        run(&mut config, &source, &entries);
        let channel = config.groups[0].channels[0].clone();
        exclude_channel(&mut config, &channel);
        let exclude = &config.playlist.sources[0].exclude;
        assert_eq!(exclude, &vec!["idname:same\u{1f}标清".to_string()]);
    }

    #[test]
    fn duplicate_tvg_id_and_name_excludes_by_url() {
        let mut config = config_with_source();
        let source = source();
        let entries = vec![
            entry("同名", "央视", "same", "http://up/sd.m3u8"),
            entry("同名", "央视", "same", "http://up/hd.m3u8"),
        ];
        run(&mut config, &source, &entries);
        let channel = config.groups[0].channels[0].clone();
        exclude_channel(&mut config, &channel);
        let exclude = &config.playlist.sources[0].exclude;
        assert_eq!(exclude, &vec!["url:http://up/sd.m3u8".to_string()]);
    }

    #[test]
    fn deleted_duplicate_survives_url_rotation() {
        let mut config = config_with_source();
        let source = source();
        let entries = vec![
            entry("标清", "央视", "same", "http://up/sd.m3u8"),
            entry("高清", "央视", "same", "http://up/hd.m3u8"),
        ];
        run(&mut config, &source, &entries);
        let channel = config.groups[0].channels[0].clone();
        exclude_channel(&mut config, &channel);

        // 上游轮换地址后，已删频道不应回流。
        let rotated = vec![
            entry("标清", "央视", "same", "http://up/sd2.m3u8?token=x"),
            entry("高清", "央视", "same", "http://up/hd.m3u8"),
        ];
        let hd_id = config.groups[0].channels[1].id.clone();
        // 排除键写在配置里，重新读取源后再同步。
        let source = config.playlist.sources[0].clone();
        run(&mut config, &source, &rotated);
        let names: Vec<&str> = config.groups[0]
            .channels
            .iter()
            .map(|channel| channel.name.as_str())
            .collect();
        assert_eq!(names, vec!["高清"], "已删条目不应回流");
        assert_eq!(config.groups[0].channels[0].id, hd_id, "存活频道保留原 id");
    }

    #[test]
    fn detach_group_clears_channel_sources() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "央视", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        let gid = config.groups[0].id.clone();
        assert!(detach_group(&mut config, &gid));
        assert_eq!(config.groups[0].origin, "manual");
        assert!(config.groups[0].source_id.is_empty());
        assert!(config.groups[0].channels[0].source_id.is_empty());
        assert!(config.groups[0].channels[0].source_key.is_empty());
    }

    #[test]
    fn name_key_ignores_case() {
        let upper = Entry {
            name: "CCTV-1".into(),
            group_title: Some("CCTV".into()),
            ..Entry::default()
        };
        let lower = Entry {
            name: "cctv-1".into(),
            group_title: Some("cctv".into()),
            ..Entry::default()
        };
        assert_eq!(
            stable_key(&upper, "CCTV"),
            stable_key(&lower, "cctv"),
            "大小写变化不应换键"
        );
    }
    #[test]
    fn merge_mode_materializes_one_group() {
        let mut config = config_with_source();
        let mut source = source();
        source.group_mode = "merge".into();
        source.merge_group = "全部".into();
        source.unlisted_groups = "keep".into();
        let entries = urls(&[
            ("c1", "新闻", "http://up/1.m3u8"),
            ("c2", "体育", "http://up/2.m3u8"),
        ]);
        run(&mut config, &source, &entries);
        assert_eq!(config.groups.len(), 1, "merge 只建一个分组");
        assert_eq!(config.groups[0].name, "全部");
        assert_eq!(config.groups[0].channels.len(), 2);
        assert_eq!(config.groups[0].channels[0].extra["group_title"], "新闻");

        let stats = run(&mut config, &source, &entries);
        assert_eq!(config.groups.len(), 1, "二次同步不重复建组");
        assert_eq!(stats.groups_created, 0);
    }

    #[test]
    fn group_map_renames_existing_sync_group() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "新闻", "http://up/1.m3u8")]);
        run(&mut config, &source, &entries);
        let gid = config.groups[0].id.clone();

        let mut renamed = source.clone();
        renamed.group_mode = "map".into();
        renamed.group_map.insert("新闻".into(), "资讯".into());
        renamed.unlisted_groups = "keep".into();
        run(&mut config, &renamed, &entries);
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].name, "资讯");
        assert_eq!(config.groups[0].id, gid, "改名保留分组 id");
    }

    #[test]
    fn result_keys_cover_manual_and_sync_channels() {
        let mut config = Config::default();
        config.groups.push(Group {
            id: "g".into(),
            channels: vec![
                Channel {
                    id: "m".into(),
                    ..Channel::default()
                },
                Channel {
                    id: "s".into(),
                    source_id: "src".into(),
                    source_key: "key".into(),
                    ..Channel::default()
                },
            ],
            ..Group::default()
        });
        let keys = group_result_keys(&config, "g");
        assert!(keys.contains(&"channel:g/m".to_string()));
        assert!(keys.contains(&"sync:src:key".to_string()));
        assert_eq!(channel_result_keys(&config, "g", "s"), vec!["sync:src:key"]);
    }

    #[test]
    fn paused_result_requires_enabled_source_and_channel() {
        let mut config = Config::default();
        config.groups.push(Group {
            id: "g".into(),
            channels: vec![Channel {
                id: "c".into(),
                source_id: "s".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let result = QualityResult {
            scope: "sync".into(),
            source_id: "s".into(),
            source_key: "c".into(),
            gid: "g".into(),
            cid: "c".into(),
            ..QualityResult::default()
        };
        assert!(!paused_result_current(&config, &result), "源不存在时不写");
        config
            .playlist
            .sources
            .push(crate::config::model::PlaylistSource {
                id: "s".into(),
                enabled: true,
                ..Default::default()
            });
        assert!(paused_result_current(&config, &result));
        config.playlist.sources[0].enabled = false;
        assert!(!paused_result_current(&config, &result), "源停用时不写");
    }

    #[test]
    fn result_key_migration_deletes_old_admitted_row() {
        let dir = std::env::temp_dir().join(format!("tvb-migrate-{}", uuid::Uuid::new_v4()));
        let store = crate::quality::store::QualityStore::new(
            crate::db::connect(&dir.join("tvb.db")).expect("db"),
        );
        let row = |key: &str| crate::quality::store::QualityResult {
            key: key.into(),
            scope: "sync".into(),
            source_id: "s".into(),
            source_key: "old".into(),
            action: "admitted".into(),
            reason: "pass".into(),
            ok: true,
            ..Default::default()
        };
        store.upsert(&row("sync:s:old")).expect("旧行");
        store.upsert(&row("sync:s:new")).expect("新行");
        migrate_result_key(&store, "sync:s:old", "sync:s:new", "new").expect("迁移");
        assert!(store.get("sync:s:old").expect("读旧").is_none());
        assert!(store.get("sync:s:new").expect("读新").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn source_removal_identity_handles_move_and_key_migration() {
        let after: HashSet<String> = ["id:one".to_string()].into_iter().collect();
        assert!(
            source_channel_survived("id:one", &after, &[]),
            "移组但键不变时仍在源中"
        );
        assert!(
            source_channel_survived(
                "name:旧名\u{1f}频道",
                &after,
                &[("name:旧名\u{1f}频道".into(), "id:one".into())]
            ),
            "键迁移后仍算保留"
        );
        assert!(
            !source_channel_survived("id:gone", &after, &[]),
            "源不再提供该键时算移除"
        );
    }

    #[test]
    fn detach_group_keeps_other_source_channels() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "共享", "http://up/c1.m3u8")]);
        run(&mut config, &source, &entries);
        config.groups[0].channels.push(Channel {
            id: "o1".into(),
            name: "别源".into(),
            url: "http://up/o1.m3u8".into(),
            source_id: "s2".into(),
            source_key: "id:o1".into(),
            ..Channel::default()
        });
        let gid = config.groups[0].id.clone();
        assert!(detach_group(&mut config, &gid));
        let group = &config.groups[0];
        assert_eq!(group.origin, "manual");
        assert!(group.channels[0].source_id.is_empty(), "本源频道断开");
        assert_eq!(group.channels[1].source_id, "s2", "其他源频道保持跟随");
        assert_eq!(group.channels[1].source_key, "id:o1");
    }

    #[test]
    fn batch_exclude_matches_single_exclude() {
        let mut config = config_with_source();
        let source = source();
        let entries = vec![
            entry("标清", "央视", "same", "http://up/sd.m3u8"),
            entry("高清", "央视", "same", "http://up/hd.m3u8"),
            entry("一套", "央视", "one", "http://up/one.m3u8"),
        ];
        run(&mut config, &source, &entries);
        let channels = config.groups[0].channels.clone();

        let mut single = config.clone();
        for channel in &channels {
            exclude_channel(&mut single, channel);
        }
        let mut batch = config.clone();
        exclude_channels(&mut batch, &channels);
        assert_eq!(
            single.playlist.sources[0].exclude,
            batch.playlist.sources[0].exclude
        );
    }

    fn set_override(
        source: &mut PlaylistSource,
        entry: &Entry,
        group: &str,
        action: &str,
        new_name: Option<&str>,
    ) {
        source.channel_overrides.insert(
            crate::naming::rule_key(entry, group),
            crate::config::model::ChannelOverride {
                tvg_id: entry.tvg_id.as_deref().unwrap_or_default().to_lowercase(),
                name: entry.name.clone(),
                group: group.to_string(),
                url_hash: crate::naming::url_hash(&entry.url),
                new_name: new_name.map(str::to_string),
                action: action.to_string(),
                target_group: None,
            },
        );
    }

    fn rule(pattern: &str, replacement: &str) -> crate::config::model::NameRule {
        crate::config::model::NameRule::single("literal", pattern, replacement)
    }

    #[test]
    fn plan_applies_name_rules_and_channel_override() {
        let mut config = config_with_source();
        let mut source = source();
        source.name_rules = vec![crate::config::model::NameRule::single(
            "wildcard",
            "CCTV-*",
            "央视-$1",
        )];
        let entries = vec![
            entry("CCTV-1", "央视", "a", "http://up/1.m3u8"),
            entry("CCTV-5", "央视", "b", "http://up/5.m3u8"),
        ];
        set_override(&mut source, &entries[0], "央视", "keep", Some("一套"));
        run(&mut config, &source, &entries);

        let one = config.groups[0]
            .channels
            .iter()
            .find(|channel| channel.source_name == "CCTV-1")
            .expect("CCTV-1");
        assert_eq!(one.name, "一套");
        let five = config.groups[0]
            .channels
            .iter()
            .find(|channel| channel.source_name == "CCTV-5")
            .expect("CCTV-5");
        assert_eq!(five.name, "央视-5");
    }

    #[test]
    fn output_exclude_keeps_member_and_marks_hidden() {
        let mut config = config_with_source();
        let mut source = source();
        let entries = vec![entry("CCTV-1", "央视", "a", "http://up/1.m3u8")];
        set_override(&mut source, &entries[0], "央视", "exclude", None);
        let plan = plan(&config, &source, &entries);
        assert_eq!(plan.channels.len(), 1);
        assert!(plan.channels[0].output_hidden);

        apply(&mut config, &source, &plan, &HoldSet::default());
        assert_eq!(config.groups[0].channels.len(), 1);
        config.playlist.sources[0] = source.clone();
        let index = crate::naming::OutputIndex::new(&config);
        assert!(index.hidden(&config.groups[0].channels[0]));
    }

    #[test]
    fn visible_url_wins_over_hidden_duplicate() {
        let config = config_with_source();
        let mut source = source();
        let entries = vec![
            entry("隐藏", "央视", "h", "http://up/same.m3u8"),
            entry("可见", "央视", "v", "http://up/same.m3u8"),
        ];
        set_override(&mut source, &entries[0], "央视", "exclude", None);
        let plan = plan(&config, &source, &entries);
        assert_eq!(plan.channels.len(), 1);
        assert_eq!(plan.channels[0].source_name, "可见");
        assert!(!plan.channels[0].output_hidden);
    }

    #[test]
    fn delete_clears_channel_override_and_uses_source_name() {
        let mut config = config_with_source();
        let mut source = source();
        let entries = vec![entry("CCTV-1", "央视", "a", "http://up/1.m3u8")];
        set_override(&mut source, &entries[0], "央视", "keep", None);
        run(&mut config, &source, &entries);
        let channel = config.groups[0].channels[0].clone();
        exclude_channel(&mut config, &channel);
        assert!(config.playlist.sources[0].channel_overrides.is_empty());
        assert!(config.playlist.sources[0]
            .exclude
            .iter()
            .any(|pattern| pattern == "id:a"));
    }

    #[test]
    fn pinned_channel_name_survives_rule_change() {
        let mut config = config_with_source();
        let mut source = source();
        let entries = vec![entry("CCTV-1", "央视", "a", "http://up/1.m3u8")];
        run(&mut config, &source, &entries);
        config.groups[0].channels[0].sync_follow = false;
        config.groups[0].channels[0].name = "手工名".into();

        source.name_rules = vec![rule("CCTV-1", "新名")];
        run(&mut config, &source, &entries);
        assert_eq!(config.groups[0].channels[0].name, "手工名");
    }

    fn hold_existing(gid: &str, cid: &str, key: &str) -> HoldSet {
        HoldSet {
            existing: vec![HoldIdentity {
                gid: gid.into(),
                cid: cid.into(),
                key: key.into(),
            }],
            planned_keys: HashSet::new(),
        }
    }

    fn find_source_channel(
        config: &Config,
        source_id: &str,
        key: &str,
    ) -> Option<(String, String)> {
        config.groups.iter().find_map(|group| {
            group
                .channels
                .iter()
                .find(|channel| channel.source_id == source_id && channel.source_key == key)
                .map(|channel| (group.id.clone(), channel.id.clone()))
        })
    }

    #[test]
    fn apply_hold_keeps_old_key_and_skips_duplicate_add() {
        let mut config = config_with_source();
        let source = source();
        let old_entries = urls(&[("c1", "央视", "http://up/old.m3u8")]);
        run(&mut config, &source, &old_entries);
        let channel = config.groups[0].channels[0].clone();
        let gid = config.groups[0].id.clone();

        let new_entries = urls(&[("c1", "央视", "http://up/new.m3u8")]);
        let plan = plan(&config, &source, &new_entries);
        let mut hold = hold_existing(&gid, &channel.id, &channel.source_key);
        hold.planned_keys.insert(plan.channels[0].key.clone());

        let stats = apply(&mut config, &source, &plan, &hold);

        let channels = &config.groups[0].channels;
        assert_eq!(channels.len(), 1, "hold 不应新增重复频道");
        assert_eq!(channels[0].url, "http://up/old.m3u8");
        assert_eq!(channels[0].source_key, channel.source_key);
        assert_eq!(stats.added, 0);
        assert_eq!(stats.updated, 0);
    }

    #[test]
    fn apply_hold_protects_channel_from_removal() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[
            ("c1", "央视", "http://up/c1.m3u8"),
            ("c2", "央视", "http://up/c2.m3u8"),
        ]);
        run(&mut config, &source, &entries);
        let kept = config
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .find(|channel| channel.source_key == "id:c2")
            .cloned()
            .expect("c2 应存在");
        let gid = config.groups[0].id.clone();

        let plan = plan(&config, &source, &entries[..1]);
        let hold = hold_existing(&gid, &kept.id, &kept.source_key);
        let stats = apply(&mut config, &source, &plan, &hold);

        assert_eq!(stats.removed, 0);
        assert!(
            find_source_channel(&config, "s1", "id:c2").is_some(),
            "hold 频道不应被移出"
        );
    }

    #[test]
    fn apply_hold_does_not_create_group_for_held_only_target() {
        let mut config = config_with_source();
        let source = source();
        let entries = urls(&[("c1", "新组", "http://up/c1.m3u8")]);
        let plan = plan(&config, &source, &entries);
        let hold = HoldSet {
            existing: Vec::new(),
            planned_keys: HashSet::from([plan.channels[0].key.clone()]),
        };

        let stats = apply(&mut config, &source, &plan, &hold);

        assert!(config.groups.is_empty(), "只有 hold 候选的目标组不应创建");
        assert_eq!(stats.groups_created, 0);
        assert_eq!(stats.added, 0);
    }

    #[test]
    fn apply_hold_keeps_group_with_held_channel() {
        let mut config = config_with_source();
        let source = source();
        let mut group = Group {
            id: "g1".into(),
            name: "组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            source_group: "组".into(),
            ..Group::default()
        };
        set_sync_marker(&mut group, SYNC_NAME_KEY, "组");
        set_sync_marker(&mut group, SYNC_TARGET_KEY, "group:组");
        group.channels.push(Channel {
            id: "c1".into(),
            name: "频道".into(),
            source_name: "频道".into(),
            url: "http://up/c1.m3u8".into(),
            source_id: "s1".into(),
            source_key: "k1".into(),
            sync_follow: false,
            ..Channel::default()
        });
        config.groups.push(group);
        let plan = plan(&config, &source, &[]);
        let hold = hold_existing("g1", "c1", "k1");

        apply(&mut config, &source, &plan, &hold);

        let group = config
            .groups
            .iter()
            .find(|group| group.id == "g1")
            .expect("含 hold 频道的组不应删除");
        assert_eq!(group.origin, "sync");
        assert_eq!(group.source_id, "s1");
        assert_eq!(group.channels.len(), 1);
    }

    #[test]
    fn apply_hold_skips_channel_move() {
        let mut config = config_with_source();
        let source = source();
        let old_entries = urls(&[("c1", "旧组", "http://up/c1.m3u8")]);
        run(&mut config, &source, &old_entries);
        let gid = config.groups[0].id.clone();
        let channel = config.groups[0].channels[0].clone();

        let plan = plan(
            &config,
            &source,
            &urls(&[("c1", "新组", "http://up/c1.m3u8")]),
        );
        assert_eq!(plan.channels[0].key, channel.source_key);
        let mut hold = hold_existing(&gid, &channel.id, &channel.source_key);
        hold.planned_keys.insert(channel.source_key.clone());

        apply(&mut config, &source, &plan, &hold);

        assert_eq!(config.groups.len(), 1, "hold 不应建新组");
        assert_eq!(config.groups[0].id, gid);
        assert_eq!(config.groups[0].channels.len(), 1);
        assert_eq!(config.groups[0].channels[0].source_key, channel.source_key);
    }

    #[test]
    fn replacement_map_matches_url_rename_tvg_and_empty_name() {
        let mut config = config_with_source();
        config.quality.enabled = true;
        let source = source();
        let old_entries = vec![
            Entry {
                name: "旧名".into(),
                url: "http://up/a-old.m3u8".into(),
                group_title: Some("组A".into()),
                ..Entry::default()
            },
            entry("同一", "组B", "oldid", "http://up/b-old.m3u8"),
            Entry {
                name: String::new(),
                url: "http://up/c-old.m3u8".into(),
                group_title: Some("组C".into()),
                ..Entry::default()
            },
        ];
        run(&mut config, &source, &old_entries);
        let old = config
            .groups
            .iter()
            .flat_map(|group| {
                group.channels.iter().map(move |channel| {
                    (
                        group.id.clone(),
                        channel.id.clone(),
                        channel.source_key.clone(),
                        crate::quality::admission::url_hash_hex(&channel.url),
                    )
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(old.len(), 3, "三个旧频道应物化");

        let new_entries = vec![
            Entry {
                name: "新名".into(),
                url: "http://up/a-new.m3u8".into(),
                group_title: Some("组A".into()),
                ..Entry::default()
            },
            entry("同一", "组B", "newid", "http://up/b-new.m3u8"),
            Entry {
                name: String::new(),
                url: "http://up/c-new.m3u8".into(),
                group_title: Some("组C".into()),
                ..Entry::default()
            },
        ];
        let plan = plan(&config, &source, &new_entries);
        assert_eq!(plan.channels.len(), 3);
        let paired = pair_source_channels(&config, &source.id, &plan);
        assert!(paired.iter().all(Option::is_none));

        let map = match_replacements(&config, &source, &plan, &paired);

        assert_eq!(map.url_changes.len(), 3, "三种重配都应匹配");
        for planned in &plan.channels {
            let matched = map
                .url_changes
                .get(&planned.key)
                .unwrap_or_else(|| panic!("缺少 {} 的匹配", planned.key));
            let expected = old
                .iter()
                .find(|(_, _, key, _)| *key == matched.source_key)
                .expect("匹配应指向旧频道");
            assert_eq!(matched.gid, expected.0);
            assert_eq!(matched.cid, expected.1);
            assert_eq!(matched.url_hash, expected.3);
        }
        assert!(map.protected_existing.is_empty());
    }

    #[test]
    fn replacement_map_ambiguous_keeps_old_channel() {
        let mut config = config_with_source();
        config.quality.enabled = true;
        let source = source();
        let mut group = Group {
            id: "g".into(),
            name: "组".into(),
            origin: "manual".into(),
            channels: vec![
                Channel {
                    id: "c1".into(),
                    name: "同名".into(),
                    source_name: "同名".into(),
                    url: "http://up/old1.m3u8".into(),
                    source_id: "s1".into(),
                    source_key: "old1".into(),
                    sync_follow: true,
                    ..Channel::default()
                },
                Channel {
                    id: "c2".into(),
                    name: "同名".into(),
                    source_name: "同名".into(),
                    url: "http://up/old2.m3u8".into(),
                    source_id: "s1".into(),
                    source_key: "old2".into(),
                    sync_follow: true,
                    ..Channel::default()
                },
            ],
            ..Group::default()
        };
        set_extra(&mut group.channels[0], "group_title", Some("组"));
        set_extra(&mut group.channels[1], "group_title", Some("组"));
        config.groups.push(group);
        let entries = vec![entry("同名", "组", "newid", "http://up/new.m3u8")];
        let plan = plan(&config, &source, &entries);
        let paired = pair_source_channels(&config, &source.id, &plan);
        assert!(paired.iter().all(Option::is_none));

        let map = match_replacements(&config, &source, &plan, &paired);

        assert!(map.url_changes.is_empty(), "歧义候选不应改写为 url_change");
        assert!(map.protected_existing.contains("old1"));
        assert!(map.protected_existing.contains("old2"));
    }

    #[test]
    fn replacement_map_many_candidates_keep_old_channel() {
        let mut config = config_with_source();
        config.quality.enabled = true;
        let source = source();
        let mut group = Group {
            id: "g".into(),
            name: "组".into(),
            origin: "manual".into(),
            ..Group::default()
        };
        let mut channel = Channel {
            id: "c1".into(),
            name: "同名".into(),
            source_name: "同名".into(),
            url: "http://up/old.m3u8".into(),
            source_id: "s1".into(),
            source_key: "old1".into(),
            sync_follow: true,
            ..Channel::default()
        };
        set_extra(&mut channel, "group_title", Some("组"));
        group.channels.push(channel);
        config.groups.push(group);
        let entries = vec![
            entry("同名", "组", "new1", "http://up/new1.m3u8"),
            entry("同名", "组", "new2", "http://up/new2.m3u8"),
        ];
        let plan = plan(&config, &source, &entries);
        let paired = pair_source_channels(&config, &source.id, &plan);
        assert!(paired.iter().all(Option::is_none));

        let map = match_replacements(&config, &source, &plan, &paired);

        assert!(map.url_changes.is_empty(), "多个候选争用旧频道时不匹配");
        assert!(map.protected_existing.contains("old1"));
    }

    #[test]
    fn replacement_map_uses_per_group_position_when_groups_interleave() {
        let mut config = config_with_source();
        config.quality.enabled = true;
        let source = source();
        let unnamed = |url: &str, group: &str| Entry {
            name: String::new(),
            url: url.into(),
            group_title: Some(group.into()),
            ..Entry::default()
        };
        let old_entries = vec![
            unnamed("http://up/a1-old.m3u8", "组A"),
            unnamed("http://up/b1-old.m3u8", "组B"),
            unnamed("http://up/a2-old.m3u8", "组A"),
        ];
        run(&mut config, &source, &old_entries);
        let old_keys: HashMap<String, String> = config
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .map(|channel| (channel.url.clone(), channel.source_key.clone()))
            .collect();
        let group_a_urls: Vec<&str> = config
            .groups
            .iter()
            .find(|group| group.name == "组A")
            .expect("组A 应存在")
            .channels
            .iter()
            .map(|channel| channel.url.as_str())
            .collect();
        assert_eq!(
            group_a_urls,
            ["http://up/a1-old.m3u8", "http://up/a2-old.m3u8"]
        );

        let new_entries = vec![
            unnamed("http://up/a1-new.m3u8", "组A"),
            unnamed("http://up/b1-new.m3u8", "组B"),
            unnamed("http://up/a2-new.m3u8", "组A"),
        ];
        let plan = plan(&config, &source, &new_entries);
        let paired = pair_source_channels(&config, &source.id, &plan);
        assert!(paired.iter().all(Option::is_none));

        let map = match_replacements(&config, &source, &plan, &paired);

        assert_eq!(map.url_changes.len(), 3);
        let keys_by_url: HashMap<&str, &str> = plan
            .channels
            .iter()
            .map(|channel| (channel.url.as_str(), channel.key.as_str()))
            .collect();
        for (new_url, old_url) in [
            ("http://up/a1-new.m3u8", "http://up/a1-old.m3u8"),
            ("http://up/b1-new.m3u8", "http://up/b1-old.m3u8"),
            ("http://up/a2-new.m3u8", "http://up/a2-old.m3u8"),
        ] {
            let planned_key = keys_by_url[new_url];
            let matched = map
                .url_changes
                .get(planned_key)
                .unwrap_or_else(|| panic!("缺少 {new_url} 的匹配"));
            assert_eq!(matched.source_key, old_keys[old_url], "{new_url}");
        }
        assert!(map.protected_existing.is_empty());
    }

    #[test]
    fn replacement_map_matches_simultaneous_renames_and_empty_names() {
        let mut config = config_with_source();
        config.quality.enabled = true;
        let source = source();
        let old_entries = vec![
            Entry {
                name: "旧一".into(),
                url: "http://up/one-old.m3u8".into(),
                group_title: Some("组".into()),
                ..Entry::default()
            },
            Entry {
                name: "旧二".into(),
                url: "http://up/two-old.m3u8".into(),
                group_title: Some("组".into()),
                ..Entry::default()
            },
        ];
        run(&mut config, &source, &old_entries);
        let old_keys: HashMap<String, String> = config.groups[0]
            .channels
            .iter()
            .map(|channel| (channel.url.clone(), channel.source_key.clone()))
            .collect();
        let new_entries = vec![
            Entry {
                name: "新一".into(),
                url: "http://up/one-new.m3u8".into(),
                group_title: Some("组".into()),
                ..Entry::default()
            },
            Entry {
                name: String::new(),
                url: "http://up/two-new.m3u8".into(),
                group_title: Some("组".into()),
                ..Entry::default()
            },
        ];
        let plan = plan(&config, &source, &new_entries);
        let paired = pair_source_channels(&config, &source.id, &plan);
        assert!(paired.iter().all(Option::is_none));

        let map = match_replacements(&config, &source, &plan, &paired);

        assert_eq!(map.url_changes.len(), 2);
        let first = map
            .url_changes
            .get(&plan.channels[0].key)
            .expect("改名候选应匹配");
        assert_eq!(first.source_key, old_keys["http://up/one-old.m3u8"]);
        let second = map
            .url_changes
            .get(&plan.channels[1].key)
            .expect("空名称候选应匹配");
        assert_eq!(second.source_key, old_keys["http://up/two-old.m3u8"]);
        assert!(map.protected_existing.is_empty());
    }

    #[test]
    fn targeted_url_change_updates_url_group_and_migrates_key() {
        let mut config = config_with_source();
        let source = source();
        let old_entries = urls(&[("频道旧", "旧组", "http://up/old.m3u8")]);
        run(&mut config, &source, &old_entries);
        let old_group_id = config.groups[0].id.clone();
        let old_key = config.groups[0].channels[0].source_key.clone();

        let new_entries = vec![entry("频道新", "新组", "new-id", "http://up/new.m3u8")];
        let plan = plan(&config, &source, &new_entries);
        let planned = plan.channels[0].clone();
        let group = plan
            .groups
            .iter()
            .find(|group| group.target == planned.target)
            .cloned()
            .expect("计划分组应存在");

        let targets = apply_url_change(&mut config, &source, &old_key, &planned, &group)
            .expect("定向 URL 变化应成功");

        assert!(targets.applied);
        assert_eq!(targets.new_key, planned.key);
        assert_eq!(targets.migrations, vec![(old_key, planned.key.clone())]);
        assert!(
            !config.groups.iter().any(|group| group.id == old_group_id),
            "移空后的旧组应清理"
        );
        let new_group = config
            .groups
            .iter()
            .find(|group| group.id == targets.gid)
            .expect("目标组应存在");
        assert_eq!(new_group.name, group.name);
        assert_eq!(sync_marker(new_group, SYNC_TARGET_KEY), group.target);
        let channel = new_group
            .channels
            .iter()
            .find(|channel| channel.id == targets.cid)
            .expect("频道应移入目标组");
        assert_eq!(channel.url, "http://up/new.m3u8");
        assert_eq!(channel.name, "频道新");
        assert_eq!(channel.source_key, planned.key);
        assert_eq!(extra_str(channel, "tvg_id"), "new-id");
    }

    #[test]
    fn targeted_url_change_same_group_updates_in_place() {
        let mut config = config_with_source();
        let source = source();
        run(
            &mut config,
            &source,
            &urls(&[("频道旧", "央视", "http://up/old.m3u8")]),
        );
        let old_gid = config.groups[0].id.clone();
        let old_cid = config.groups[0].channels[0].id.clone();
        let old_key = config.groups[0].channels[0].source_key.clone();

        let new_entries = vec![entry("频道新", "央视", "new-id", "http://up/new.m3u8")];
        let plan = plan(&config, &source, &new_entries);
        let planned = plan.channels[0].clone();
        let group = plan.groups[0].clone();
        assert_eq!(group.target, "group:央视");

        let targets = apply_url_change(&mut config, &source, &old_key, &planned, &group)
            .expect("同组 URL 变化应成功");

        assert!(targets.applied);
        assert_eq!(targets.gid, old_gid);
        assert_eq!(targets.cid, old_cid);
        assert_eq!(targets.migrations, vec![(old_key, planned.key.clone())]);
        assert_eq!(config.groups.len(), 1);
        let channel = &config.groups[0].channels[0];
        assert_eq!(channel.id, old_cid);
        assert_eq!(channel.url, "http://up/new.m3u8");
        assert_eq!(channel.name, "频道新");
        assert_eq!(channel.source_key, planned.key);
    }

    #[test]
    fn targeted_new_candidate_adds_and_backfills_ids() {
        let mut config = config_with_source();
        let source = source();
        let entries = vec![entry("一套", "央视", "id1", "http://up/1.m3u8")];
        let plan = plan(&config, &source, &entries);
        let planned = plan.channels[0].clone();
        let planned_group = plan.groups[0].clone();

        let targets = apply_new_candidate(&mut config, &source, &planned, &planned_group)
            .expect("新增应成功");

        assert!(targets.applied);
        assert_eq!(targets.new_key, planned.key);
        assert!(!targets.gid.is_empty());
        assert!(!targets.cid.is_empty());
        assert!(targets.migrations.is_empty());
        let group = config
            .groups
            .iter()
            .find(|group| group.id == targets.gid)
            .expect("分组应存在");
        assert_eq!(sync_marker(group, SYNC_TARGET_KEY), planned_group.target);
        let channel = group
            .channels
            .iter()
            .find(|channel| channel.id == targets.cid)
            .expect("频道应存在");
        assert_eq!(channel.id, "id1");
        assert_eq!(channel.source_key, planned.key);
        assert_eq!(channel.url, "http://up/1.m3u8");
    }

    #[test]
    fn rejected_new_candidate_cleans_group_created_by_apply_new_candidate() {
        let mut config = config_with_source();
        let source = source();
        let entries = vec![
            entry("待拒", "拒绝组", "id1", "http://up/1.m3u8"),
            entry("保留", "保留组", "id2", "http://up/2.m3u8"),
        ];
        let plan = plan(&config, &source, &entries);
        let mut added = Vec::new();
        for planned in &plan.channels {
            let group = plan
                .groups
                .iter()
                .find(|group| group.target == planned.target)
                .expect("计划分组应存在");
            let targets =
                apply_new_candidate(&mut config, &source, planned, group).expect("新增应成功");
            added.push((planned.target.clone(), targets));
        }
        let (rejected_target, rejected) = &added[0];
        let group = config
            .groups
            .iter_mut()
            .find(|group| group.id == rejected.gid)
            .expect("拒绝组应存在");
        group.channels.retain(|channel| channel.id != rejected.cid);

        cleanup_empty_groups(&mut config, "s1", rejected_target);

        assert!(!config.groups.iter().any(|group| group.id == rejected.gid));
        let kept = &added[1].1;
        let group = config
            .groups
            .iter()
            .find(|group| group.id == kept.gid)
            .expect("保留组应存在");
        assert_eq!(group.channels.len(), 1);
    }

    #[test]
    fn rejected_new_candidate_reclaims_only_its_empty_group() {
        let mut config = config_with_source();
        let make_group = |id: &str, name: &str, target: &str, source_id: &str| {
            let mut group = Group {
                id: id.into(),
                name: name.into(),
                origin: "sync".into(),
                source_id: source_id.into(),
                source_group: name.into(),
                ..Group::default()
            };
            set_sync_marker(&mut group, SYNC_NAME_KEY, name);
            set_sync_marker(&mut group, SYNC_TARGET_KEY, target);
            group
        };
        let empty = make_group("g1", "空组", "group:空组", "s1");
        let mut full = make_group("g2", "有频道", "group:有频道", "s1");
        full.channels.push(Channel {
            id: "c1".into(),
            name: "频道".into(),
            url: "http://up/c1.m3u8".into(),
            source_id: "s1".into(),
            source_key: "k1".into(),
            sync_follow: true,
            ..Channel::default()
        });
        let mut manual = make_group("manual", "手工", "group:空组", "s1");
        manual.origin = "manual".into();
        let other_source = make_group("g3", "空组", "group:空组", "s2");
        config.groups.extend([empty, full, manual, other_source]);

        cleanup_empty_groups(&mut config, "s1", "group:空组");

        let ids: Vec<&str> = config
            .groups
            .iter()
            .map(|group| group.id.as_str())
            .collect();
        assert!(!ids.contains(&"g1"), "空同步组应删除");
        assert!(ids.contains(&"g2"), "有频道的组不应删除");
        assert!(ids.contains(&"manual"), "手工组不应删除");
        assert!(ids.contains(&"g3"), "其他源的组不应删除");
    }

    fn queue_config() -> Config {
        let mut config = config_with_source();
        config.quality.enabled = true;
        config.quality.queue_enabled = true;
        config.quality.probe_mode = "reachability".into();
        config
    }

    async fn queue_state_with(config: Config) -> (Arc<AppState>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("tvb-sub-{}", uuid::Uuid::new_v4()));
        let state = AppState::new(
            dir.join("tvb.db"),
            config,
            Arc::new(crate::logging::RingBuffer::default()),
        )
        .expect("state");
        *state.ffprobe_ready.write().await = Some(false);
        (Arc::new(state), dir)
    }

    fn source_state_for(
        config: &Config,
        source: &PlaylistSource,
        generation: u64,
        now: i64,
    ) -> SourceState {
        SourceState {
            source_id: source.id.clone(),
            incarnation: "inc-1".into(),
            generation,
            plan_hash: identity::plan_hash(config, source),
            resync_due: 0,
            recovery_attempts: 0,
            recovery_next_due: 0,
            updated_at: now,
        }
    }

    fn fetched_snapshot(
        state: &AppState,
        id: &str,
        entries: &[Entry],
        body: Option<String>,
    ) -> SyncFetch {
        fetched_snapshot_with_force(state, id, entries, body, false)
    }

    fn fetched_snapshot_with_force(
        state: &AppState,
        id: &str,
        entries: &[Entry],
        body: Option<String>,
        force: bool,
    ) -> SyncFetch {
        let config = state.snapshot().as_ref().clone();
        let source = config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == id)
            .expect("源应存在")
            .clone();
        let fetched_url = source.url.clone();
        let planned = plan(&config, &source, entries);
        SyncFetch {
            config,
            source,
            entries: entries.to_vec(),
            plan: planned,
            body,
            fetched_url,
            force,
        }
    }

    async fn commit_fetched(
        state: &Arc<AppState>,
        id: &str,
        fetched: SyncFetch,
    ) -> anyhow::Result<SyncCommitOutcome> {
        let ffprobe_ready = sync_ffprobe_ready(state, state.snapshot().as_ref()).await;
        let _admission = state.admission_lock.lock().await;
        sync_commit(state, id, fetched, ffprobe_ready)
    }

    async fn commit_snapshot(
        state: &Arc<AppState>,
        id: &str,
        entries: &[Entry],
        body: Option<String>,
    ) -> anyhow::Result<SyncCommitOutcome> {
        let fetched = fetched_snapshot(state, id, entries, body);
        commit_fetched(state, id, fetched).await
    }

    #[test]
    fn split_defers_new_and_url_change_but_not_exempt_or_fixed() {
        let mut config = config_with_source();
        config.quality.enabled = true;
        let mut source = source();
        source.quality_groups.insert("免检".into(), false);
        config.playlist.sources[0] = source.clone();
        let old_entries = vec![
            entry("B", "组", "b", "http://up/b-old.m3u8"),
            entry("D", "组", "d", "http://up/d.m3u8"),
        ];
        run(&mut config, &source, &old_entries);
        for group in &mut config.groups {
            for channel in &mut group.channels {
                if channel.name == "D" {
                    channel.sync_follow = false;
                }
            }
        }
        let new_entries = vec![
            entry("A", "组", "a", "http://up/a.m3u8"),
            entry("B", "组", "b", "http://up/b-new.m3u8"),
            entry("C", "免检", "c", "http://up/c.m3u8"),
            entry("D", "组", "d", "http://up/d.m3u8"),
        ];
        let planned = plan(&config, &source, &new_entries);
        let paired = pair_source_channels(&config, &source.id, &planned);
        let plan_hash = identity::plan_hash(&config, &source);
        let now = 10_000i64;
        let source_state = source_state_for(&config, &source, 3, now);
        let ctx = SplitContext {
            config: &config,
            source: &source,
            plan: &planned,
            state: &source_state,
            plan_hash: &plan_hash,
            ffprobe_ready: false,
            now,
        };
        let outcome = split_plan(&ctx, &paired).expect("split 应成功");

        let key_of = |name: &str| {
            planned
                .channels
                .iter()
                .find(|channel| channel.name == name)
                .expect("计划频道应存在")
                .key
                .clone()
        };
        let a_key = key_of("A");
        let b_key = key_of("B");
        let c_key = key_of("C");
        let d_key = key_of("D");
        assert_eq!(outcome.pending.len(), 2, "{:?}", outcome.pending);
        assert_eq!(outcome.plan.channels.len(), planned.channels.len());

        let item_a = outcome
            .pending
            .iter()
            .find(|row| row.planned_key == a_key)
            .expect("A 应延迟");
        assert_eq!(item_a.kind, PendingKind::New);
        assert!(item_a.existing_gid.is_empty());
        assert!(item_a.existing_cid.is_empty());
        assert!(item_a.existing_key.is_empty());
        assert_eq!(item_a.state, PendingState::AwaitingProbe);
        assert_eq!(item_a.next_due, now + LEASE_SECS);
        assert_eq!(item_a.attempts, 0);
        assert_eq!(item_a.guard_scope, GuardScope::Source);
        assert_eq!(item_a.generation, 3);
        assert_eq!(item_a.plan_hash, plan_hash);
        assert_eq!(item_a.payload_version, 1);
        assert_eq!(item_a.candidate_fingerprint.len(), 64);
        let payload_a: PendingPayload =
            serde_json::from_str(&item_a.payload).expect("A 载荷应合法");
        assert_eq!(payload_a.channel.key, a_key);

        let old_b = config
            .groups
            .iter()
            .flat_map(|group| group.channels.iter().map(move |channel| (group, channel)))
            .find(|(_, channel)| channel.name == "B")
            .expect("旧 B 应存在");
        let item_b = outcome
            .pending
            .iter()
            .find(|row| row.planned_key == b_key)
            .expect("B 应延迟");
        assert_eq!(item_b.kind, PendingKind::UrlChange);
        assert_eq!(item_b.existing_gid, old_b.0.id);
        assert_eq!(item_b.existing_cid, old_b.1.id);
        assert_eq!(item_b.existing_key, old_b.1.source_key);
        assert_eq!(
            item_b.existing_url_hash,
            crate::quality::admission::url_hash_hex(&old_b.1.url)
        );
        assert_eq!(item_b.state, PendingState::AwaitingProbe);
        assert_eq!(item_b.next_due, now + LEASE_SECS);
        assert_eq!(item_b.attempts, 0);
        assert_eq!(item_b.generation, 3);
        assert_eq!(item_b.plan_hash, plan_hash);
        assert_eq!(item_b.payload_version, 1);

        assert!(outcome.pending.iter().all(|row| row.planned_key != c_key));
        assert!(outcome.pending.iter().all(|row| row.planned_key != d_key));
        assert!(outcome.hold.holds_planned(&a_key));
        assert!(outcome.hold.holds_planned(&b_key));
        assert!(!outcome.hold.holds_planned(&c_key));
        assert!(!outcome.hold.holds_planned(&d_key));
        assert!(outcome
            .hold
            .contains_existing(&old_b.0.id, &old_b.1.id, &old_b.1.source_key));
        let old_d = config
            .groups
            .iter()
            .flat_map(|group| group.channels.iter().map(move |channel| (group, channel)))
            .find(|(_, channel)| channel.name == "D")
            .expect("旧 D 应存在");
        assert!(!outcome
            .hold
            .contains_existing(&old_d.0.id, &old_d.1.id, &old_d.1.source_key));
    }

    #[test]
    fn split_replacement_map_turns_rename_into_url_change_and_holds_old() {
        let mut config = config_with_source();
        config.quality.enabled = true;
        let source = source();
        let old_entries = vec![Entry {
            name: "旧名".into(),
            url: "http://up/old.m3u8".into(),
            group_title: Some("组".into()),
            ..Entry::default()
        }];
        run(&mut config, &source, &old_entries);
        let old_group_id = config.groups[0].id.clone();
        let old_cid = config.groups[0].channels[0].id.clone();
        let old_key = config.groups[0].channels[0].source_key.clone();
        let new_entries = vec![Entry {
            name: "新名".into(),
            url: "http://up/new.m3u8".into(),
            group_title: Some("组".into()),
            ..Entry::default()
        }];
        let planned = plan(&config, &source, &new_entries);
        let paired = pair_source_channels(&config, &source.id, &planned);
        assert!(paired.iter().all(Option::is_none), "改名候选不应配对");
        let plan_hash = identity::plan_hash(&config, &source);
        let now = 20_000i64;
        let source_state = source_state_for(&config, &source, 2, now);
        let ctx = SplitContext {
            config: &config,
            source: &source,
            plan: &planned,
            state: &source_state,
            plan_hash: &plan_hash,
            ffprobe_ready: false,
            now,
        };
        let outcome = split_plan(&ctx, &paired).expect("split 应成功");

        assert_eq!(outcome.pending.len(), 1);
        let planned_key = planned.channels[0].key.clone();
        let row = &outcome.pending[0];
        assert_eq!(row.kind, PendingKind::UrlChange);
        assert_eq!(row.existing_gid, old_group_id);
        assert_eq!(row.existing_cid, old_cid);
        assert_eq!(row.existing_key, old_key);
        assert_eq!(
            row.existing_url_hash,
            crate::quality::admission::url_hash_hex("http://up/old.m3u8")
        );
        assert_eq!(row.planned_key, planned_key);
        assert!(outcome
            .hold
            .contains_existing(&old_group_id, &old_cid, &old_key));
        assert!(outcome.hold.holds_planned(&planned_key));
        assert_eq!(
            outcome
                .replacements
                .url_changes
                .get(&planned_key)
                .map(|reference| reference.source_key.as_str()),
            Some(old_key.as_str())
        );
    }

    #[tokio::test]
    async fn sync_commit_generation_bumps_only_when_pending_changes() {
        let (state, dir) = queue_state_with(queue_config()).await;
        let entries_a = vec![entry("A", "组", "a", "http://up/a.m3u8")];
        let first = commit_snapshot(&state, "s1", &entries_a, Some("body".into()))
            .await
            .expect("首次同步");
        assert_eq!(first.generation, 1);
        assert!(first.pending_changed);
        let state_row = state
            .task_store
            .source_state("s1")
            .unwrap()
            .expect("源状态应创建");
        assert_eq!(state_row.generation, 1);
        assert_eq!(
            state_row.plan_hash,
            identity::plan_hash(&state.snapshot(), &state.snapshot().playlist.sources[0])
        );
        assert!(!state_row.incarnation.is_empty());
        let rows = state.task_store.pending_for_source("s1").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].generation, 1);

        let second = commit_snapshot(&state, "s1", &entries_a, Some("body".into()))
            .await
            .expect("同内容再同步");
        assert_eq!(second.generation, 1);
        assert!(!second.pending_changed);
        let state_row = state
            .task_store
            .source_state("s1")
            .unwrap()
            .expect("源状态");
        assert_eq!(state_row.generation, 1);
        let rows = state.task_store.pending_for_source("s1").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].generation, 1);

        let entries_ab = vec![
            entry("A", "组", "a", "http://up/a.m3u8"),
            entry("B", "组", "b", "http://up/b.m3u8"),
        ];
        let third = commit_snapshot(&state, "s1", &entries_ab, Some("body".into()))
            .await
            .expect("新增频道同步");
        assert_eq!(third.generation, 2);
        assert!(third.pending_changed);
        let state_row = state
            .task_store
            .source_state("s1")
            .unwrap()
            .expect("源状态");
        assert_eq!(state_row.generation, 2);
        let rows = state.task_store.pending_for_source("s1").unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.generation == 2));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_commit_immediate_apply_applies_only_non_deferred() {
        let mut config = queue_config();
        config
            .playlist
            .sources
            .iter_mut()
            .find(|source| source.id == "s1")
            .unwrap()
            .quality_groups
            .insert("免检".into(), false);
        let source = config.playlist.sources[0].clone();
        let old_entries = vec![
            entry("U", "组", "u", "http://up/u.m3u8"),
            entry("B", "组", "b", "http://up/b-old.m3u8"),
            entry("R", "组", "r", "http://up/r.m3u8"),
        ];
        run(&mut config, &source, &old_entries);
        let old_b = config
            .groups
            .iter()
            .flat_map(|group| group.channels.iter().map(move |channel| (group, channel)))
            .find(|(_, channel)| channel.name == "B")
            .map(|(group, channel)| {
                (
                    group.id.clone(),
                    channel.id.clone(),
                    channel.source_key.clone(),
                )
            })
            .expect("旧 B 应存在");
        let old_r = config
            .groups
            .iter()
            .flat_map(|group| group.channels.iter().map(move |channel| (group, channel)))
            .find(|(_, channel)| channel.name == "R")
            .map(|(_, channel)| channel.source_key.clone())
            .expect("旧 R 应存在");
        let (state, dir) = queue_state_with(config).await;
        let new_entries = vec![
            entry("U", "组", "u", "http://up/u.m3u8"),
            entry("B", "组", "b", "http://up/b-new.m3u8"),
            entry("E", "免检", "e", "http://up/e.m3u8"),
            entry("A", "延迟", "a", "http://up/a.m3u8"),
        ];
        let body = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"u\" group-title=\"组\",U\nhttp://up/u.m3u8\n",
            "#EXTINF:-1 tvg-id=\"b\" group-title=\"组\",B\nhttp://up/b-new.m3u8\n",
            "#EXTINF:-1 tvg-id=\"e\" group-title=\"免检\",E\nhttp://up/e.m3u8\n",
            "#EXTINF:-1 tvg-id=\"a\" group-title=\"延迟\",A\nhttp://up/a.m3u8\n",
        )
        .to_string();
        let now_before = crate::schedule::now_epoch();
        let outcome = commit_snapshot(&state, "s1", &new_entries, Some(body.clone()))
            .await
            .expect("同步");
        assert_eq!(outcome.pending_count, 2);
        assert_eq!(outcome.source_removed, 1);

        let snapshot = state.snapshot();
        let current_hash = identity::plan_hash(&snapshot, &snapshot.playlist.sources[0]);
        assert_eq!(
            state
                .task_store
                .source_state("s1")
                .unwrap()
                .unwrap()
                .plan_hash,
            current_hash,
            "源状态规划指纹必须等于提交后的配置"
        );
        assert!(
            state
                .task_store
                .pending_for_source("s1")
                .unwrap()
                .iter()
                .all(|row| row.plan_hash == current_hash),
            "pending 规划指纹必须等于提交后的配置"
        );
        let channels: Vec<&Channel> = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .filter(|channel| channel.source_id == "s1")
            .collect();
        assert!(channels.iter().any(|channel| channel.name == "U"));
        assert!(channels.iter().any(|channel| channel.name == "E"));
        assert!(!channels.iter().any(|channel| channel.name == "A"));
        let channel_b = channels
            .iter()
            .find(|channel| channel.name == "B")
            .expect("B 应保留");
        assert_eq!(channel_b.url, "http://up/b-old.m3u8");
        assert_eq!(channel_b.source_key, old_b.2);
        assert!(!channels.iter().any(|channel| channel.name == "R"));

        let rows = state.task_store.pending_for_source("s1").unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|row| row.kind == PendingKind::New));
        assert!(rows.iter().any(|row| row.kind == PendingKind::UrlChange));
        assert!(rows
            .iter()
            .all(|row| row.next_due >= now_before + LEASE_SECS));
        let work = crate::quality::worker::build_admission_work(
            &snapshot,
            &snapshot.playlist.sources[0],
            &rows,
            Some(&body),
            false,
        )
        .expect("构造准入工作");
        match work {
            crate::quality::worker::AdmissionWork::Items(items) => {
                assert_eq!(items.len(), 2, "提交后正文应仍能构造准入工作项")
            }
            crate::quality::worker::AdmissionWork::NeedsResync => {
                panic!("提交后正文不应要求重新同步")
            }
        }

        let removed = state
            .quality_store
            .get(&format!("sync:s1:{old_r}"))
            .unwrap()
            .expect("R 应写 source_removed");
        assert_eq!(removed.action, "source_removed");
        assert_eq!(removed.source_generation, outcome.generation);
        assert_eq!(removed.measured_at, removed.checked_at);
        assert!(removed.measured_at > 0);
        assert!(state
            .quality_store
            .get(&format!("sync:s1:{}", old_b.2))
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_commit_bumps_generation_when_immediate_apply_changes_plan_hash() {
        let mut config = queue_config();
        let source = config.playlist.sources[0].clone();
        let old_entries = vec![
            entry("A", "组", "a", "http://up/a.m3u8"),
            entry("R", "组", "r", "http://up/r.m3u8"),
        ];
        run(&mut config, &source, &old_entries);
        let old_r_key = config
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .find(|channel| channel.name == "R")
            .map(|channel| channel.source_key.clone())
            .expect("旧 R 应存在");
        let before_plan_hash = identity::plan_hash(&config, &source);
        let (state, dir) = queue_state_with(config).await;
        let now = crate::schedule::now_epoch();
        let snapshot = state.snapshot();
        let mut row = source_state_for(&snapshot, &snapshot.playlist.sources[0], 4, now);
        row.incarnation = "inc".into();
        put_source_state(&state, &row);

        let new_entries = vec![entry("A", "组", "a", "http://up/a.m3u8")];
        let outcome = commit_snapshot(&state, "s1", &new_entries, Some("body".into()))
            .await
            .expect("同步");
        assert_eq!(outcome.pending_count, 0, "pending 集合未变化");
        assert!(!outcome.pending_changed);
        assert_eq!(outcome.source_removed, 1);
        assert_eq!(outcome.generation, 5, "立即应用改变 plan_hash 必须自增代次");

        let saved = state.snapshot();
        let final_plan_hash = identity::plan_hash(&saved, &saved.playlist.sources[0]);
        assert_ne!(
            before_plan_hash, final_plan_hash,
            "立即移除频道应改变规划指纹"
        );
        let saved_state = state
            .task_store
            .source_state("s1")
            .unwrap()
            .expect("源状态");
        assert_eq!(saved_state.generation, 5);
        assert_eq!(saved_state.plan_hash, final_plan_hash);
        let removed = state
            .quality_store
            .get(&format!("sync:s1:{old_r_key}"))
            .unwrap()
            .expect("source_removed 应写入结果行");
        assert_eq!(removed.action, "source_removed");
        assert_eq!(removed.source_generation, 5);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_commit_repeated_after_immediate_apply_keeps_generation() {
        let mut config = queue_config();
        config
            .playlist
            .sources
            .iter_mut()
            .find(|source| source.id == "s1")
            .unwrap()
            .quality_groups
            .insert("免检".into(), false);
        let (state, dir) = queue_state_with(config).await;
        let new_entries = vec![
            entry("E", "免检", "e", "http://up/e.m3u8"),
            entry("A", "延迟", "a", "http://up/a.m3u8"),
        ];
        let first = commit_snapshot(&state, "s1", &new_entries, Some("body".into()))
            .await
            .expect("首次同步");
        assert_eq!(first.generation, 1);
        assert_eq!(first.pending_count, 1);
        let second = commit_snapshot(&state, "s1", &new_entries, Some("body".into()))
            .await
            .expect("重复同步");
        assert_eq!(second.pending_count, 1);
        assert!(
            !second.pending_changed,
            "立即应用后重复同步 pending 集合不应变化"
        );
        assert_eq!(second.generation, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_commit_replans_with_latest_config_or_returns_conflict() {
        let (state, dir) = queue_state_with(queue_config()).await;
        let entries_a = vec![entry("A", "组", "a", "http://up/a.m3u8")];
        commit_snapshot(&state, "s1", &entries_a, Some("body".into()))
            .await
            .expect("首次同步");
        let entries_ab = vec![
            entry("A", "组", "a", "http://up/a.m3u8"),
            entry("B", "组", "b", "http://up/b.m3u8"),
        ];
        let fetched = fetched_snapshot(&state, "s1", &entries_ab, Some("body".into()));
        let original_url = fetched.fetched_url.clone();
        state
            .commit_quality_config_tx(|_, config| {
                config.playlist.sources[0].url = "http://up/changed.m3u8".into();
                Ok(((), true))
            })
            .unwrap();
        let before_db = serde_json::to_string(&state.config_store.load().unwrap()).unwrap();
        let before_snapshot = serde_json::to_string(&*state.snapshot()).unwrap();
        let before_pending = state.task_store.pending_for_source("s1").unwrap();
        let before_state = state.task_store.source_state("s1").unwrap();
        let error = commit_fetched(&state, "s1", fetched)
            .await
            .expect_err("URL 变化应返回冲突");
        assert!(error.to_string().contains("源配置已变更"));
        assert_eq!(
            serde_json::to_string(&state.config_store.load().unwrap()).unwrap(),
            before_db
        );
        assert_eq!(
            serde_json::to_string(&*state.snapshot()).unwrap(),
            before_snapshot
        );
        assert_eq!(
            state.task_store.pending_for_source("s1").unwrap(),
            before_pending
        );
        assert_eq!(state.task_store.source_state("s1").unwrap(), before_state);

        // 恢复 URL，只改非规划字段 schedule：用最新配置提交。
        state
            .commit_quality_config_tx(|_, config| {
                config.playlist.sources[0].url = original_url;
                config.playlist.sources[0].schedule = "daily".into();
                Ok(((), true))
            })
            .unwrap();
        let fetched = fetched_snapshot(&state, "s1", &entries_ab, Some("body".into()));
        let outcome = commit_fetched(&state, "s1", fetched)
            .await
            .expect("非规划字段变更应提交");
        assert_eq!(outcome.generation, 2);
        let snapshot = state.snapshot();
        assert_eq!(snapshot.playlist.sources[0].schedule, "daily");
        assert_eq!(
            state.config_store.load().unwrap().unwrap().playlist.sources[0].schedule,
            "daily"
        );
        let rows = state.task_store.pending_for_source("s1").unwrap();
        assert_eq!(rows.len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_commit_replans_planning_fields_from_latest_config() {
        let (state, dir) = queue_state_with(queue_config()).await;
        let entries = vec![entry("A", "组", "a", "http://up/a.m3u8")];
        let fetched = fetched_snapshot(&state, "s1", &entries, Some("body".into()));
        assert_eq!(fetched.plan.groups[0].name, "组");
        state
            .commit_quality_config_tx(|_, config| {
                config.playlist.sources[0].group_prefix = "前缀".into();
                Ok(((), true))
            })
            .unwrap();
        commit_fetched(&state, "s1", fetched)
            .await
            .expect("规划字段变化应重新规划");
        let rows = state.task_store.pending_for_source("s1").unwrap();
        assert_eq!(rows.len(), 1);
        let payload: PendingPayload = serde_json::from_str(&rows[0].payload).expect("载荷应合法");
        assert_eq!(payload.group.name, "前缀组");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_commit_enqueues_admission_sync_with_generation_and_body() {
        let (state, dir) = queue_state_with(queue_config()).await;
        let entries = vec![entry("A", "组", "a", "http://up/a.m3u8")];
        let body = "#EXTM3U\n#EXTINF:-1,A\nhttp://up/a.m3u8\n".to_string();
        let outcome = commit_snapshot(&state, "s1", &entries, Some(body.clone()))
            .await
            .expect("同步");
        let now = crate::schedule::now_epoch();
        let slot = SlotKey::Source("s1".into());
        let queue_snapshot = state.quality_queue.snapshot(now);
        assert_eq!(queue_snapshot.queued, 1);
        assert_eq!(queue_snapshot.slots.len(), 1);
        assert_eq!(queue_snapshot.slots[0].slot, slot);
        assert_eq!(
            queue_snapshot.slots[0].queued_kinds,
            vec![crate::quality::queue::TaskKind::AdmissionSync]
        );
        let state_row = state
            .task_store
            .source_state("s1")
            .unwrap()
            .expect("源状态");
        assert_eq!(
            state
                .sources
                .statuses()
                .get("s1")
                .map(|s| s.gate_phase.as_str()),
            Some("queued")
        );
        let dispatched = state.quality_queue.try_dispatch(now).expect("应派发任务");
        let task = &dispatched.task;
        assert_eq!(task.kind, crate::quality::queue::TaskKind::AdmissionSync);
        assert_eq!(
            task.key,
            crate::quality::queue::TaskKey::AdmissionSync(slot.clone())
        );
        assert_eq!(task.source_id.as_deref(), Some("s1"));
        assert_eq!(task.incarnation, state_row.incarnation);
        assert_eq!(task.generation, outcome.generation);
        assert_eq!(task.body.as_deref(), Some(body.as_str()));
        assert!(!task.body_lazy);
        let _ = std::fs::remove_dir_all(dir);

        // 正文超过队列预算时由队列置为 lazy。
        let (state, dir) = queue_state_with(queue_config()).await;
        let oversized = "x".repeat(crate::quality::queue::MAX_QUEUED_BODY_BYTES.saturating_add(1));
        let outcome = commit_snapshot(&state, "s1", &entries, Some(oversized))
            .await
            .expect("同步");
        assert_eq!(outcome.pending_count, 1);
        let now = crate::schedule::now_epoch();
        let dispatched = state.quality_queue.try_dispatch(now).expect("应派发任务");
        assert!(dispatched.task.body.is_none());
        assert!(dispatched.task.body_lazy);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_with_no_pending_does_not_enqueue_admission_task() {
        let mut config = queue_config();
        let source = config.playlist.sources[0].clone();
        let entries = vec![entry("O", "组", "o", "http://up/o.m3u8")];
        run(&mut config, &source, &entries);
        let (state, dir) = queue_state_with(config).await;
        let now = crate::schedule::now_epoch();
        let slot = SlotKey::Source("s1".into());
        state.quality_queue.enqueue(
            Task::admission_sync(slot, "s1", "old", 9, Some("old".into()), false, now),
            now,
        );
        assert_eq!(state.quality_queue.snapshot(now).queued, 1);
        let outcome = commit_snapshot(&state, "s1", &entries, Some("body".into()))
            .await
            .expect("同步");
        assert_eq!(outcome.pending_count, 0);
        assert!(state
            .task_store
            .pending_for_source("s1")
            .unwrap()
            .is_empty());
        let snapshot = state.quality_queue.snapshot(now);
        assert_eq!(snapshot.queued, 0);
        assert_eq!(snapshot.running, 0);
        assert_eq!(
            state
                .sources
                .statuses()
                .get("s1")
                .map(|s| s.gate_phase.as_str()),
            Some("done")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_commit_recheck_blocks_empty_replan_without_writes() {
        let mut config = queue_config();
        let source = config.playlist.sources[0].clone();
        let old_entries = vec![entry("O", "组", "o", "http://up/o.m3u8")];
        run(&mut config, &source, &old_entries);
        let (state, dir) = queue_state_with(config).await;
        let entries = vec![
            entry("O", "组", "o", "http://up/o.m3u8"),
            entry("N", "组", "n", "http://up/n.m3u8"),
        ];
        let fetched = fetched_snapshot(&state, "s1", &entries, Some("body".into()));
        assert_eq!(fetched.plan.channels.len(), 2);
        // 抓取后修改过滤器，事务内重规划为空清单。
        state
            .commit_quality_config_tx(|_, config| {
                config.playlist.sources[0].exclude = vec!["*".into()];
                Ok(((), true))
            })
            .unwrap();
        let before_db = serde_json::to_string(&state.config_store.load().unwrap()).unwrap();
        let before_snapshot = serde_json::to_string(&*state.snapshot()).unwrap();
        let before_statuses = state.sources.statuses();
        let before_pending = state.task_store.pending_for_source("s1").unwrap();
        let before_source_state = state.task_store.source_state("s1").unwrap();
        let now = crate::schedule::now_epoch();
        let outcome = commit_fetched(&state, "s1", fetched)
            .await
            .expect("空清单应返回拦截结果");
        assert!(outcome.blocked);
        assert_eq!(outcome.pending_count, 0);
        assert_eq!(outcome.stats, ApplyStats::default());
        assert_eq!(
            serde_json::to_string(&state.config_store.load().unwrap()).unwrap(),
            before_db
        );
        assert_eq!(
            serde_json::to_string(&*state.snapshot()).unwrap(),
            before_snapshot
        );
        assert_eq!(
            state.task_store.pending_for_source("s1").unwrap(),
            before_pending
        );
        assert_eq!(
            state.task_store.source_state("s1").unwrap(),
            before_source_state
        );
        assert_eq!(state.sources.statuses(), before_statuses);
        assert_eq!(state.quality_queue.snapshot(now).queued, 0);
        assert!(state.quality_queue.snapshot(now).slots.is_empty());
        let snapshot = state.snapshot();
        assert!(
            snapshot
                .groups
                .iter()
                .flat_map(|group| group.channels.iter())
                .any(|channel| channel.name == "O"),
            "旧频道不得被清空拦截删除"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_commit_recheck_blocks_per_source_limit_without_writes() {
        let (state, dir) = queue_state_with(queue_config()).await;
        let entries = vec![
            entry("A", "组", "a", "http://up/a.m3u8"),
            entry("B", "组", "b", "http://up/b.m3u8"),
        ];
        let fetched = fetched_snapshot(&state, "s1", &entries, Some("body".into()));
        // 源上限参与 plan_hash，事务内会重规划；最新上限 1 仍拒绝 2 条计划。
        state
            .commit_quality_config_tx(|_, config| {
                config.playlist.sources[0].max_channels = 1;
                Ok(((), true))
            })
            .unwrap();
        let before_db = serde_json::to_string(&state.config_store.load().unwrap()).unwrap();
        let before_snapshot = serde_json::to_string(&*state.snapshot()).unwrap();
        let before_statuses = state.sources.statuses();
        let before_pending = state.task_store.pending_for_source("s1").unwrap();
        let before_source_state = state.task_store.source_state("s1").unwrap();
        let error = commit_fetched(&state, "s1", fetched)
            .await
            .expect_err("超过源上限应返回错误");
        assert!(
            error.to_string().contains("计划 2 条，超过上限 1"),
            "{error:#}"
        );
        assert_eq!(
            serde_json::to_string(&state.config_store.load().unwrap()).unwrap(),
            before_db
        );
        assert_eq!(
            serde_json::to_string(&*state.snapshot()).unwrap(),
            before_snapshot
        );
        assert_eq!(
            state.task_store.pending_for_source("s1").unwrap(),
            before_pending
        );
        assert_eq!(
            state.task_store.source_state("s1").unwrap(),
            before_source_state
        );
        assert_eq!(state.sources.statuses(), before_statuses);
        assert!(state
            .quality_queue
            .snapshot(crate::schedule::now_epoch())
            .slots
            .is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_commit_recheck_blocks_global_limit_without_writes() {
        let (state, dir) = queue_state_with(queue_config()).await;
        let entries = vec![
            entry("A", "组", "a", "http://up/a.m3u8"),
            entry("B", "组", "b", "http://up/b.m3u8"),
        ];
        let fetched = fetched_snapshot(&state, "s1", &entries, Some("body".into()));
        let plan_hash_before =
            identity::plan_hash(&state.snapshot(), &state.snapshot().playlist.sources[0]);
        // 全局上限不在 plan_hash 中，直接使用同一计划但按最新全局上限拦截。
        state
            .commit_quality_config_tx(|_, config| {
                config.playlist.sync_max_channels = 1;
                Ok(((), true))
            })
            .unwrap();
        assert_eq!(
            identity::plan_hash(&state.snapshot(), &state.snapshot().playlist.sources[0]),
            plan_hash_before,
            "全局上限不应改变源级规划指纹"
        );
        let before_db = serde_json::to_string(&state.config_store.load().unwrap()).unwrap();
        let before_snapshot = serde_json::to_string(&*state.snapshot()).unwrap();
        let before_statuses = state.sources.statuses();
        let before_pending = state.task_store.pending_for_source("s1").unwrap();
        let before_source_state = state.task_store.source_state("s1").unwrap();
        let error = commit_fetched(&state, "s1", fetched)
            .await
            .expect_err("超过全局上限应返回错误");
        assert!(
            error.to_string().contains("计划 2 条，超过上限 1"),
            "{error:#}"
        );
        assert_eq!(
            serde_json::to_string(&state.config_store.load().unwrap()).unwrap(),
            before_db
        );
        assert_eq!(
            serde_json::to_string(&*state.snapshot()).unwrap(),
            before_snapshot
        );
        assert_eq!(
            state.task_store.pending_for_source("s1").unwrap(),
            before_pending
        );
        assert_eq!(
            state.task_store.source_state("s1").unwrap(),
            before_source_state
        );
        assert_eq!(state.sources.statuses(), before_statuses);
        assert!(state
            .quality_queue
            .snapshot(crate::schedule::now_epoch())
            .slots
            .is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_commit_ambiguous_replacement_protects_old_from_source_removed() {
        let mut config = queue_config();
        let mut group = Group {
            id: "g".into(),
            name: "组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            source_group: "组".into(),
            ..Group::default()
        };
        for (index, key) in ["old1", "old2"].into_iter().enumerate() {
            let mut channel = Channel {
                id: format!("c{}", index + 1),
                name: "同名".into(),
                source_name: "同名".into(),
                url: format!("http://up/{key}.m3u8"),
                source_id: "s1".into(),
                source_key: key.into(),
                sync_follow: true,
                ..Channel::default()
            };
            set_extra(&mut channel, "group_title", Some("组"));
            group.channels.push(channel);
        }
        config.groups.push(group);
        let (state, dir) = queue_state_with(config).await;
        let entries = vec![entry("同名", "组", "newid", "http://up/new.m3u8")];
        let outcome = commit_snapshot(&state, "s1", &entries, Some("body".into()))
            .await
            .expect("同步");
        assert_eq!(outcome.pending_count, 1);
        assert_eq!(
            outcome.source_removed, 0,
            "保护旧频道不得生成 source_removed"
        );
        let rows = state.task_store.pending_for_source("s1").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, PendingKind::New);
        assert!(state.quality_store.get("sync:s1:old1").unwrap().is_none());
        assert!(state.quality_store.get("sync:s1:old2").unwrap().is_none());
        let snapshot = state.snapshot();
        let keys: Vec<&str> = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .map(|channel| channel.source_key.as_str())
            .collect();
        assert!(keys.contains(&"old1"));
        assert!(keys.contains(&"old2"));
        let _ = std::fs::remove_dir_all(dir);
    }

    async fn serve_queue_playlist() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base = format!("http://{addr}");
        let list_body =
            format!("#EXTM3U\n#EXTINF:-1 tvg-id=\"a\" group-title=\"组\",A\n{base}/media.m3u8\n");
        let app = axum::Router::new()
            .route(
                "/list.m3u8",
                axum::routing::get(move || {
                    let body = list_body.clone();
                    async move { body }
                }),
            )
            .route(
                "/media.m3u8",
                axum::routing::get(|| async { "#EXTM3U\n#EXT-X-ENDLIST\n" }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        base
    }

    #[tokio::test]
    async fn queue_enabled_default_is_true_and_false_uses_legacy_gate() {
        assert!(Config::default().quality.queue_enabled);
        let base = serve_queue_playlist().await;
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.queue_enabled = false;
        config.quality.probe_mode = "reachability".into();
        let mut source = source();
        source.url = format!("{base}/list.m3u8");
        config.playlist.sources.push(source);
        let (state, dir) = queue_state_with(config).await;
        let report = sync_source(&state, "s1", false).await.expect("同步");
        assert!(!report.blocked);
        assert_eq!(report.gate_admitted, 1, "{report:?}");
        assert!(state
            .task_store
            .pending_for_source("s1")
            .unwrap()
            .is_empty());
        let now = crate::schedule::now_epoch();
        assert_eq!(state.quality_queue.snapshot(now).queued, 0);
        let snapshot = state.snapshot();
        let channel = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .find(|channel| channel.name == "A")
            .expect("旧门控应立即写入频道");
        assert_eq!(channel.url, format!("{base}/media.m3u8"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn legacy_sync_removed_result_uses_source_generation() {
        let base = serve_queue_playlist().await;
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.queue_enabled = false;
        config.quality.probe_mode = "reachability".into();
        let mut source = source();
        source.url = format!("{base}/list.m3u8");
        config.playlist.sources = vec![source];
        config.groups.push(Group {
            id: "g".into(),
            name: "组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            source_group: "组".into(),
            channels: vec![Channel {
                id: "old".into(),
                name: "旧".into(),
                url: "http://up/old.m3u8".into(),
                source_id: "s1".into(),
                source_key: "oldkey".into(),
                sync_follow: true,
                ..Channel::default()
            }],
            ..Group::default()
        });
        let (state, dir) = queue_state_with(config).await;
        let now = crate::schedule::now_epoch();
        let snapshot = state.snapshot();
        let mut row = source_state_for(&snapshot, &snapshot.playlist.sources[0], 2, now);
        row.incarnation = "inc".into();
        put_source_state(&state, &row);
        state
            .quality_store
            .upsert(&QualityResult {
                key: "sync:s1:oldkey".into(),
                scope: "sync".into(),
                source_id: "s1".into(),
                source_key: "oldkey".into(),
                gid: "g".into(),
                cid: "old".into(),
                name: "旧".into(),
                target_group: "组".into(),
                url_hash: url_hash_hex("http://up/old.m3u8"),
                url: "http://up/old.m3u8".into(),
                action: "admitted".into(),
                reason: "pass".into(),
                ok: true,
                checked_at: now - 60,
                measured_at: now - 60,
                source_generation: 2,
                guard_scope: "source".into(),
                ..QualityResult::default()
            })
            .expect("写入旧结果");

        let report = sync_source(&state, "s1", false).await.expect("旧路径同步");
        assert!(!report.blocked);
        let removed = state
            .quality_store
            .get("sync:s1:oldkey")
            .expect("读取结果")
            .expect("source_removed 必须覆盖旧代次准入行");
        assert_eq!(removed.action, "source_removed");
        assert_eq!(removed.reason, "source_removed");
        assert!(
            removed.source_generation > 2,
            "移除结果必须使用高于旧队列行的真实代次"
        );
        assert_eq!(
            removed.source_generation,
            state.task_store.source_generation_for("s1"),
            "结果代次与源状态代次一致"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn legacy_sync_without_removals_does_not_bump_generation() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = serve_text_playlist("#EXTM3U\n", 0, hits).await;
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.queue_enabled = false;
        config.quality.probe_mode = "reachability".into();
        let mut source = source();
        source.url = format!("{base}/list.m3u8");
        config.playlist.sources = vec![source];
        let (state, dir) = queue_state_with(config).await;
        let now = crate::schedule::now_epoch();
        let snapshot = state.snapshot();
        let mut row = source_state_for(&snapshot, &snapshot.playlist.sources[0], 2, now);
        row.incarnation = "inc".into();
        put_source_state(&state, &row);

        let report = sync_source(&state, "s1", false)
            .await
            .expect("旧路径空同步");
        assert!(!report.blocked);
        assert_eq!(
            state.task_store.source_generation_for("s1"),
            2,
            "没有移除结果的旧路径同步不得提升源代次"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn legacy_sync_channel_change_does_not_trigger_config_hooks() {
        let base = serve_queue_playlist().await;
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.queue_enabled = false;
        config.quality.probe_mode = "reachability".into();
        let mut source = source();
        source.url = format!("{base}/list.m3u8");
        config.playlist.sources = vec![source];
        let (state, dir) = queue_state_with(config).await;
        let now = crate::schedule::now_epoch();
        let snapshot = state.snapshot();
        let mut row = source_state_for(&snapshot, &snapshot.playlist.sources[0], 2, now);
        row.incarnation = "inc".into();
        let seeded_plan_hash = row.plan_hash.clone();
        put_source_state(&state, &row);

        let report = sync_source(&state, "s1", false).await.expect("旧路径同步");
        assert!(!report.blocked);
        assert_eq!(report.gate_admitted, 1, "{report:?}");
        let snapshot = state.snapshot();
        let channel = snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .find(|channel| channel.name == "A")
            .expect("新增频道必须应用");
        assert_eq!(channel.source_id, "s1");
        assert_ne!(
            crate::quality::identity::plan_hash(&snapshot, &snapshot.playlist.sources[0]),
            seeded_plan_hash,
            "本用例必须改变配置 plan_hash"
        );
        let after = state
            .task_store
            .source_state("s1")
            .unwrap()
            .expect("s1 状态");
        assert_eq!(after.generation, 2, "内部写入不得触发钩子自增代次");
        assert_eq!(after.resync_due, 0, "内部写入不得触发钩子设置 resync_due");
        assert_eq!(after.plan_hash, seeded_plan_hash);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_commit_fresh_state_clears_stale_results() {
        let mut config = queue_config();
        config.groups.push(Group {
            id: "g".into(),
            name: "组".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            source_group: "组".into(),
            channels: vec![Channel {
                id: "old".into(),
                name: "旧".into(),
                url: "http://up/old.m3u8".into(),
                source_id: "s1".into(),
                source_key: "oldkey".into(),
                sync_follow: true,
                ..Channel::default()
            }],
            ..Group::default()
        });
        let (state, dir) = queue_state_with(config).await;
        state
            .quality_store
            .upsert(&QualityResult {
                key: "sync:s1:oldkey".into(),
                scope: "sync".into(),
                source_id: "s1".into(),
                source_key: "oldkey".into(),
                gid: "g".into(),
                cid: "old".into(),
                name: "旧".into(),
                target_group: "组".into(),
                url_hash: url_hash_hex("http://up/old.m3u8"),
                url: "http://up/old.m3u8".into(),
                action: "admitted".into(),
                reason: "pass".into(),
                ok: true,
                checked_at: 1,
                measured_at: 1,
                source_generation: 2,
                guard_scope: "source".into(),
                ..QualityResult::default()
            })
            .expect("写入旧代次结果");

        let entries = vec![entry("A", "组", "a", "http://up/a.m3u8")];
        let outcome = commit_snapshot(&state, "s1", &entries, Some("body".into()))
            .await
            .expect("同步");
        assert_eq!(outcome.generation, 1, "缺失状态应从 generation=1 重建");
        let state_row = state
            .task_store
            .source_state("s1")
            .unwrap()
            .expect("源状态应创建");
        assert_eq!(state_row.generation, 1);
        assert!(
            state.quality_store.get("sync:s1:oldkey").unwrap().is_none(),
            "重建源状态时旧代次结果必须删除"
        );
        state
            .quality_store
            .upsert(&QualityResult {
                key: "sync:s1:oldkey".into(),
                scope: "sync".into(),
                source_id: "s1".into(),
                source_key: "oldkey".into(),
                gid: "g".into(),
                cid: "old".into(),
                name: "旧".into(),
                target_group: "组".into(),
                url_hash: url_hash_hex("http://up/old.m3u8"),
                url: "http://up/old.m3u8".into(),
                action: "admitted".into(),
                reason: "pass".into(),
                ok: true,
                checked_at: 2,
                measured_at: 2,
                source_generation: 1,
                guard_scope: "source".into(),
                ..QualityResult::default()
            })
            .expect("写入新代次结果");
        let fresh = state
            .quality_store
            .get("sync:s1:oldkey")
            .unwrap()
            .expect("旧行清理后新代次结果应可写入");
        assert_eq!(fresh.source_generation, 1);
        assert_eq!(fresh.action, "admitted");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_ffprobe_ready_skips_lookup_when_disabled() {
        let (state, dir) = queue_state_with(queue_config()).await;
        *state.ffprobe_ready.write().await = None;
        let mut config = (*state.snapshot()).clone();
        config.quality.ffprobe = false;
        assert!(!sync_ffprobe_ready(&state, &config).await);
        assert!(
            state.ffprobe_ready.read().await.is_none(),
            "关闭 ffprobe 不得在同步路径触发可用性检测"
        );
        config.quality.ffprobe = true;
        *state.ffprobe_ready.write().await = Some(true);
        assert!(sync_ffprobe_ready(&state, &config).await);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_source_queue_mode_enqueues_pending_and_body() {
        let base = serve_queue_playlist().await;
        let mut config = queue_config();
        config.playlist.sources[0].url = format!("{base}/list.m3u8");
        let (state, dir) = queue_state_with(config).await;
        let report = sync_source(&state, "s1", false).await.expect("同步");
        assert!(!report.blocked);
        assert_eq!(report.gate_admitted, 0);
        let rows = state.task_store.pending_for_source("s1").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, PendingKind::New);
        let snapshot = state.snapshot();
        assert!(snapshot
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .all(|channel| channel.source_id != "s1"));
        let now = crate::schedule::now_epoch();
        assert_eq!(state.quality_queue.snapshot(now).queued, 1);
        assert_eq!(
            state
                .sources
                .statuses()
                .get("s1")
                .map(|s| s.gate_phase.as_str()),
            Some("queued")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    async fn serve_text_playlist(
        body: &'static str,
        fail_first: usize,
        hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> String {
        use axum::response::IntoResponse;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = axum::Router::new().route(
            "/list.m3u8",
            axum::routing::get(move || {
                let hits = hits.clone();
                async move {
                    let count = hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    if count <= fail_first {
                        (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "fail").into_response()
                    } else {
                        (axum::http::StatusCode::OK, body).into_response()
                    }
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    fn put_source_state(state: &AppState, row: &SourceState) {
        let mut conn = state.conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = conn.transaction().expect("事务");
        TaskStore::put_source_state_tx(&tx, row).expect("写源状态");
        tx.commit().expect("提交");
    }

    #[tokio::test]
    async fn run_due_treats_resync_due_as_due_and_applies_recovery_backoff() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let hits_s1 = Arc::new(AtomicUsize::new(0));
        let base_s1 = serve_text_playlist(
            "#EXTM3U\n#EXTINF:-1 tvg-id=\"a\" group-title=\"组\",A\nhttp://up/media.m3u8\n",
            0,
            hits_s1.clone(),
        )
        .await;
        let hits_s2 = Arc::new(AtomicUsize::new(0));
        let base_s2 = serve_text_playlist("#EXTM3U\n", 999, hits_s2.clone()).await;
        let mut config = queue_config();
        config.playlist.sources[0].url = format!("{base_s1}/list.m3u8");
        let mut source_s2 = source();
        source_s2.id = "s2".into();
        source_s2.url = format!("{base_s2}/list.m3u8");
        config.playlist.sources.push(source_s2);
        let (state, dir) = queue_state_with(config).await;
        let now = crate::schedule::now_epoch();
        let config = state.snapshot();
        for source in &config.playlist.sources {
            let mut row = source_state_for(&config, source, 1, now);
            row.incarnation = format!("inc-{}", source.id);
            row.resync_due = now - 1;
            put_source_state(&state, &row);
            state.sources.mark_success(&source.id);
        }

        let mut failures = HashMap::new();
        run_due(&state, &mut failures).await;
        assert_eq!(
            hits_s1.load(Ordering::SeqCst),
            1,
            "resync_due 忽略 last_try 与间隔"
        );
        let row_s1 = state
            .task_store
            .source_state("s1")
            .expect("查询")
            .expect("s1 状态");
        assert_eq!(row_s1.resync_due, 0);
        assert_eq!(row_s1.recovery_attempts, 0);
        assert_eq!(row_s1.recovery_next_due, 0);
        assert_eq!(
            hits_s2.load(Ordering::SeqCst),
            1,
            "失败的 resync 源也会被尝试"
        );
        let row_s2 = state
            .task_store
            .source_state("s2")
            .expect("查询")
            .expect("s2 状态");
        assert_eq!(row_s2.recovery_attempts, 1);
        assert!(row_s2.recovery_next_due >= now + 60);
        assert_ne!(row_s2.resync_due, 0, "失败必须保留 resync_due");

        run_due(&state, &mut failures).await;
        assert_eq!(hits_s2.load(Ordering::SeqCst), 1, "恢复退避未到时不得重试");
        assert_eq!(
            hits_s1.load(Ordering::SeqCst),
            1,
            "非 resync 源按正常间隔跳过"
        );

        let mut due_row = row_s2;
        due_row.recovery_next_due = crate::schedule::now_epoch() - 1;
        put_source_state(&state, &due_row);
        run_due(&state, &mut failures).await;
        assert_eq!(hits_s2.load(Ordering::SeqCst), 2, "退避到期后重试");
        let retried = state
            .task_store
            .source_state("s2")
            .expect("查询")
            .expect("s2 状态");
        assert_eq!(retried.recovery_attempts, 2);
        assert!(retried.recovery_next_due > now + 60, "第二次失败退避加倍");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sync_does_not_overwrite_active_gate_phase_with_done() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let hits = Arc::new(AtomicUsize::new(0));
        let base = serve_text_playlist("#EXTM3U\n", 0, hits.clone()).await;
        let mut config = queue_config();
        config.playlist.sources[0].url = format!("{base}/list.m3u8");
        let (state, dir) = queue_state_with(config).await;
        let now = crate::schedule::now_epoch();
        let task = Task::admission_retry(SlotKey::Source("s1".into()), "s1", "inc", 1, now);
        state.quality_queue.enqueue(task.clone(), now);
        let dispatched = state.quality_queue.try_dispatch(now).expect("运行任务");
        assert_eq!(dispatched.task.task_id, task.task_id);
        state.sources.set_gate_phase("s1", "gating", now);

        let report = sync_source(&state, "s1", false).await.expect("同步");
        assert!(!report.blocked);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(
            state.quality_queue.slot_busy(&SlotKey::Source("s1".into())),
            "运行中的任务仍占用槽"
        );
        assert!(
            dispatched.task.cancel.is_cancelled(),
            "同步提交应取消同源槽任务"
        );
        assert_eq!(
            state
                .sources
                .statuses()
                .get("s1")
                .map(|status| status.gate_phase.as_str()),
            Some("gating"),
            "同步不得用 done 覆盖仍有任务的 gating"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn set_channel_target(
        source: &mut PlaylistSource,
        ent: &Entry,
        group: &str,
        mode: &str,
        value: &str,
    ) {
        let key = crate::naming::rule_key(ent, group);
        let item = source.channel_overrides.entry(key).or_insert_with(|| {
            crate::config::model::ChannelOverride {
                tvg_id: ent.tvg_id.clone().unwrap_or_default().to_lowercase(),
                name: ent.name.clone(),
                group: group.into(),
                url_hash: crate::naming::url_hash(&ent.url),
                ..crate::config::model::ChannelOverride::default()
            }
        });
        item.target_group = Some(crate::config::model::ChannelGroupTarget {
            mode: mode.into(),
            value: value.into(),
        });
    }

    fn group_by_name<'a>(config: &'a Config, name: &str) -> &'a Group {
        config
            .groups
            .iter()
            .find(|group| group.name == name)
            .unwrap_or_else(|| panic!("缺少分组 {name}"))
    }

    #[test]
    fn channel_targets_split_group_into_different_targets() {
        let mut config = config_with_source();
        config.groups.push(Group {
            id: "g-sports".into(),
            name: "体育".into(),
            origin: "manual".into(),
            mode: "dash".into(),
            format: "mpd".into(),
            ..Group::default()
        });
        let mut source = source();
        let entries = urls(&[
            ("c1", "新闻", "http://up/c1.m3u8"),
            ("c2", "新闻", "http://up/c2.m3u8"),
            ("c3", "新闻", "http://up/c3.m3u8"),
            ("c4", "新闻", "http://up/c4.m3u8"),
        ]);
        set_channel_target(&mut source, &entries[0], "新闻", "existing", "g-sports");
        set_channel_target(&mut source, &entries[1], "新闻", "new", "新组");
        set_channel_target(&mut source, &entries[2], "新闻", "map", "映射组");
        config.playlist.sources[0] = source.clone();

        let stats = run(&mut config, &source, &entries);
        assert_eq!(stats.added, 4);
        assert_eq!(stats.groups_created, 3);
        assert_eq!(config.groups.len(), 4);
        let sports = group_by_name(&config, "体育");
        assert_eq!(sports.id, "g-sports");
        assert_eq!(sports.mode, "dash", "已有组设置保留");
        assert_eq!(sports.channels[0].id, "c1");
        let fresh = group_by_name(&config, "新组");
        assert_eq!(sync_marker(fresh, SYNC_TARGET_KEY), "new:新组");
        assert_eq!(fresh.channels[0].id, "c2");
        let mapped = group_by_name(&config, "映射组");
        assert_eq!(
            sync_marker(mapped, SYNC_TARGET_KEY),
            "cmap:新闻\u{1f}映射组"
        );
        assert_eq!(mapped.channels[0].id, "c3");
        let news = group_by_name(&config, "新闻");
        assert_eq!(news.channels[0].id, "c4");

        let stats = run(&mut config, &source, &entries);
        assert_eq!(
            (stats.added, stats.updated, stats.groups_created),
            (0, 0, 0)
        );
        assert_eq!(config.groups.len(), 4);
    }

    #[test]
    fn channel_map_and_new_identity_rules() {
        let mut config = config_with_source();
        let mut source = source();
        source.group_prefix = "源·".into();
        let entries = urls(&[
            ("a1", "新闻", "http://up/a1.m3u8"),
            ("a2", "体育", "http://up/a2.m3u8"),
            ("a3", "新闻", "http://up/a3.m3u8"),
            ("a4", "体育", "http://up/a4.m3u8"),
            ("a5", "新闻", "http://up/a5.m3u8"),
        ]);
        set_channel_target(&mut source, &entries[0], "新闻", "map", "同名");
        set_channel_target(&mut source, &entries[1], "体育", "map", "同名");
        set_channel_target(&mut source, &entries[2], "新闻", "new", "合并");
        set_channel_target(&mut source, &entries[3], "体育", "new", "合并");
        set_channel_target(&mut source, &entries[4], "新闻", "map", "新闻");
        config.playlist.sources[0] = source.clone();

        run(&mut config, &source, &entries);
        assert_eq!(
            config
                .groups
                .iter()
                .filter(|group| group.name == "源·同名")
                .count(),
            2,
            "映射为按原分组建立独立子组"
        );
        let merged = group_by_name(&config, "源·合并");
        assert_eq!(sync_marker(merged, SYNC_TARGET_KEY), "new:合并");
        assert_eq!(merged.channels.len(), 2, "新建组同名跨原分组合并");
        let news = group_by_name(&config, "源·新闻");
        assert_eq!(
            sync_marker(news, SYNC_TARGET_KEY),
            "group:新闻",
            "映射为同名时沿用分组默认身份"
        );
        assert_eq!(news.channels.len(), 1);
    }

    #[test]
    fn channel_target_bypasses_unlisted_drop_in_sync() {
        let mut config = config_with_source();
        let mut source = source();
        source.group_mode = "map".into();
        source.unlisted_groups = "drop".into();
        source.group_map.insert("保留组".into(), "保留组".into());
        let entries = urls(&[
            ("a", "丢弃组", "http://up/a.m3u8"),
            ("b", "丢弃组", "http://up/b.m3u8"),
        ]);
        set_channel_target(&mut source, &entries[0], "丢弃组", "map", "专题");
        config.playlist.sources[0] = source.clone();
        let stats = run(&mut config, &source, &entries);
        assert_eq!(stats.added, 1);
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].name, "专题");
        assert_eq!(config.groups[0].channels[0].name, "a");
    }

    #[test]
    fn clearing_channel_target_moves_channel_back_and_cleans_group() {
        let mut config = config_with_source();
        let base = source();
        let entries = urls(&[
            ("c1", "新闻", "http://up/c1.m3u8"),
            ("c2", "新闻", "http://up/c2.m3u8"),
        ]);
        run(&mut config, &base, &entries);
        let mut moved = base.clone();
        set_channel_target(&mut moved, &entries[1], "新闻", "new", "新组");
        run(&mut config, &moved, &entries);
        assert_eq!(config.groups.len(), 2);
        assert_eq!(group_by_name(&config, "新组").channels[0].id, "c2");
        assert_eq!(group_by_name(&config, "新闻").channels[0].id, "c1");

        let stats = run(&mut config, &base, &entries);
        assert_eq!(stats.groups_removed, 1);
        assert_eq!(config.groups.len(), 1);
        let news = group_by_name(&config, "新闻");
        let ids: Vec<&str> = news.channels.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["c1", "c2"], "移动保留原频道 id 并回到计划顺序");
    }

    #[test]
    fn fixed_channel_is_not_moved_until_follow_restored() {
        let mut config = config_with_source();
        let base = source();
        let entries = urls(&[
            ("c1", "新闻", "http://up/c1.m3u8"),
            ("c2", "新闻", "http://up/c2.m3u8"),
        ]);
        run(&mut config, &base, &entries);
        config.groups[0].channels[0].sync_follow = false;
        let mut moved = base.clone();
        set_channel_target(&mut moved, &entries[0], "新闻", "new", "新组");
        let stats = run(&mut config, &moved, &entries);
        assert_eq!(
            (stats.groups_created, stats.groups_removed),
            (0, 0),
            "固定频道不触发空目标组建删"
        );
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].name, "新闻", "固定频道不移动");
        let ids: Vec<&str> = config.groups[0]
            .channels
            .iter()
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(ids, ["c1", "c2"]);

        config.groups[0].channels[0].sync_follow = true;
        run(&mut config, &moved, &entries);
        assert_eq!(config.groups.len(), 2);
        assert_eq!(group_by_name(&config, "新组").channels[0].id, "c1");
        assert_eq!(group_by_name(&config, "新闻").channels[0].id, "c2");
    }

    #[test]
    fn channel_target_changes_plan_hash() {
        let config = config_with_source();
        let mut source = source();
        let entries = urls(&[("c1", "新闻", "http://up/c1.m3u8")]);
        let before = crate::quality::identity::plan_hash(&config, &source);
        set_channel_target(&mut source, &entries[0], "新闻", "map", "专题");
        let after = crate::quality::identity::plan_hash(&config, &source);
        assert_ne!(before, after);
    }

    #[test]
    fn channel_map_inherits_resolved_existing_group_target() {
        let mut config = config_with_source();
        config.groups.push(Group {
            id: "g-sports".into(),
            name: "体育".into(),
            origin: "manual".into(),
            mode: "dash".into(),
            ..Group::default()
        });
        let mut source = source();
        source.group_prefix = "源·".into();
        source.merge_into.insert("新闻".into(), "g-sports".into());
        let entries = urls(&[
            ("a1", "新闻", "http://up/a1.m3u8"),
            ("a2", "新闻", "http://up/a2.m3u8"),
        ]);
        set_channel_target(&mut source, &entries[0], "新闻", "map", "体育");
        set_channel_target(&mut source, &entries[1], "新闻", "map", "新闻");
        config.playlist.sources[0] = source.clone();

        run(&mut config, &source, &entries);
        assert_eq!(config.groups.len(), 2);
        let sports = group_by_name(&config, "体育");
        assert_eq!(sports.id, "g-sports");
        assert_eq!(sports.mode, "dash");
        assert_eq!(
            sports.channels[0].id, "a1",
            "映射为已有组名应沿用分组默认目标"
        );
        let mapped = group_by_name(&config, "源·新闻");
        assert_eq!(sync_marker(mapped, SYNC_TARGET_KEY), "cmap:新闻\u{1f}新闻");
        assert_eq!(
            mapped.channels[0].id, "a2",
            "映射为原分组名不能误并入已有组"
        );
    }

    #[test]
    fn diff_reports_channel_target_move_as_update() {
        let mut config = config_with_source();
        config.groups.push(Group {
            id: "g-sports".into(),
            name: "体育".into(),
            origin: "manual".into(),
            ..Group::default()
        });
        let base = source();
        let entries = urls(&[
            ("c1", "新闻", "http://up/c1.m3u8"),
            ("c2", "新闻", "http://up/c2.m3u8"),
        ]);
        run(&mut config, &base, &entries);
        let mut moved = base.clone();
        set_channel_target(&mut moved, &entries[1], "新闻", "existing", "g-sports");
        let changed = plan(&config, &moved, &entries);
        let diff = diff(&config, &moved, &changed);
        assert_eq!(diff.update, 1, "频道目标变化应计入更新");
        assert_eq!((diff.add, diff.remove, diff.groups_add), (0, 0, 0));
    }

    #[test]
    fn diff_skips_target_group_created_only_for_fixed_channel() {
        let mut config = config_with_source();
        let base = source();
        let entries = urls(&[
            ("c1", "新闻", "http://up/c1.m3u8"),
            ("c2", "新闻", "http://up/c2.m3u8"),
        ]);
        run(&mut config, &base, &entries);
        config.groups[0].channels[0].sync_follow = false;
        let mut moved = base.clone();
        set_channel_target(&mut moved, &entries[0], "新闻", "new", "新组");
        let changed = plan(&config, &moved, &entries);
        let diff = diff(&config, &moved, &changed);
        assert_eq!(diff.groups_add, 0, "只含固定频道的目标组不创建");
        assert_eq!(diff.update, 0, "固定频道不移动");
        let stats = run(&mut config, &moved, &entries);
        assert_eq!((stats.groups_created, stats.groups_removed), (0, 0));
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].name, "新闻");
    }

    #[test]
    fn replacement_group_key_recognizes_channel_existing_target() {
        let mut source = source();
        let entries = urls(&[("c1", "新闻", "http://up/c1.m3u8")]);
        set_channel_target(&mut source, &entries[0], "新闻", "existing", "g-manual");
        let group = Group {
            id: "g-manual".into(),
            name: "体育".into(),
            origin: "manual".into(),
            ..Group::default()
        };
        let channel = Channel {
            source_id: "s1".into(),
            source_key: "id:c1".into(),
            ..Channel::default()
        };
        assert_eq!(
            replacement_group_key(&config_with_source(), &group, &source, &channel).as_deref(),
            Some("gid:g-manual")
        );
    }

    fn global_rule(
        id: &str,
        target: &str,
        include: &[&str],
    ) -> crate::config::model::GroupMatchRule {
        crate::config::model::GroupMatchRule {
            id: id.into(),
            enabled: true,
            source_scope: "all".into(),
            sources: Vec::new(),
            target_group: target.into(),
            include: include.iter().map(|item| item.to_string()).collect(),
            exclude: Vec::new(),
            ..Default::default()
        }
    }

    fn config_with_health_group() -> Config {
        let mut config = config_with_source();
        config.groups.push(Group {
            id: "health".into(),
            name: "卫生频道".into(),
            origin: "manual".into(),
            ..Group::default()
        });
        config
    }

    #[test]
    fn global_match_moves_channel_to_manual_group() {
        let mut config = config_with_health_group();
        config
            .playlist
            .group_matches
            .push(global_rule("gm-1", "health", &["卫生"]));
        let source = source();
        let entries = urls(&[
            ("某卫生频道", "卫视频道", "http://up/h.m3u8"),
            ("北京卫视", "卫视频道", "http://up/b.m3u8"),
        ]);
        let plan = plan(&config, &source, &entries);
        let hit = plan
            .channels
            .iter()
            .find(|item| item.name == "某卫生频道")
            .unwrap();
        assert_eq!(hit.target, "mgid:health");
        assert_eq!(hit.match_rule, "gm-1");
        let group = plan
            .groups
            .iter()
            .find(|item| item.target == "mgid:health")
            .unwrap();
        assert_eq!(group.name, "卫生频道");

        run(&mut config, &source, &entries);
        let health = config.group("health").unwrap();
        assert_eq!(health.name, "卫生频道");
        assert_eq!(health.channels.len(), 1);
        assert_eq!(health.channels[0].name, "某卫生频道");
        assert_eq!(
            health.channels[0]
                .extra
                .get("match_rule")
                .and_then(Value::as_str),
            Some("gm-1")
        );
        assert!(config.groups.iter().any(|group| group.name == "卫视频道"));
    }

    #[test]
    fn global_match_rule_lists_upstream_groups() {
        let mut config = config_with_health_group();
        let mut rule = global_rule("gm-1", "health", &["卫生"]);
        rule.groups = vec!["卫生分组".into()];
        config.playlist.group_matches.push(rule);
        let source = source();
        let entries = urls(&[
            ("卫生甲", "卫生分组", "http://up/a.m3u8"),
            ("卫生乙", "其他分组", "http://up/b.m3u8"),
        ]);
        let plan = plan(&config, &source, &entries);
        let matched = plan
            .channels
            .iter()
            .find(|item| item.name == "卫生甲")
            .unwrap();
        assert_eq!(matched.match_rule, "gm-1");
        assert_eq!(matched.target, "mgid:health");
        let other = plan
            .channels
            .iter()
            .find(|item| item.name == "卫生乙")
            .unwrap();
        assert_eq!(other.match_rule, "");
        assert_ne!(other.target, "mgid:health");
    }

    #[test]
    fn plan_hash_changes_when_rule_group_scope_changes() {
        let mut config = config_with_health_group();
        let mut rule = global_rule("gm-1", "health", &["卫生"]);
        rule.groups = vec!["卫生分组".into()];
        config.playlist.group_matches.push(rule);
        let source = source();
        let before = crate::quality::identity::plan_hash(&config, &source);
        config.playlist.group_matches[0].groups = vec!["其他分组".into()];
        assert_ne!(
            crate::quality::identity::plan_hash(&config, &source),
            before
        );
    }

    #[test]
    fn global_match_priority_and_scope() {
        let mut config = config_with_health_group();
        let mut first = global_rule("gm-1", "health", &["卫生"]);
        first.exclude.push("*回放*".into());
        config.playlist.group_matches.push(first);
        config
            .playlist
            .group_matches
            .push(global_rule("gm-2", "health", &["卫生"]));
        let mut other = global_rule("gm-3", "health", &["北京"]);
        other.source_scope = "selected".into();
        other.sources.push("other".into());
        config.playlist.group_matches.push(other);
        let source = source();
        let entries = urls(&[
            ("卫生回放", "卫视频道", "http://up/r.m3u8"),
            ("北京卫视", "卫视频道", "http://up/b.m3u8"),
        ]);
        let plan = plan(&config, &source, &entries);
        let replay = plan
            .channels
            .iter()
            .find(|item| item.name == "卫生回放")
            .unwrap();
        assert_eq!(replay.match_rule, "gm-2", "第一条排除后命中下一条");
        let beijing = plan
            .channels
            .iter()
            .find(|item| item.name == "北京卫视")
            .unwrap();
        assert_eq!(beijing.match_rule, "", "源范围不匹配时规则不生效");
    }

    #[test]
    fn global_match_skips_missing_or_sync_target() {
        let mut config = config_with_health_group();
        config
            .playlist
            .group_matches
            .push(global_rule("gm-1", "missing", &["卫生"]));
        config
            .playlist
            .group_matches
            .push(global_rule("gm-2", "health", &["卫生"]));
        let source = source();
        let entries = urls(&[("某卫生频道", "卫视频道", "http://up/h.m3u8")]);
        let plan = plan(&config, &source, &entries);
        let hit = plan
            .channels
            .iter()
            .find(|item| item.name == "某卫生频道")
            .unwrap();
        assert_eq!(hit.match_rule, "gm-2");
    }

    #[test]
    fn channel_target_wins_over_global_match() {
        let mut config = config_with_health_group();
        config
            .playlist
            .group_matches
            .push(global_rule("gm-1", "health", &["卫生"]));
        let mut source = source();
        let entries = urls(&[("某卫生频道", "卫视频道", "http://up/h.m3u8")]);
        set_channel_target(&mut source, &entries[0], "卫视频道", "new", "专题");
        let plan = plan(&config, &source, &entries);
        let item = plan
            .channels
            .iter()
            .find(|item| item.name == "某卫生频道")
            .unwrap();
        assert!(item.target.starts_with("new:"));
        assert_eq!(item.match_rule, "");
    }

    #[test]
    fn global_match_bypasses_group_drop_but_not_source_filter() {
        let mut config = config_with_health_group();
        config
            .playlist
            .group_matches
            .push(global_rule("gm-1", "health", &["卫生"]));
        let mut source = source();
        source.unlisted_groups = "drop".into();
        source.exclude = vec!["*回放*".into()];
        let entries = urls(&[
            ("某卫生频道", "卫视频道", "http://up/h.m3u8"),
            ("某卫生回放", "卫视频道", "http://up/r.m3u8"),
        ]);
        let plan = plan(&config, &source, &entries);
        assert!(plan
            .channels
            .iter()
            .any(|item| item.name == "某卫生频道" && item.target == "mgid:health"));
        assert!(!plan.channels.iter().any(|item| item.name == "某卫生回放"));
    }

    #[test]
    fn global_match_group_filter_uses_original_group() {
        let mut config = config_with_health_group();
        config
            .playlist
            .group_matches
            .push(global_rule("gm-1", "health", &["卫生"]));
        let mut source = source();
        source.exclude = vec!["group:卫生频道".into()];
        let entries = urls(&[("某卫生频道", "卫视频道", "http://up/h.m3u8")]);
        let plan = plan(&config, &source, &entries);
        assert!(plan.channels.iter().any(|item| item.name == "某卫生频道"));
    }

    #[test]
    fn fixed_channel_skips_global_rule_in_preview() {
        let mut config = config_with_health_group();
        config
            .playlist
            .group_matches
            .push(global_rule("gm-1", "health", &["卫生"]));
        let source = source();
        let entries = urls(&[("某卫生频道", "卫视频道", "http://up/h.m3u8")]);
        let mut ps = preview_source(&config, &source);
        let key = crate::naming::RefParts::from_entry(&entries[0], "卫视频道").key;
        ps.fixed_keys.insert(key);
        let detailed = subs::select_detailed(&entries, &ps, &[]);
        let row = &detailed.rows[0];
        assert!(row.global_match.is_none());
        assert!(row.fixed_rule_match.is_some());
        assert_eq!(row.group.as_deref(), Some("卫视频道"));
    }

    #[test]
    fn plan_hash_changes_when_rule_target_access_changes() {
        let mut config = config_with_health_group();
        config
            .playlist
            .group_matches
            .push(global_rule("gm-1", "health", &["卫生"]));
        let source = source();
        let before = crate::quality::identity::plan_hash(&config, &source);
        config
            .groups
            .iter_mut()
            .find(|group| group.id == "health")
            .unwrap()
            .access = "archived".into();
        assert_ne!(
            crate::quality::identity::plan_hash(&config, &source),
            before
        );
    }

    #[test]
    fn global_rule_new_candidate_rejects_duplicate_url() {
        let mut config = config_with_health_group();
        config
            .playlist
            .group_matches
            .push(global_rule("gm-1", "health", &["卫生"]));
        let source = source();
        let entries = urls(&[("某卫生频道", "卫视频道", "http://up/h.m3u8")]);
        let plan = plan(&config, &source, &entries);
        let channel = &plan.channels[0];
        let group = plan
            .groups
            .iter()
            .find(|item| item.target == "mgid:health")
            .unwrap();
        // 先放入一条其他源的同地址可见频道。
        config.groups[0].channels.push(Channel {
            id: "other".into(),
            url: "http://up/h.m3u8".into(),
            source_id: "s2".into(),
            ..Channel::default()
        });
        let applied = apply_new_candidate(&mut config, &source, channel, group).unwrap();
        assert!(!applied.applied);
        assert_eq!(applied.reason, "url_duplicate");
    }

    #[test]
    fn plan_hash_changes_with_applicable_global_rule() {
        let config = config_with_health_group();
        let source = source();
        let base = crate::quality::identity::plan_hash(&config, &source);
        let mut changed = config.clone();
        changed
            .playlist
            .group_matches
            .push(global_rule("gm-1", "health", &["卫生"]));
        assert_ne!(crate::quality::identity::plan_hash(&changed, &source), base);
    }
}

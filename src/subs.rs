//! 订阅源预检：`/api/panel/subs/{groups,preview}` 的纯逻辑。
//!
//! 证据：S-GAP-07、F-020。分组模式、全局排除、白/黑名单的先后顺序见 `trace`。

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::config::model::{ChannelGroupTarget, ChannelOverride, GroupMatchRule, NameRule};
use crate::m3u::Entry;
use crate::naming::{Action, MatchedOverride, RefParts, Resolver, RuleScope};

/// 预检请求里的源参数。
#[derive(Debug, Clone, Default)]
pub struct PreviewSource {
    /// 源分组名 → 目标分组名；空值表示保留原名。
    pub group_map: BTreeMap<String, String>,
    /// `keep`（默认）、`map` 或 `merge`。
    pub group_mode: String,
    /// `merge` 模式的目标分组名；空值表示保留原名。
    pub merge_group: String,
    /// 上游分组名 → 已有分组 id。显式目标，不参与「映射外丢弃」。
    pub merge_into: BTreeMap<String, String>,
    /// 上游分组名 → 新组名。显式目标，不参与「映射外丢弃」。
    pub merge_new: BTreeMap<String, String>,
    /// 未出现在 `group_map` 的分组：`drop` 或 `keep`。空值按 `drop` 处理。
    pub unlisted_groups: String,
    /// 频道名白名单；支持 `group:` / `id:` / `url:` 前缀与 `*`、`?` 通配符。
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    /// 上游原分组名 → 组内白名单。
    pub group_include: BTreeMap<String, Vec<String>>,
    /// 源级名称规则。
    pub name_rules: Vec<NameRule>,
    /// 全局名称规则。服务端填充，客户端不能覆盖。
    pub global_name_rules: Vec<NameRule>,
    /// 频道级名称与输出动作。
    pub channel_overrides: BTreeMap<String, ChannelOverride>,
    /// 已有分组 id → 名称。服务端填充，用于解析 `existing` 频道目标。
    pub existing_groups: BTreeMap<String, String>,
    /// 手工分组 id → 名称。全局频道匹配只允许手工分组。
    pub manual_groups: BTreeMap<String, String>,
    /// 当前源信息。服务端填充，用于判断全局规则是否生效。
    pub source_id: String,
    pub source_mode: String,
    pub source_enabled: bool,
    /// 全局频道匹配规则。服务端填充，客户端不能覆盖。
    pub global_group_matches: Vec<GroupMatchRule>,
    /// 已固定（`sync_follow=false`）频道的规则键。服务端填充。
    pub fixed_keys: HashSet<String>,
}

impl PreviewSource {
    /// 只补默认值。`drop` 是有效配置，不做归一。
    pub fn normalize(&mut self) {
        if self.unlisted_groups.trim().is_empty() {
            self.unlisted_groups = "keep".to_string();
        }
    }
}

/// 命中的全局频道匹配规则。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalMatch {
    pub rule_id: String,
    /// 规则在全局规则列表中的下标，0 起。
    pub rule_index: usize,
    pub target_group: String,
    pub target_name: String,
}

/// 分组的最终目标类型。用于预检分组汇总。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    Keep,
    Map,
    Merge,
    MergeNew,
    MergeExisting,
    Drop,
}

impl TargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Map => "map",
            Self::Merge => "merge",
            Self::MergeNew => "merge_new",
            Self::MergeExisting => "merge_existing",
            Self::Drop => "drop",
        }
    }
}

/// 分组选择与改名规则。预检和订阅聚合共用。
pub struct GroupRules<'a> {
    pub group_map: &'a BTreeMap<String, String>,
    pub group_mode: &'a str,
    pub merge_group: &'a str,
    pub merge_into: &'a BTreeMap<String, String>,
    pub merge_new: &'a BTreeMap<String, String>,
    pub unlisted_groups: &'a str,
}

impl GroupRules<'_> {
    /// 返回目标分组名；`None` 表示丢弃该分组。
    pub fn target(&self, original: &str) -> Option<String> {
        let mode = match self.group_mode.trim() {
            "map" => "map",
            "merge" => "merge",
            _ => "keep",
        };
        let merge = self.merge_group.trim();
        // 显式目标不参与「映射外丢弃」。`merge_into` 优先，
        // 它的目标组名要到同步阶段才解析，这里保留常规名称。
        let merge_into = self
            .merge_into
            .get(original)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty());
        let merge_new = self
            .merge_new
            .get(original)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty());
        let explicit = merge_into.is_some() || merge_new.is_some();
        if merge_into.is_none() {
            if let Some(name) = merge_new {
                return Some(name.to_string());
            }
        }
        let Some(mapped) = self.group_map.get(original).map(|value| value.trim()) else {
            if !explicit && self.unlisted_groups.trim() != "keep" {
                return None;
            }
            return Some(if mode == "merge" && !merge.is_empty() {
                merge.to_string()
            } else {
                original.to_string()
            });
        };

        Some(match mode {
            "merge" if !merge.is_empty() => merge.to_string(),
            "map" if !mapped.is_empty() => mapped.to_string(),
            _ => original.to_string(),
        })
    }

    /// 分组汇总的展示目标。与 [`Self::target`] 的区别：
    ///
    /// `merge_into` 返回目标 gid（kind = `merge_existing`）。`target` 仍按
    /// 预览过滤语义返回常规名称，避免把 gid 写进 `out_groups` 与 `group:` 过滤。
    pub fn display_target(&self, original: &str) -> (Option<String>, TargetKind) {
        if let Some(id) = self
            .merge_into
            .get(original)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            return (Some(id.to_string()), TargetKind::MergeExisting);
        }
        if let Some(name) = self
            .merge_new
            .get(original)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            return (Some(name.to_string()), TargetKind::MergeNew);
        }
        let target = self.target(original);
        let Some(name) = target else {
            return (None, TargetKind::Drop);
        };
        let mode = match self.group_mode.trim() {
            "map" => "map",
            "merge" => "merge",
            _ => "keep",
        };
        let mapped = self
            .group_map
            .get(original)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty());
        let merge = self.merge_group.trim();
        let kind = if mode == "map" && mapped == Some(name.as_str()) {
            TargetKind::Map
        } else if mode == "merge" && !merge.is_empty() && name == merge {
            TargetKind::Merge
        } else {
            TargetKind::Keep
        };
        (Some(name), kind)
    }
}

/// 聚合源最近一次抓取状态。
///
/// 字段都有 `#[serde(default)]`，缺字段时按默认值解析。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceStatus {
    pub channels: usize,
    pub error: Option<String>,
    pub last_ok: u64,
    pub last_try: u64,
    /// `aggregate` 或 `sync`。
    pub mode: String,
    /// 该源当前物化分组数。
    pub groups: usize,
    /// 最近一次成功同步时间。
    pub last_sync: u64,
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    /// 因 `sync_follow=false` 保留的数量。
    pub skipped_removals: usize,
    /// 空清单拦截等待确认。
    pub needs_review: bool,
    /// 最近一次因空清单未应用。
    pub zero_blocked: bool,
    /// 移除比例，千分比。
    pub shrink_permille: u64,
    pub duration_ms: u64,
    /// 下次计划时间。0 表示不自动。
    pub next_sync: u64,
    /// 门控阶段：fetching/parsing/gating/applying/done/paused/cancelled。
    pub gate_phase: String,
    pub gate_tested: usize,
    pub gate_admitted: usize,
    pub gate_rejected: usize,
    pub gate_removed: usize,
    pub gate_paused: bool,
    /// 门控暂停原因：`guard`、`budget`、`probe_error`。
    pub gate_pause_reason: String,
    pub gate_truncated: bool,
    pub gate_cursor: String,
    pub gate_remaining: usize,
    pub gate_last_at: u64,
    /// 正在同步。不落盘。
    #[serde(skip)]
    pub syncing: bool,
    /// 已排入手动同步队列，等待同步锁。不落盘。
    #[serde(skip)]
    pub queued: bool,
}

/// `ttl_secs = 0` 时目标按 1 小时展示与缓存。
pub fn effective_ttl_secs(ttl_secs: u64) -> u64 {
    if ttl_secs == 0 {
        3600
    } else {
        ttl_secs
    }
}

/// 分组与条目数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Count {
    pub name: String,
    pub count: usize,
}

/// 各阶段剩余条目数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trace {
    pub total: usize,
    pub after_group: usize,
    pub after_global_exclude: usize,
    pub after_include: usize,
    pub after_exclude: usize,
    pub after_group_include: usize,
}

/// 抽样条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    pub name: String,
    pub group: String,
    pub tvg_id: String,
}

/// 预检结果的名称变化样例。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameSample {
    pub name: String,
    pub final_name: String,
    /// 命中的规则下标，0 起。
    pub rule: Option<usize>,
    /// 命中的匹配值下标，0 起。
    pub value_index: Option<usize>,
    /// `source` 或 `global`。
    pub rule_scope: Option<String>,
    pub group: String,
    pub tvg_id: String,
    pub from_override: bool,
}

/// 预检的逐频道行。字段为已归一的展示值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewRow {
    pub key: String,
    pub raw_name: String,
    /// 源级规则后的名称，不含频道级覆盖。
    pub base_name: String,
    pub final_name: String,
    pub group: String,
    pub original_group: String,
    pub tvg_id: String,
    /// 上游频道地址。面板用于查看与拷贝。
    pub url: String,
    pub url_hash: String,
    /// 地址键哈希。忽略 `$描述` 后缀。
    pub address_hash: String,
    pub base_state: String,
    pub state: String,
    pub action: String,
    pub rule: Option<usize>,
    /// 命中的匹配值下标，0 起。
    pub value_index: Option<usize>,
    /// `source` 或 `global`。
    pub rule_scope: Option<String>,
    pub name_from_channel: bool,
    pub empty_name: bool,
    pub fixed: bool,
    pub current_name: Option<String>,
    /// 生效的频道单独目标。跟随分组目标时为 `None`。
    pub channel_target: Option<PreviewChannelTarget>,
    /// 命中的覆盖键。回退匹配时与行键不同。
    pub override_key: Option<String>,
    /// 命中的全局频道匹配规则。未命中或未启用时为 `None`。
    pub global_match: Option<GlobalMatch>,
    /// 固定频道命中规则。只用于全局预览的固定计数，不参与最终目标。
    pub fixed_rule_match: Option<GlobalMatch>,
}

/// 预检行上的频道单独目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewChannelTarget {
    /// `map` / `existing` / `new`。
    pub mode: String,
    /// 目标组名或已有分组 id。
    pub value: String,
}

/// 按目标分组的频道数汇总。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelTargetCount {
    pub name: String,
    pub mode: String,
    /// `map` 目标沿用分组默认身份。
    pub inherit: bool,
    pub count: usize,
}

/// 预检的分组汇总。计数来自全量 `DetailedSelection.rows`，不受行截断影响。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSummary {
    pub original: String,
    /// 展示目标；`merge_existing` 时是目标 gid，由前端解析成组名。
    pub target: Option<String>,
    pub target_kind: TargetKind,
    pub total: usize,
    pub members: usize,
    pub visible: usize,
    pub output_excluded: usize,
    pub kept_rescued: usize,
    pub group_dropped: usize,
    pub global_excluded: usize,
    pub not_in_include: usize,
    pub source_excluded: usize,
    pub group_not_in_include: usize,
    /// 通过源级与组白名单、进入频道动作前的数量。
    pub after_group_include: usize,
    /// 未进入管理集的总数（`!member`）。
    pub filtered: usize,
    pub ambiguous: usize,
    /// 生效的频道单独目标数。
    pub channel_targets: usize,
    /// 按目标显示名聚合的频道单独目标数。
    pub channel_target_groups: Vec<ChannelTargetCount>,
    /// 命中全局匹配规则的频道数。
    pub global_matches: usize,
    /// 按目标分组聚合的全局匹配数。
    pub global_match_groups: Vec<GlobalMatchCount>,
}

/// 按规则目标聚合的全局匹配数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalMatchCount {
    pub rule_id: String,
    pub rule_index: usize,
    pub target_group: String,
    pub target_name: String,
    pub count: usize,
}

/// 单条名称规则的命中样例。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleSample {
    pub raw_name: String,
    pub final_name: String,
    pub group: String,
    pub from_override: bool,
    /// 命中的匹配值下标，0 起。
    pub value_index: usize,
}

/// 单条名称规则中单个匹配值的命中统计。只统计可见行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleValueStat {
    pub index: usize,
    pub hits: usize,
    /// 最终名称与原名不同，且未被频道级改名覆盖。
    pub changed: usize,
    /// 规则结果为空，已回退原名。
    pub empty: usize,
}

/// 单条名称规则的命中统计。只统计可见行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleStat {
    pub index: usize,
    pub hits: usize,
    /// 最终名称与原名不同，且未被频道级改名覆盖。
    pub changed: usize,
    /// 规则结果为空，已回退原名。
    pub empty: usize,
    /// 与规则配置的匹配值按下标对齐。
    pub value_stats: Vec<RuleValueStat>,
    pub samples: Vec<RuleSample>,
}

/// 预检结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewResult {
    /// 管理集成员数。
    pub kept: usize,
    pub members: usize,
    pub visible: usize,
    pub sample: Vec<Sample>,
    pub trace: Trace,
    pub dropped_groups: Vec<String>,
    pub out_groups: Vec<Count>,
    pub channel_kept: usize,
    pub output_excluded: usize,
    pub ambiguous: usize,
    pub orphan: usize,
    pub rows: Vec<PreviewRow>,
    pub name_sample: Vec<NameSample>,
    pub name_changed: usize,
    /// 源级规则实际改名数。
    pub rule_name_changed: usize,
    /// 全局规则实际改名数。
    pub global_rule_name_changed: usize,
    /// 频道级覆盖实际改名数。
    pub channel_name_changed: usize,
    pub empty_name: usize,
    pub rule_hits: Vec<usize>,
    pub rule_stats: Vec<RuleStat>,
    pub global_rule_hits: Vec<usize>,
    pub global_rule_stats: Vec<RuleStat>,
    pub groups: Vec<GroupSummary>,
    pub channel_total: usize,
    /// 全源是否超过行上限（旧字段语义）。
    pub truncated: bool,
    /// 当前 scope 的原始行数。
    pub scope_total: usize,
    /// 当前 scope 是否超过行上限。
    pub scope_truncated: bool,
}

/// 按分组统计条目；分组名空时记为 `(无分组)`。
pub fn group_counts(entries: &[Entry]) -> Vec<Count> {
    let mut map: BTreeMap<String, usize> = BTreeMap::new();
    for entry in entries {
        *map.entry(group_of(entry)).or_insert(0) += 1;
    }
    map.into_iter()
        .map(|(name, count)| Count { name, count })
        .collect()
}

/// 预检：分组选择/改名 → 全局排除 → 源白名单 → 源黑名单。
pub fn preview(
    entries: &[Entry],
    source: &PreviewSource,
    global_exclude: &[String],
    sample_limit: usize,
) -> PreviewResult {
    preview_with_rows(entries, source, global_exclude, sample_limit, 0)
}

/// 预检并生成逐频道行。`row_limit=0` 时不生成行；上限见 [`PREVIEW_ROW_LIMIT`]。
pub fn preview_with_rows(
    entries: &[Entry],
    source: &PreviewSource,
    global_exclude: &[String],
    sample_limit: usize,
    row_limit: usize,
) -> PreviewResult {
    preview_with_scope(
        entries,
        source,
        global_exclude,
        sample_limit,
        row_limit,
        None,
    )
}

fn empty_rule_stat(index: usize, rule: &NameRule) -> RuleStat {
    RuleStat {
        index,
        hits: 0,
        changed: 0,
        empty: 0,
        value_stats: (0..rule.values.len())
            .map(|value_index| RuleValueStat {
                index: value_index,
                hits: 0,
                changed: 0,
                empty: 0,
            })
            .collect(),
        samples: Vec::new(),
    }
}

/// 预检并生成逐频道行。
///
/// `original_group` 只过滤输出的 [`PreviewRow`]。分组汇总、规则统计与
/// 顶层计数仍按全源计算。这样组内行截断时，左侧分组列表仍完整。
pub fn preview_with_scope(
    entries: &[Entry],
    source: &PreviewSource,
    global_exclude: &[String],
    sample_limit: usize,
    row_limit: usize,
    original_group: Option<&str>,
) -> PreviewResult {
    let detailed = select_detailed(entries, source, global_exclude);
    let rules = GroupRules {
        group_map: &source.group_map,
        group_mode: &source.group_mode,
        merge_group: &source.merge_group,
        merge_into: &source.merge_into,
        merge_new: &source.merge_new,
        unlisted_groups: &source.unlisted_groups,
    };
    let resolver = Resolver::from_parts(
        &source.name_rules,
        &source.global_name_rules,
        &source.channel_overrides,
    );
    let matched_keys: HashSet<&str> = detailed
        .rows
        .iter()
        .filter_map(|row| row.matched_key.as_deref())
        .collect();
    let ambiguous_keys: HashSet<&str> =
        detailed.ambiguous_keys.iter().map(String::as_str).collect();
    let encountered: HashSet<&str> = matched_keys.union(&ambiguous_keys).copied().collect();
    let orphan = source
        .channel_overrides
        .len()
        .saturating_sub(encountered.len());

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for item in &detailed.kept {
        if item.output_hidden {
            continue;
        }
        *counts.entry(item.group.clone()).or_insert(0) += 1;
    }
    let out_groups = counts
        .into_iter()
        .map(|(name, count)| Count { name, count })
        .collect();

    let sample = detailed
        .kept
        .iter()
        .filter(|item| !item.output_hidden)
        .take(sample_limit)
        .map(|item| Sample {
            name: item.entry.name.clone(),
            group: item.group.clone(),
            tvg_id: item.entry.tvg_id.clone().unwrap_or_default(),
        })
        .collect();

    let mut rows = Vec::new();
    let mut name_sample = Vec::new();
    let mut rule_name_changed = 0usize;
    let mut global_rule_name_changed = 0usize;
    let mut channel_name_changed = 0usize;
    let mut empty_name = 0usize;
    let mut rule_hits = vec![0usize; source.name_rules.len()];
    let mut rule_stats: Vec<RuleStat> = source
        .name_rules
        .iter()
        .enumerate()
        .map(|(index, rule)| empty_rule_stat(index, rule))
        .collect();
    let mut global_rule_hits = vec![0usize; source.global_name_rules.len()];
    let mut global_rule_stats: Vec<RuleStat> = source
        .global_name_rules
        .iter()
        .enumerate()
        .map(|(index, rule)| empty_rule_stat(index, rule))
        .collect();
    let mut groups: BTreeMap<String, GroupSummary> = BTreeMap::new();
    let mut scope_total = 0usize;

    for row in &detailed.rows {
        let raw_name = crate::naming::upstream_name(row.entry);
        let parts = RefParts::from_entry(row.entry, &row.original);
        let resolution = resolver.resolve_parts(&parts, &raw_name);
        let base_name = {
            let base = resolver.resolve_name(&raw_name);
            if base.name.trim().is_empty() {
                raw_name.clone()
            } else {
                base.name
            }
        };
        let final_name = if resolution.name.trim().is_empty() {
            raw_name.clone()
        } else {
            resolution.name.clone()
        };
        let group = row.group.clone().unwrap_or_else(|| row.original.clone());
        let visible = row.member && !row.output_hidden;
        let in_scope = match original_group {
            Some(want) => want == row.original,
            None => true,
        };
        if in_scope {
            scope_total += 1;
        }

        if visible {
            if final_name != raw_name {
                match resolution.rule {
                    Some(rule) if rule.scope == RuleScope::Source => rule_name_changed += 1,
                    Some(rule) if rule.scope == RuleScope::Global => global_rule_name_changed += 1,
                    Some(_) => {}
                    None if resolution.from_override => channel_name_changed += 1,
                    None => {}
                }
                if name_sample.len() < sample_limit {
                    name_sample.push(NameSample {
                        name: raw_name.clone(),
                        final_name: final_name.clone(),
                        rule: resolution.rule.map(|rule| rule.index),
                        value_index: resolution.rule.map(|rule| rule.value_index),
                        rule_scope: resolution.rule.map(|rule| rule.scope.as_str().to_string()),
                        group: group.clone(),
                        tvg_id: row.entry.tvg_id.clone().unwrap_or_default(),
                        from_override: resolution.from_override,
                    });
                }
            }
            if resolution.empty {
                empty_name += 1;
            }
            if let Some(rule) = resolution.rule {
                let (hits, stats) = match rule.scope {
                    RuleScope::Source => (&mut rule_hits, &mut rule_stats),
                    RuleScope::Global => (&mut global_rule_hits, &mut global_rule_stats),
                };
                if let Some(hit) = hits.get_mut(rule.index) {
                    *hit += 1;
                }
                if let Some(stat) = stats.get_mut(rule.index) {
                    let changed = final_name != raw_name && !resolution.from_override;
                    stat.hits += 1;
                    if resolution.empty {
                        stat.empty += 1;
                    }
                    if changed {
                        stat.changed += 1;
                    }
                    if let Some(value_stat) = stat.value_stats.get_mut(rule.value_index) {
                        value_stat.hits += 1;
                        if resolution.empty {
                            value_stat.empty += 1;
                        }
                        if changed {
                            value_stat.changed += 1;
                        }
                    }
                    if stat.samples.len() < 3 {
                        stat.samples.push(RuleSample {
                            raw_name: raw_name.clone(),
                            final_name: final_name.clone(),
                            group: group.clone(),
                            from_override: resolution.from_override,
                            value_index: rule.value_index,
                        });
                    }
                }
            }
        }

        let summary = groups.entry(row.original.clone()).or_insert_with(|| {
            let (target, target_kind) = rules.display_target(&row.original);
            GroupSummary {
                original: row.original.clone(),
                target,
                target_kind,
                total: 0,
                members: 0,
                visible: 0,
                output_excluded: 0,
                kept_rescued: 0,
                group_dropped: 0,
                global_excluded: 0,
                not_in_include: 0,
                source_excluded: 0,
                group_not_in_include: 0,
                after_group_include: 0,
                filtered: 0,
                ambiguous: 0,
                channel_targets: 0,
                channel_target_groups: Vec::new(),
                global_matches: 0,
                global_match_groups: Vec::new(),
            }
        });
        summary.total += 1;
        if row.member {
            summary.members += 1;
        } else {
            summary.filtered += 1;
        }
        if row.base_state == BaseState::Kept {
            summary.after_group_include += 1;
        }
        if visible {
            summary.visible += 1;
        }
        if row.output_hidden {
            summary.output_excluded += 1;
        }
        if row.member
            && row.action == Action::Keep
            && matches!(
                row.base_state,
                BaseState::NotInInclude | BaseState::SourceExcluded | BaseState::GroupNotInInclude
            )
        {
            summary.kept_rescued += 1;
        }
        match row.base_state {
            BaseState::GroupDropped => summary.group_dropped += 1,
            BaseState::GlobalExcluded => summary.global_excluded += 1,
            BaseState::NotInInclude => summary.not_in_include += 1,
            BaseState::SourceExcluded => summary.source_excluded += 1,
            BaseState::GroupNotInInclude => summary.group_not_in_include += 1,
            BaseState::Kept => {}
        }
        if row.ambiguous {
            summary.ambiguous += 1;
        }
        if let Some(target) = &row.channel_target {
            summary.channel_targets += 1;
            if let Some(count) = summary.channel_target_groups.iter_mut().find(|count| {
                count.name == target.display
                    && count.mode == target.mode
                    && count.inherit == target.inherit_group_target
            }) {
                count.count += 1;
            } else {
                summary.channel_target_groups.push(ChannelTargetCount {
                    name: target.display.clone(),
                    mode: target.mode.clone(),
                    inherit: target.inherit_group_target,
                    count: 1,
                });
            }
        }
        if let Some(hit) = &row.global_match {
            summary.global_matches += 1;
            if let Some(count) = summary.global_match_groups.iter_mut().find(|count| {
                count.rule_id == hit.rule_id && count.target_group == hit.target_group
            }) {
                count.count += 1;
            } else {
                summary.global_match_groups.push(GlobalMatchCount {
                    rule_id: hit.rule_id.clone(),
                    rule_index: hit.rule_index,
                    target_group: hit.target_group.clone(),
                    target_name: hit.target_name.clone(),
                    count: 1,
                });
            }
        }

        if in_scope && row_limit > 0 && rows.len() < row_limit {
            rows.push(PreviewRow {
                key: if row.rule_key.is_empty() {
                    parts.key
                } else {
                    row.rule_key.clone()
                },
                raw_name,
                base_name,
                final_name,
                group,
                original_group: row.original.clone(),
                tvg_id: row.entry.tvg_id.clone().unwrap_or_default(),
                url: row.entry.url.clone(),
                url_hash: crate::naming::url_hash(&row.entry.url),
                address_hash: crate::naming::address_hash(&row.entry.url),
                base_state: row.base_state.as_str().to_string(),
                state: row.state().to_string(),
                action: row.action.as_str().to_string(),
                rule: resolution.rule.map(|rule| rule.index),
                value_index: resolution.rule.map(|rule| rule.value_index),
                rule_scope: resolution.rule.map(|rule| rule.scope.as_str().to_string()),
                name_from_channel: resolution.from_override,
                empty_name: resolution.empty,
                fixed: false,
                current_name: None,
                channel_target: row
                    .channel_target
                    .as_ref()
                    .map(|target| PreviewChannelTarget {
                        mode: target.mode.clone(),
                        value: target.value.clone(),
                    }),
                override_key: row.matched_key.clone(),
                global_match: row.global_match.clone(),
                fixed_rule_match: row.fixed_rule_match.clone(),
            });
        }
    }

    let members = detailed.kept.len();
    PreviewResult {
        kept: members,
        members,
        visible: detailed.visible,
        sample,
        trace: detailed.trace,
        dropped_groups: detailed.dropped_groups,
        out_groups,
        channel_kept: detailed.channel_kept,
        output_excluded: detailed.output_excluded,
        ambiguous: detailed.ambiguous,
        orphan,
        rows,
        name_sample,
        name_changed: rule_name_changed + global_rule_name_changed + channel_name_changed,
        rule_name_changed,
        global_rule_name_changed,
        channel_name_changed,
        empty_name,
        rule_hits,
        rule_stats,
        global_rule_hits,
        global_rule_stats,
        groups: groups.into_values().collect(),
        channel_total: detailed.rows.len(),
        truncated: row_limit > 0 && detailed.rows.len() > row_limit,
        scope_total,
        scope_truncated: row_limit > 0 && scope_total > row_limit,
    }
}

/// 预检行上限。超过时 UI 提示用分组或文本过滤缩小范围。
pub const PREVIEW_ROW_LIMIT: usize = 5000;

/// 选择层的基础判定。频道动作叠加在它之上。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseState {
    GroupDropped,
    GlobalExcluded,
    NotInInclude,
    SourceExcluded,
    GroupNotInInclude,
    Kept,
}

impl BaseState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GroupDropped => "group_dropped",
            Self::GlobalExcluded => "global_excluded",
            Self::NotInInclude => "not_in_include",
            Self::SourceExcluded => "source_excluded",
            Self::GroupNotInInclude => "group_not_in_include",
            Self::Kept => "kept",
        }
    }

    pub fn is_filtered(self) -> bool {
        matches!(self, Self::GroupDropped | Self::GlobalExcluded)
    }
}

/// 选择层逐条目结果。
#[derive(Debug, Clone)]
pub struct Row<'a> {
    pub entry: &'a Entry,
    pub original: String,
    /// 有效目标分组显示名。分组被丢弃时为空。
    pub group: Option<String>,
    pub base_state: BaseState,
    pub action: Action,
    pub rule_key: String,
    pub member: bool,
    pub output_hidden: bool,
    pub matched_override: bool,
    pub matched_key: Option<String>,
    pub ambiguous: bool,
    /// 生效的频道单独目标。
    pub channel_target: Option<ResolvedChannelTarget>,
    /// 命中的全局频道匹配规则。
    pub global_match: Option<GlobalMatch>,
    /// 固定频道命中的规则。不改变目标，只用于预览说明。
    pub fixed_rule_match: Option<GlobalMatch>,
}

/// 生效的频道单独目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedChannelTarget {
    /// `map` / `existing` / `new`。
    pub mode: String,
    pub value: String,
    /// 解析后的目标显示名，不含源前缀。
    pub display: String,
    /// `map` 目标名与分组默认目标相同，沿用分组目标身份。
    pub inherit_group_target: bool,
}

/// 判断一条规则是否对当前源生效。
fn rule_applies_to_source(rule: &GroupMatchRule, source: &PreviewSource) -> bool {
    if !rule.enabled || source.source_mode != "sync" || !source.source_enabled {
        return false;
    }
    match rule.source_scope.trim() {
        "all" => true,
        "selected" => rule
            .sources
            .iter()
            .any(|id| id.trim() == source.source_id.trim()),
        _ => false,
    }
}

/// 按顺序匹配全局频道匹配规则。只返回目标分组仍存在且为手工分组的首条规则。
pub(crate) fn match_global_rule(
    entry: &Entry,
    original: &str,
    parts: &RefParts,
    source: &PreviewSource,
) -> Option<GlobalMatch> {
    if source.global_group_matches.is_empty() {
        return None;
    }
    let item = FilterItem {
        name: &parts.name,
        original,
        group: original,
        tvg_id: parts.tvg_id.as_str(),
        url: &entry.url,
        key: &parts.key,
    };
    for (rule_index, rule) in source.global_group_matches.iter().enumerate() {
        if !rule_applies_to_source(rule, source) {
            continue;
        }
        let target_group = rule.target_group.trim();
        let Some(target_name) = source.manual_groups.get(target_group) else {
            continue;
        };
        if !rule.groups.is_empty()
            && !rule
                .groups
                .iter()
                .any(|group| group.trim() == original.trim())
        {
            continue;
        }
        if !matches_filter(&rule.include, &item) {
            continue;
        }
        if matches_filter(&rule.exclude, &item) {
            continue;
        }
        return Some(GlobalMatch {
            rule_id: rule.id.clone(),
            rule_index,
            target_group: target_group.to_string(),
            target_name: target_name.clone(),
        });
    }
    None
}

/// 解析频道单独目标。空值或未知方式返回 `None`。
///
/// `group_default` 是分组默认目标解析已有分组后的显示名（不含前缀）。
pub(crate) fn resolve_channel_target(
    target: &ChannelGroupTarget,
    existing_groups: &BTreeMap<String, String>,
    group_default: Option<&str>,
) -> Option<ResolvedChannelTarget> {
    let mode = target.mode.trim().to_lowercase();
    let value = target.value.trim().to_string();
    if value.is_empty() {
        return None;
    }
    match mode.as_str() {
        "map" => {
            let inherit = group_default.is_some_and(|default| default == value);
            Some(ResolvedChannelTarget {
                mode,
                value: value.clone(),
                display: value,
                inherit_group_target: inherit,
            })
        }
        "existing" => {
            let display = existing_groups
                .get(&value)
                .cloned()
                .unwrap_or_else(|| "（目标分组已删除）".to_string());
            Some(ResolvedChannelTarget {
                mode,
                value,
                display,
                inherit_group_target: false,
            })
        }
        "new" => Some(ResolvedChannelTarget {
            mode,
            value: value.clone(),
            display: value,
            inherit_group_target: false,
        }),
        _ => None,
    }
}

impl Row<'_> {
    /// 展示状态：`visible`、`excluded`、`kept` 或 `filtered`。
    pub fn state(&self) -> &'static str {
        if self.base_state.is_filtered() || !self.member {
            return "filtered";
        }
        if self.output_hidden {
            return "excluded";
        }
        if self.action == Action::Keep && self.base_state != BaseState::Kept {
            return "kept";
        }
        "visible"
    }
}

/// 详细选择结果。预检用它生成逐频道行。
#[derive(Debug, Clone)]
pub struct DetailedSelection<'a> {
    pub rows: Vec<Row<'a>>,
    pub kept: Vec<Selected<'a>>,
    pub trace: Trace,
    pub dropped_groups: Vec<String>,
    pub channel_kept: usize,
    pub output_excluded: usize,
    pub visible: usize,
    pub ambiguous: usize,
    /// 参与歧义查找的覆盖键。`orphan` 不再重复统计这些键。
    pub ambiguous_keys: Vec<String>,
}

/// 选择结果。预检与同步共用。
#[derive(Debug, Clone)]
pub struct Selection<'a> {
    pub kept: Vec<Selected<'a>>,
    pub trace: Trace,
    pub dropped_groups: Vec<String>,
    pub channel_kept: usize,
    pub output_excluded: usize,
    pub visible: usize,
    pub ambiguous: usize,
}

/// 四阶段过滤：分组选择/改名 → 全局排除 → 源白名单 → 源黑名单。
///
/// 预检与同步共用这一份规则，避免两边结论不同。频道动作在基础判定之上叠加：
/// `keep` 可救回被源 `include`/`exclude` 排除的条目；`exclude` 保留成员资格，
/// 只隐藏输出。`global_exclude` 与分组丢弃不可被频道动作越过。
pub fn select_entries<'a>(
    entries: &'a [Entry],
    source: &PreviewSource,
    global_exclude: &[String],
) -> Selection<'a> {
    let detailed = select_detailed(entries, source, global_exclude);
    Selection {
        kept: detailed.kept,
        trace: detailed.trace,
        dropped_groups: detailed.dropped_groups,
        channel_kept: detailed.channel_kept,
        output_excluded: detailed.output_excluded,
        visible: detailed.visible,
        ambiguous: detailed.ambiguous,
    }
}

/// 逐条目选择。行覆盖全部解析条目，包括被过滤的条目。
pub fn select_detailed<'a>(
    entries: &'a [Entry],
    source: &PreviewSource,
    global_exclude: &[String],
) -> DetailedSelection<'a> {
    let rules = GroupRules {
        group_map: &source.group_map,
        group_mode: &source.group_mode,
        merge_group: &source.merge_group,
        merge_into: &source.merge_into,
        merge_new: &source.merge_new,
        unlisted_groups: &source.unlisted_groups,
    };
    let resolver = Resolver::from_parts(
        &source.name_rules,
        &source.global_name_rules,
        &source.channel_overrides,
    );
    let rule_active = !source.name_rules.is_empty() || !source.channel_overrides.is_empty();

    let mut rows = Vec::with_capacity(entries.len());
    let mut kept = Vec::new();
    let mut dropped_groups: Vec<String> = Vec::new();
    let mut after_group = 0usize;
    let mut after_global_exclude = 0usize;
    let mut after_include = 0usize;
    let mut after_exclude = 0usize;
    let mut after_group_include = 0usize;
    let mut channel_kept = 0usize;
    let mut output_excluded = 0usize;
    let mut ambiguous = 0usize;
    let mut ambiguous_keys: HashSet<String> = HashSet::new();

    for entry in entries {
        let original = group_of(entry);
        let group_default = rules.target(&original);
        let group_default_display = group_default.as_deref().map(|raw| {
            let merge_id = source
                .merge_into
                .get(&original)
                .map(|value| value.trim())
                .filter(|value| !value.is_empty());
            match merge_id {
                Some(id) => source
                    .existing_groups
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| raw.to_string()),
                None => raw.to_string(),
            }
        });
        let parts = RefParts::from_entry(entry, &original);
        let matched = if rule_active {
            resolver.matched_parts(&parts)
        } else {
            MatchedOverride {
                action: Action::Default,
                target: None,
                key: None,
                ambiguous: false,
            }
        };
        let action = matched.action;
        let matched_key = matched.key.map(str::to_string);
        let is_ambiguous = matched.ambiguous;
        let row_ambiguous_keys = if is_ambiguous {
            resolver.ambiguous_keys(&parts)
        } else {
            Vec::new()
        };
        let rule_key = parts.key.clone();
        if is_ambiguous {
            ambiguous += 1;
            ambiguous_keys.extend(row_ambiguous_keys.into_iter().map(str::to_string));
        }
        let channel_target = matched.target.and_then(|target| {
            resolve_channel_target(
                target,
                &source.existing_groups,
                group_default_display.as_deref(),
            )
        });
        let has_channel_target = channel_target.is_some();
        let fixed = source.fixed_keys.contains(&parts.key);
        let candidate_match = if has_channel_target {
            None
        } else {
            match_global_rule(entry, &original, &parts, source)
        };
        let fixed_rule_match = if fixed { candidate_match.clone() } else { None };
        let global_match = if fixed { None } else { candidate_match };
        let has_explicit_target = has_channel_target || global_match.is_some();
        let group: Option<String> = if has_channel_target {
            Some(
                channel_target
                    .as_ref()
                    .map(|target| target.display.clone())
                    .unwrap_or_default(),
            )
        } else if let Some(hit) = &global_match {
            Some(hit.target_name.clone())
        } else {
            group_default
        };

        let Some(group) = group else {
            if !dropped_groups.contains(&original) {
                dropped_groups.push(original.clone());
            }
            rows.push(Row {
                entry,
                original,
                group: None,
                base_state: BaseState::GroupDropped,
                action,
                rule_key,
                member: false,
                output_hidden: false,
                matched_override: matched_key.is_some(),
                matched_key,
                ambiguous: is_ambiguous,
                channel_target: None,
                global_match: None,
                fixed_rule_match: None,
            });
            continue;
        };
        after_group += 1;

        // 全局匹配规则的 `group:` 过滤只看上游原分组，不看目标分组名。
        let filter_group: &str = if global_match.is_some() {
            &original
        } else {
            &group
        };
        let item = FilterItem {
            name: &parts.name,
            original: &original,
            group: filter_group,
            tvg_id: entry.tvg_id.as_deref().unwrap_or_default(),
            url: &entry.url,
            key: &parts.key,
        };
        let decision = filter_decision(
            &source.include,
            &source.exclude,
            &source.group_include,
            global_exclude,
            &item,
            has_explicit_target,
        );

        if decision.global {
            rows.push(Row {
                entry,
                original,
                group: Some(group),
                base_state: BaseState::GlobalExcluded,
                action,
                rule_key,
                member: false,
                output_hidden: false,
                matched_override: matched_key.is_some(),
                matched_key,
                ambiguous: is_ambiguous,
                channel_target: channel_target.clone(),
                global_match: global_match.clone(),
                fixed_rule_match: fixed_rule_match.clone(),
            });
            continue;
        }
        after_global_exclude += 1;
        if decision.included {
            after_include += 1;
        }
        let group_ok = !decision.group_configured || decision.group_included;
        let source_kept = decision.included && !decision.excluded;
        if source_kept {
            after_exclude += 1;
        }
        let base_kept = source_kept && group_ok;
        if base_kept {
            after_group_include += 1;
        }
        let base_state = if !decision.included {
            BaseState::NotInInclude
        } else if decision.excluded {
            BaseState::SourceExcluded
        } else if !group_ok {
            BaseState::GroupNotInInclude
        } else {
            BaseState::Kept
        };

        // 分组与全局排除已在上面处理。`keep` 可救回软过滤。
        let member = match action {
            Action::Keep => true,
            Action::Exclude | Action::Default => base_kept,
        };
        let output_hidden = member && action == Action::Exclude;
        if member && action == Action::Keep && !base_kept {
            channel_kept += 1;
        }
        if output_hidden {
            output_excluded += 1;
        }
        if member {
            kept.push(Selected {
                entry,
                original: original.clone(),
                group: group.clone(),
                rule_key: rule_key.clone(),
                action,
                output_hidden,
                channel_target: channel_target.clone(),
                global_match: global_match.clone(),
            });
        }
        rows.push(Row {
            entry,
            original,
            group: Some(group),
            base_state,
            action,
            rule_key,
            member,
            output_hidden,
            matched_override: matched_key.is_some(),
            matched_key,
            ambiguous: is_ambiguous,
            channel_target,
            global_match,
            fixed_rule_match,
        });
    }

    let visible = kept.len().saturating_sub(output_excluded);
    DetailedSelection {
        trace: Trace {
            total: entries.len(),
            after_group,
            after_global_exclude,
            after_include,
            after_exclude,
            after_group_include,
        },
        rows,
        kept,
        dropped_groups,
        channel_kept,
        output_excluded,
        visible,
        ambiguous,
        ambiguous_keys: ambiguous_keys.into_iter().collect(),
    }
}

/// 已进入管理集的条目。保留原分组以便 `group:` 过滤同时匹配新旧名称。
#[derive(Debug, Clone)]
pub struct Selected<'a> {
    pub entry: &'a Entry,
    pub original: String,
    pub group: String,
    pub rule_key: String,
    pub action: Action,
    pub output_hidden: bool,
    /// 生效的频道单独目标。
    pub channel_target: Option<ResolvedChannelTarget>,
    /// 命中的全局频道匹配规则。
    pub global_match: Option<GlobalMatch>,
}

/// 过滤需要的频道字段。预检、托管同步与聚合共用。
pub(crate) struct FilterItem<'a> {
    pub name: &'a str,
    pub original: &'a str,
    pub group: &'a str,
    pub tvg_id: &'a str,
    pub url: &'a str,
    /// 稳定键，用于 `key:` 精确匹配。
    pub key: &'a str,
}

fn group_of(entry: &Entry) -> String {
    match entry.group_title.as_deref().map(str::trim) {
        Some(group) if !group.is_empty() => group.to_string(),
        _ => "(无分组)".to_string(),
    }
}

/// 源级与组级过滤的判定结果。预检与聚合共用。
#[derive(Debug, Clone, Copy)]
pub(crate) struct FilterDecision {
    pub global: bool,
    pub included: bool,
    pub excluded: bool,
    pub group_configured: bool,
    pub group_included: bool,
}

pub(crate) fn filter_decision(
    include: &[String],
    exclude: &[String],
    group_include: &BTreeMap<String, Vec<String>>,
    global_exclude: &[String],
    item: &FilterItem<'_>,
    skip_group_include: bool,
) -> FilterDecision {
    let global = matches_filter(global_exclude, item);
    let included = include.is_empty() || matches_filter(include, item);
    let excluded = matches_filter(exclude, item);
    let group_patterns = if skip_group_include {
        None
    } else {
        group_include.get(item.original)
    };
    let group_configured = group_patterns.is_some_and(|patterns| !patterns.is_empty());
    let group_included = match group_patterns {
        Some(patterns) if !patterns.is_empty() => matches_filter(patterns, item),
        _ => true,
    };
    FilterDecision {
        global,
        included,
        excluded,
        group_configured,
        group_included,
    }
}

/// 过滤词命中规则。
///
/// 不含 `*` 或 `?` 时保持原语义：裸词与 `group:` 是子串，`id:` 是精确匹配。
/// 含通配符时按整串匹配。`idname:`、`url:`、`name:` 与 `key:` 始终精确匹配。
pub(crate) fn matches_filter(patterns: &[String], item: &FilterItem<'_>) -> bool {
    patterns
        .iter()
        .map(|pattern| pattern.trim())
        .filter(|pattern| !pattern.is_empty())
        .any(|pattern| {
            if let Some(want) = pattern.strip_prefix("group:") {
                let want = want.trim();
                glob_or_contains(want, item.original) || glob_or_contains(want, item.group)
            } else if let Some(want) = pattern.strip_prefix("id:") {
                glob_or_equals(want.trim(), item.tvg_id)
            } else if let Some(want) = pattern.strip_prefix("idname:") {
                // `idname:<小写 tvg-id>\u{1f}<小写名称>`：同 id 多条时按名称区分。
                want.split_once('\u{1f}')
                    .is_some_and(|(want_id, want_name)| {
                        item.tvg_id.eq_ignore_ascii_case(want_id.trim())
                            && item.name.trim().to_lowercase() == want_name.trim().to_lowercase()
                    })
            } else if let Some(want) = pattern.strip_prefix("url:") {
                item.url.trim() == want.trim()
            } else if let Some(want) = pattern.strip_prefix("name:") {
                item.name.trim().to_lowercase() == want.trim().to_lowercase()
            } else if let Some(want) = pattern.strip_prefix("key:") {
                item.key == want.trim()
            } else {
                glob_or_contains(pattern, item.name)
            }
        })
}

/// 模式是否含通配符。
fn has_wildcard(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?')
}

/// 子串匹配；含通配符时改为整串 glob。
fn glob_or_contains(pattern: &str, text: &str) -> bool {
    if has_wildcard(pattern) {
        wildcard_match(pattern, text)
    } else {
        text.to_lowercase().contains(&pattern.to_lowercase())
    }
}

/// 精确匹配；含通配符时改为整串 glob。
fn glob_or_equals(pattern: &str, text: &str) -> bool {
    if has_wildcard(pattern) {
        wildcard_match(pattern, text)
    } else {
        text.to_lowercase() == pattern.to_lowercase()
    }
}

enum WildcardToken {
    Char(char),
    One,
    Many,
}

/// 简单 glob：`*` 匹配任意长度，`?` 匹配一个 Unicode 字符。
///
/// `\*`、`\?`、`\\` 表示字面字符。其它反斜杠按字面保留。
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern = compile_wildcard(pattern);
    let text: Vec<char> = text.to_lowercase().chars().collect();
    wildcard_tokens(&pattern, &text)
}

fn compile_wildcard(pattern: &str) -> Vec<WildcardToken> {
    let mut tokens = Vec::new();
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some('*') => push_literal(&mut tokens, '*'),
                Some('?') => push_literal(&mut tokens, '?'),
                Some('\\') => push_literal(&mut tokens, '\\'),
                Some(other) => {
                    push_literal(&mut tokens, '\\');
                    push_literal(&mut tokens, other);
                }
                None => push_literal(&mut tokens, '\\'),
            },
            '*' => tokens.push(WildcardToken::Many),
            '?' => tokens.push(WildcardToken::One),
            other => push_literal(&mut tokens, other),
        }
    }
    tokens
}

fn push_literal(tokens: &mut Vec<WildcardToken>, ch: char) {
    for lower in ch.to_lowercase() {
        tokens.push(WildcardToken::Char(lower));
    }
}

fn wildcard_tokens(pattern: &[WildcardToken], text: &[char]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<usize> = None;
    let mut mark = 0;
    while t < text.len() {
        match pattern.get(p) {
            Some(WildcardToken::Char(ch)) if *ch == text[t] => {
                p += 1;
                t += 1;
            }
            Some(WildcardToken::One) => {
                p += 1;
                t += 1;
            }
            Some(WildcardToken::Many) => {
                star = Some(p);
                mark = t;
                p += 1;
            }
            _ => {
                let Some(star_pos) = star else {
                    return false;
                };
                p = star_pos + 1;
                mark += 1;
                t = mark;
            }
        }
    }
    while matches!(pattern.get(p), Some(WildcardToken::Many)) {
        p += 1;
    }
    p == pattern.len()
}

/// 转义通配符字符。自动生成的 `id:` 排除键使用。
pub(crate) fn escape_glob(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '*' | '?' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, group: &str, id: &str) -> Entry {
        Entry {
            name: name.to_string(),
            url: format!("http://up/{name}"),
            tvg_id: Some(id.to_string()),
            group_title: Some(group.to_string()),
            ..Entry::default()
        }
    }

    fn sample_entries() -> Vec<Entry> {
        vec![
            entry("CCTV-1", "远端组", "a"),
            entry("CCTV-5", "远端组", "b"),
            entry("跳过", "远端组", "skip"),
            entry("其他", "别的组", "c"),
        ]
    }

    #[test]
    fn normalize_keeps_drop_with_explicit_target() {
        let mut source = PreviewSource {
            unlisted_groups: "drop".into(),
            ..PreviewSource::default()
        };
        source.merge_new.insert("新闻".into(), "合集".into());
        source.normalize();
        assert_eq!(source.unlisted_groups, "drop");
    }

    #[test]
    fn counts_by_group() {
        assert_eq!(
            group_counts(&sample_entries()),
            vec![
                Count {
                    name: "别的组".into(),
                    count: 1
                },
                Count {
                    name: "远端组".into(),
                    count: 3
                },
            ]
        );
    }

    #[test]
    fn maps_groups_and_drops_unlisted() {
        let source = PreviewSource {
            group_map: BTreeMap::from([("远端组".to_string(), "映射组".to_string())]),
            group_mode: "map".into(),
            ..PreviewSource::default()
        };
        let result = preview(&sample_entries(), &source, &[], 5);
        assert_eq!(result.kept, 3);
        assert_eq!(
            result.out_groups,
            vec![Count {
                name: "映射组".into(),
                count: 3
            }]
        );
        assert_eq!(result.dropped_groups, vec!["别的组"]);
        assert_eq!(result.trace.after_group, 3);
    }

    #[test]
    fn merge_new_changes_preview_group_name() {
        let source = PreviewSource {
            merge_new: BTreeMap::from([("远端组".to_string(), "新组".to_string())]),
            ..PreviewSource::default()
        };
        let result = preview(&sample_entries(), &source, &[], 5);
        assert_eq!(result.kept, 3);
        assert_eq!(
            result.out_groups,
            vec![Count {
                name: "新组".into(),
                count: 3
            }]
        );
        assert_eq!(
            result
                .sample
                .iter()
                .filter(|sample| sample.group == "新组")
                .count(),
            3
        );
        assert_eq!(result.dropped_groups, vec!["别的组"]);
    }

    #[test]
    fn merge_into_priority_wins_in_preview() {
        let source = PreviewSource {
            merge_into: BTreeMap::from([("远端组".to_string(), "g".to_string())]),
            merge_new: BTreeMap::from([("远端组".to_string(), "新组".to_string())]),
            ..PreviewSource::default()
        };
        let result = preview(&sample_entries(), &source, &[], 5);
        assert_eq!(
            result.out_groups,
            vec![Count {
                name: "远端组".into(),
                count: 3
            }],
            "merge_into 优先，不应显示 merge_new 的组名"
        );
    }

    #[test]
    fn merge_into_bypasses_unlisted_drop() {
        let source = PreviewSource {
            merge_into: BTreeMap::from([("远端组".to_string(), "g".to_string())]),
            unlisted_groups: "drop".into(),
            ..PreviewSource::default()
        };
        let result = preview(&sample_entries(), &source, &[], 5);
        assert_eq!(result.kept, 3);
        assert_eq!(
            result.out_groups,
            vec![Count {
                name: "远端组".into(),
                count: 3
            }]
        );
    }

    #[test]
    fn keep_mode_ignores_mapped_names() {
        let source = PreviewSource {
            group_map: BTreeMap::from([("远端组".to_string(), "映射组".to_string())]),
            ..PreviewSource::default()
        };
        let result = preview(&sample_entries(), &source, &[], 5);
        assert_eq!(result.out_groups[0].name, "远端组");
        assert_eq!(result.dropped_groups, vec!["别的组"]);
    }

    #[test]
    fn merge_mode_unifies_selected_and_unlisted_groups() {
        let source = PreviewSource {
            group_map: BTreeMap::from([("远端组".to_string(), String::new())]),
            group_mode: "merge".into(),
            merge_group: "合并组".into(),
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        let result = preview(&sample_entries(), &source, &[], 5);
        assert_eq!(result.kept, 4);
        assert_eq!(
            result.out_groups,
            vec![Count {
                name: "合并组".into(),
                count: 4
            }]
        );
    }

    #[test]
    fn empty_map_keeps_all_when_unlisted_kept() {
        // 保留原名模式 + 保留映射外分组：导入全部分组。
        let source = PreviewSource {
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        let result = preview(&sample_entries(), &source, &[], 5);
        assert_eq!(result.kept, 4);
        assert!(result.dropped_groups.is_empty());
    }

    #[test]
    fn empty_map_in_map_mode_still_drops_unlisted() {
        // map 模式把空映射当作「未选择任何分组」。
        let source = PreviewSource {
            group_mode: "map".into(),
            ..PreviewSource::default()
        };
        let result = preview(&sample_entries(), &source, &[], 5);
        assert_eq!(result.kept, 0);
        assert_eq!(result.dropped_groups, vec!["远端组", "别的组"]);
    }

    #[test]
    fn preview_source_only_fills_empty_unlisted_mode() {
        let mut source = PreviewSource {
            unlisted_groups: "drop".into(),
            ..PreviewSource::default()
        };
        source.normalize();
        assert_eq!(source.unlisted_groups, "drop");

        let mut empty = PreviewSource::default();
        empty.normalize();
        assert_eq!(empty.unlisted_groups, "keep");
    }

    #[test]
    fn filters_stage_by_stage() {
        let source = PreviewSource {
            include: vec!["group:远端组".to_string()],
            exclude: vec!["id:skip".to_string()],
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        let result = preview(&sample_entries(), &source, &["group:别的组".to_string()], 5);
        assert_eq!(result.trace.total, 4);
        assert_eq!(result.trace.after_group, 4);
        assert_eq!(result.trace.after_global_exclude, 3);
        assert_eq!(result.trace.after_include, 3);
        assert_eq!(result.trace.after_exclude, 2);
        assert_eq!(result.kept, 2);
        assert_eq!(result.sample.len(), 2);
        assert_eq!(result.sample[0].name, "CCTV-1");
        assert_eq!(result.sample[0].tvg_id, "a");
    }

    #[test]
    fn group_filter_matches_original_and_mapped_names() {
        let mut source = PreviewSource {
            group_map: BTreeMap::from([("远端组".to_string(), "映射组".to_string())]),
            group_mode: "map".into(),
            include: vec!["group:远端组".to_string()],
            ..PreviewSource::default()
        };
        assert_eq!(preview(&sample_entries(), &source, &[], 5).kept, 3);

        source.include = vec!["group:映射组".to_string()];
        assert_eq!(preview(&sample_entries(), &source, &[], 5).kept, 3);
    }

    #[test]
    fn ungrouped_entries_use_target_label() {
        let entries = vec![Entry {
            name: "无分组频道".into(),
            url: "http://up/u".into(),
            ..Entry::default()
        }];
        let source = PreviewSource {
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        let result = preview(&entries, &source, &[], 5);
        assert_eq!(result.sample[0].group, "(无分组)");
        assert_eq!(result.sample[0].tvg_id, "");
    }

    fn wildcard_entries() -> Vec<Entry> {
        vec![
            entry("CCTV-1", "港台", "a"),
            entry("CCTV-10", "港台", "b"),
            entry("翡翠台(字幕)", "港台", "c"),
            entry("凤凰卫视", "香港", "d"),
        ]
    }

    #[test]
    fn wildcard_matches_full_string() {
        assert!(wildcard_match("CCTV-?", "cctv-1"));
        assert!(!wildcard_match("CCTV-?", "CCTV-10"));
        assert!(wildcard_match("翡翠*", "翡翠台(字幕)"));
        assert!(wildcard_match("*体育*", "CCTV-5体育"));
        assert!(wildcard_match("*", ""));
        assert!(wildcard_match("a*b*c", "axxbyyc"));
        assert!(wildcard_match("a\\?b", "a?b"));
        assert!(!wildcard_match("a\\?b", "axb"));
        assert!(wildcard_match("a\\*b", "a*b"));
        assert!(wildcard_match(&escape_glob("a?b"), "a?b"));
        assert!(!wildcard_match(&escape_glob("a?b"), "axb"));
    }

    #[test]
    fn preview_filters_with_wildcards() {
        let source = PreviewSource {
            include: vec!["CCTV-?".into()],
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        let result = preview(&wildcard_entries(), &source, &[], 5);
        assert_eq!(result.kept, 1);
        assert_eq!(result.sample[0].name, "CCTV-1");

        let source = PreviewSource {
            include: vec!["*翡翠*".into()],
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        assert_eq!(preview(&wildcard_entries(), &source, &[], 5).kept, 1);

        let source = PreviewSource {
            include: vec!["group:港*".into()],
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        assert_eq!(preview(&wildcard_entries(), &source, &[], 5).kept, 3);

        let source = PreviewSource {
            include: vec!["cctv*".into()],
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        assert_eq!(preview(&wildcard_entries(), &source, &[], 5).kept, 2);

        let source = PreviewSource {
            include: vec!["*".into()],
            exclude: vec!["CCTV-*".into()],
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        assert_eq!(preview(&wildcard_entries(), &source, &[], 5).kept, 2);

        let source = PreviewSource {
            exclude: vec!["*".into()],
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        assert_eq!(preview(&wildcard_entries(), &source, &[], 5).kept, 0);
    }

    #[test]
    fn wildcard_id_and_exact_url_and_idname() {
        let source = PreviewSource {
            include: vec!["id:a*".into()],
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        assert_eq!(preview(&wildcard_entries(), &source, &[], 5).kept, 1);

        let source = PreviewSource {
            include: vec!["id:a?".into()],
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        assert_eq!(preview(&wildcard_entries(), &source, &[], 5).kept, 0);

        let entries = vec![Entry {
            name: "带参数".into(),
            url: "http://up/x?y=1".into(),
            tvg_id: Some("q".into()),
            group_title: Some("组".into()),
            ..Entry::default()
        }];
        let source = PreviewSource {
            exclude: vec!["url:http://up/x?y=1".into()],
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        assert_eq!(preview(&entries, &source, &[], 5).kept, 0);

        let source = PreviewSource {
            include: vec!["url:http://up/x?y=2".into()],
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        assert_eq!(preview(&entries, &source, &[], 5).kept, 0);

        let source = PreviewSource {
            exclude: vec!["idname:q\u{1f}带参数".into()],
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        assert_eq!(preview(&entries, &source, &[], 5).kept, 0);
    }

    fn set_override(
        source: &mut PreviewSource,
        entry: &Entry,
        group: &str,
        action: &str,
        new_name: Option<&str>,
    ) {
        source.channel_overrides.insert(
            crate::naming::rule_key(entry, group),
            ChannelOverride {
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

    #[test]
    fn keep_rescues_source_exclude() {
        let entries = sample_entries();
        let mut source = PreviewSource {
            unlisted_groups: "keep".into(),
            exclude: vec!["CCTV-1".into()],
            ..PreviewSource::default()
        };
        set_override(&mut source, &entries[0], "远端组", "keep", None);
        let result = preview_with_rows(&entries, &source, &[], 5, 100);
        assert_eq!(result.trace.after_exclude, 3);
        assert_eq!(result.kept, 4);
        assert_eq!(result.members, 4);
        assert_eq!(result.visible, 4);
        assert_eq!(result.channel_kept, 1);
        let row = result
            .rows
            .iter()
            .find(|row| row.raw_name == "CCTV-1")
            .expect("行存在");
        assert_eq!(row.base_state, "source_excluded");
        assert_eq!(row.state, "kept");
    }

    #[test]
    fn name_and_key_filters_are_exact() {
        let item = FilterItem {
            name: "CCTV-1",
            original: "组",
            group: "组",
            tvg_id: "a",
            url: "http://up/a",
            key: "id:a#hash",
        };
        assert!(matches_filter(&["name:CCTV-1".into()], &item));
        assert!(!matches_filter(&["name:CCTV".into()], &item));
        assert!(matches_filter(&["key:id:a#hash".into()], &item));
        assert!(!matches_filter(&["key:id:a".into()], &item));
        assert!(!matches_filter(&["key:id:*".into()], &item));
    }

    #[test]
    fn group_include_narrows_source_filters() {
        let entries = sample_entries();
        let source = PreviewSource {
            unlisted_groups: "keep".into(),
            include: vec!["CCTV".into()],
            group_include: BTreeMap::from([("远端组".to_string(), vec!["id:a".to_string()])]),
            ..PreviewSource::default()
        };
        let result = preview_with_rows(&entries, &source, &[], 5, 100);
        // 源级 include 命中 CCTV-1/CCTV-5，组白名单再收窄到 CCTV-1；别的组不受影响。
        assert_eq!(result.trace.after_exclude, 2);
        assert_eq!(result.trace.after_group_include, 1);
        assert_eq!(result.kept, 1);
        let row = result
            .rows
            .iter()
            .find(|row| row.raw_name == "CCTV-5")
            .expect("行存在");
        assert_eq!(row.base_state, "group_not_in_include");
        let summary = result
            .groups
            .iter()
            .find(|group| group.original == "远端组")
            .expect("分组");
        assert_eq!(summary.after_group_include, 1);
        assert_eq!(summary.group_not_in_include, 1);
    }

    #[test]
    fn group_include_does_not_bypass_source_exclude() {
        let entries = sample_entries();
        let mut source = PreviewSource {
            unlisted_groups: "keep".into(),
            exclude: vec!["id:a".into()],
            group_include: BTreeMap::from([(
                "远端组".to_string(),
                vec!["id:a".to_string(), "id:b".to_string()],
            )]),
            ..PreviewSource::default()
        };
        set_override(&mut source, &entries[0], "远端组", "keep", None);
        let result = preview_with_rows(&entries, &source, &[], 5, 100);
        let row = result
            .rows
            .iter()
            .find(|row| row.raw_name == "CCTV-1")
            .expect("行存在");
        assert_eq!(row.base_state, "source_excluded");
        assert_eq!(row.state, "kept");
        assert_eq!(result.channel_kept, 1);
    }

    #[test]
    fn keep_rescues_group_whitelist() {
        let entries = sample_entries();
        let mut source = PreviewSource {
            unlisted_groups: "keep".into(),
            group_include: BTreeMap::from([("远端组".to_string(), vec!["id:a".to_string()])]),
            ..PreviewSource::default()
        };
        set_override(&mut source, &entries[1], "远端组", "keep", None);
        let result = preview_with_rows(&entries, &source, &[], 5, 100);
        let row = result
            .rows
            .iter()
            .find(|row| row.raw_name == "CCTV-5")
            .expect("行存在");
        assert_eq!(row.base_state, "group_not_in_include");
        assert_eq!(row.state, "kept");
        assert_eq!(result.channel_kept, 1);
    }

    #[test]
    fn group_include_uses_original_group_after_mapping() {
        let entries = sample_entries();
        let source = PreviewSource {
            group_mode: "map".into(),
            group_map: BTreeMap::from([("远端组".to_string(), "映射组".to_string())]),
            unlisted_groups: "keep".into(),
            group_include: BTreeMap::from([("远端组".to_string(), vec!["id:a".to_string()])]),
            ..PreviewSource::default()
        };
        let result = preview_with_rows(&entries, &source, &[], 5, 100);
        assert_eq!(result.kept, 2, "映射组只保留 id:a，其他组不受影响");
        let row = result
            .rows
            .iter()
            .find(|row| row.raw_name == "CCTV-5")
            .expect("行存在");
        assert_eq!(row.group, "映射组");
        assert_eq!(row.base_state, "group_not_in_include");
    }

    #[test]
    fn global_rule_changes_preview_name_and_stats() {
        let entries = sample_entries();
        let source = PreviewSource {
            unlisted_groups: "keep".into(),
            global_name_rules: vec![NameRule::single("literal", "CCTV-1", "央视一套")],
            ..PreviewSource::default()
        };
        let result = preview_with_rows(&entries, &source, &[], 5, 100);
        let row = result
            .rows
            .iter()
            .find(|row| row.raw_name == "CCTV-1")
            .expect("行存在");
        assert_eq!(row.final_name, "央视一套");
        assert_eq!(row.base_name, "央视一套");
        assert_eq!(row.rule_scope.as_deref(), Some("global"));
        assert_eq!(result.global_rule_name_changed, 1);
        assert_eq!(result.rule_name_changed, 0);
        assert_eq!(result.global_rule_hits, vec![1]);
        assert_eq!(result.rule_hits, vec![0; 0]);
    }

    #[test]
    fn source_rule_blocks_global_rule_in_preview() {
        let entries = sample_entries();
        let source = PreviewSource {
            unlisted_groups: "keep".into(),
            name_rules: vec![NameRule::single("literal", "CCTV-1", "源名")],
            global_name_rules: vec![NameRule::single("literal", "CCTV-1", "全局名")],
            ..PreviewSource::default()
        };
        let result = preview_with_rows(&entries, &source, &[], 5, 100);
        let row = result
            .rows
            .iter()
            .find(|row| row.raw_name == "CCTV-1")
            .expect("行存在");
        assert_eq!(row.final_name, "源名");
        assert_eq!(row.rule_scope.as_deref(), Some("source"));
        assert_eq!(result.global_rule_name_changed, 0);
        assert_eq!(result.global_rule_hits, vec![0]);
    }

    #[test]
    fn output_exclude_keeps_member_but_hides_sample() {
        let entries = sample_entries();
        let mut source = PreviewSource {
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        set_override(&mut source, &entries[0], "远端组", "exclude", None);
        let result = preview_with_rows(&entries, &source, &[], 5, 100);
        assert_eq!(result.kept, 4);
        assert_eq!(result.visible, 3);
        assert_eq!(result.output_excluded, 1);
        assert!(!result.sample.iter().any(|item| item.name == "CCTV-1"));
        let row = result
            .rows
            .iter()
            .find(|row| row.raw_name == "CCTV-1")
            .expect("行存在");
        assert_eq!(row.state, "excluded");
    }

    #[test]
    fn global_exclude_cannot_be_kept() {
        let entries = sample_entries();
        let mut source = PreviewSource {
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        set_override(&mut source, &entries[0], "远端组", "keep", None);
        let result = preview_with_rows(&entries, &source, &["CCTV-1".into()], 5, 100);
        assert_eq!(result.kept, 3);
        assert_eq!(result.visible, 3);
        assert_eq!(result.channel_kept, 0);
        let row = result
            .rows
            .iter()
            .find(|row| row.raw_name == "CCTV-1")
            .expect("行存在");
        assert_eq!(row.base_state, "global_excluded");
        assert_eq!(row.state, "filtered");
    }

    #[test]
    fn group_drop_cannot_be_kept() {
        let entries = sample_entries();
        let mut source = PreviewSource {
            group_map: BTreeMap::from([("远端组".to_string(), "映射组".to_string())]),
            group_mode: "map".into(),
            unlisted_groups: "drop".into(),
            ..PreviewSource::default()
        };
        set_override(&mut source, &entries[3], "别的组", "keep", None);
        let result = preview_with_rows(&entries, &source, &[], 5, 100);
        assert_eq!(result.kept, 3);
        let row = result
            .rows
            .iter()
            .find(|row| row.raw_name == "其他")
            .expect("行存在");
        assert_eq!(row.base_state, "group_dropped");
        assert_eq!(row.state, "filtered");
    }

    #[test]
    fn preview_rows_show_name_changes_and_keys() {
        let entries = sample_entries();
        let source = PreviewSource {
            unlisted_groups: "keep".into(),
            name_rules: vec![NameRule::single("literal", "CCTV-1", "央视一套")],
            ..PreviewSource::default()
        };
        let result = preview_with_rows(&entries, &source, &[], 20, 20);
        assert_eq!(result.rows.len(), 4);
        let row = result
            .rows
            .iter()
            .find(|row| row.raw_name == "CCTV-1")
            .expect("行存在");
        assert_eq!(row.final_name, "央视一套");
        assert_eq!(row.url, "http://up/CCTV-1");
        assert_eq!(row.rule, Some(0));
        assert!(!row.key.is_empty());
        assert_eq!(row.key, crate::naming::rule_key(&entries[0], "远端组"));
        assert_eq!(result.name_changed, 1);
        assert_eq!(result.name_sample.len(), 1);
        assert_eq!(result.rule_hits, vec![1]);
    }

    #[test]
    fn preview_rows_truncate_and_report_total() {
        let entries: Vec<Entry> = (0..3)
            .map(|index| entry(&format!("C{index}"), "远端组", &format!("id{index}")))
            .collect();
        let source = PreviewSource {
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        let result = preview_with_rows(&entries, &source, &[], 5, 2);
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.channel_total, 3);
        assert_eq!(result.scope_total, 3);
        assert!(result.truncated);
        assert!(result.scope_truncated);
        assert_eq!(result.visible, 3);
    }

    fn rules_of(source: &PreviewSource) -> GroupRules<'_> {
        GroupRules {
            group_map: &source.group_map,
            group_mode: &source.group_mode,
            merge_group: &source.merge_group,
            merge_into: &source.merge_into,
            merge_new: &source.merge_new,
            unlisted_groups: &source.unlisted_groups,
        }
    }

    #[test]
    fn display_target_reports_actual_kind_and_gid() {
        let mut source = PreviewSource {
            group_mode: "map".into(),
            unlisted_groups: "drop".into(),
            ..PreviewSource::default()
        };
        source.group_map.insert("A".into(), "映射组".into());
        source.merge_into.insert("B".into(), "gid-b".into());
        source.merge_new.insert("C".into(), "新组".into());
        let rules = rules_of(&source);

        assert_eq!(
            rules.display_target("A"),
            (Some("映射组".into()), TargetKind::Map)
        );
        assert_eq!(
            rules.display_target("B"),
            (Some("gid-b".into()), TargetKind::MergeExisting)
        );
        assert_eq!(
            rules.display_target("C"),
            (Some("新组".into()), TargetKind::MergeNew)
        );
        assert_eq!(rules.display_target("D"), (None, TargetKind::Drop));
        // 旧 target 语义不变：merge_into 不把 gid 写进预览分组。
        assert_eq!(rules.target("B"), Some("B".into()));

        let merge = PreviewSource {
            group_mode: "merge".into(),
            merge_group: "合集".into(),
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        assert_eq!(
            rules_of(&merge).display_target("X"),
            (Some("合集".into()), TargetKind::Merge)
        );
        let keep = PreviewSource {
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        assert_eq!(
            rules_of(&keep).display_target("X"),
            (Some("X".into()), TargetKind::Keep)
        );
    }

    #[test]
    fn group_summary_counts_states_and_display_target() {
        let entries = vec![
            entry("A1", "A", "1"),
            entry("A2", "A", "2"),
            entry("A3", "A", "3"),
            entry("B1", "B", "4"),
        ];
        let mut source = PreviewSource {
            group_mode: "map".into(),
            group_map: BTreeMap::from([("A".to_string(), "A".to_string())]),
            unlisted_groups: "drop".into(),
            exclude: vec!["A3".into()],
            ..PreviewSource::default()
        };
        set_override(&mut source, &entries[2], "A", "keep", None);

        let result = preview_with_scope(&entries, &source, &["A2".into()], 5, 100, Some("A"));
        assert_eq!(result.scope_total, 3);
        assert_eq!(result.channel_total, 4);
        assert_eq!(result.rows.len(), 3);
        assert!(result.rows.iter().all(|row| row.original_group == "A"));

        let summary_a = result
            .groups
            .iter()
            .find(|group| group.original == "A")
            .expect("A");
        assert_eq!(summary_a.target.as_deref(), Some("A"));
        assert_eq!(summary_a.target_kind, TargetKind::Map);
        assert_eq!(summary_a.total, 3);
        assert_eq!(summary_a.members, 2);
        assert_eq!(summary_a.visible, 2);
        assert_eq!(summary_a.output_excluded, 0);
        assert_eq!(summary_a.kept_rescued, 1);
        assert_eq!(summary_a.group_dropped, 0);
        assert_eq!(summary_a.global_excluded, 1);
        assert_eq!(summary_a.not_in_include, 0);
        assert_eq!(summary_a.source_excluded, 1);
        assert_eq!(summary_a.filtered, 1);

        let summary_b = result
            .groups
            .iter()
            .find(|group| group.original == "B")
            .expect("B");
        assert_eq!(summary_b.target, None);
        assert_eq!(summary_b.target_kind, TargetKind::Drop);
        assert_eq!(summary_b.total, 1);
        assert_eq!(summary_b.filtered, 1);
        assert_eq!(summary_b.group_dropped, 1);
    }

    #[test]
    fn scope_filters_rows_after_full_summary() {
        let entries = vec![
            entry("A0", "A", "0"),
            entry("A1", "A", "1"),
            entry("A2", "A", "2"),
            entry("B0", "B", "3"),
            entry("B1", "B", "4"),
        ];
        let source = PreviewSource {
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        let result = preview_with_scope(&entries, &source, &[], 5, 100, Some("B"));
        assert_eq!(result.scope_total, 2);
        assert_eq!(result.channel_total, 5);
        assert_eq!(result.rows.len(), 2);
        assert!(result.rows.iter().all(|row| row.original_group == "B"));
        assert!(!result.truncated);
        assert!(!result.scope_truncated);
        assert_eq!(result.groups.len(), 2);

        let result = preview_with_scope(&entries, &source, &[], 5, 1, Some("B"));
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.scope_total, 2);
        assert!(result.scope_truncated);
        assert!(result.truncated);
    }

    #[test]
    fn scope_can_read_group_after_global_limit() {
        let mut entries: Vec<Entry> = (0..5001)
            .map(|index| entry(&format!("A{index}"), "A", &format!("a{index}")))
            .collect();
        entries.push(entry("B0", "B", "b0"));
        let source = PreviewSource {
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        let result = preview_with_scope(&entries, &source, &[], 5, 5000, Some("B"));
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].raw_name, "B0");
        assert_eq!(result.scope_total, 1);
        assert!(result.truncated);
        assert!(!result.scope_truncated);
    }

    #[test]
    fn rule_stats_cover_override_and_rule_changes() {
        let entries = vec![entry("CCTV-1", "央视", "1"), entry("CCTV-5", "央视", "5")];
        let mut source = PreviewSource {
            unlisted_groups: "keep".into(),
            name_rules: vec![NameRule::single("wildcard", "CCTV-*", "央视-$1")],
            ..PreviewSource::default()
        };
        set_override(&mut source, &entries[0], "央视", "default", Some("一套"));

        let result = preview_with_rows(&entries, &source, &[], 5, 100);
        assert_eq!(result.rule_stats.len(), 1);
        // CCTV-1 被频道级改名覆盖，不再计入规则命中。
        assert_eq!(result.rule_stats[0].hits, 1);
        assert_eq!(result.rule_stats[0].changed, 1);
        assert_eq!(result.rule_stats[0].samples.len(), 1);
        assert!(result.rule_stats[0]
            .samples
            .iter()
            .all(|sample| !sample.from_override));
        assert_eq!(result.rule_name_changed, 1);
        assert_eq!(result.channel_name_changed, 1);
        assert_eq!(result.name_changed, 2);
    }

    #[test]
    fn rule_stats_track_each_value() {
        use crate::config::model::NameValue;
        let entries = vec![
            entry("CCTV-1", "央视", "1"),
            entry("CCTV-5", "央视", "5"),
            entry("CCTV-9", "央视", "9"),
        ];
        let source = PreviewSource {
            unlisted_groups: "keep".into(),
            name_rules: vec![
                NameRule {
                    values: vec![
                        NameValue {
                            kind: "literal".into(),
                            pattern: "CCTV-1".into(),
                        },
                        NameValue {
                            kind: "regex".into(),
                            pattern: r"^CCTV-([15])$".into(),
                        },
                    ],
                    replacement: "改名$1".into(),
                },
                NameRule::single("regex", r"^CCTV-9$", ""),
            ],
            global_name_rules: vec![NameRule {
                values: vec![
                    NameValue {
                        kind: "literal".into(),
                        pattern: "无".into(),
                    },
                    NameValue {
                        kind: "literal".into(),
                        pattern: "无2".into(),
                    },
                ],
                replacement: "全局".into(),
            }],
            ..PreviewSource::default()
        };
        let result = preview_with_rows(&entries, &source, &[], 5, 100);
        assert_eq!(result.rule_stats.len(), 2);
        let first = &result.rule_stats[0];
        assert_eq!(first.hits, 2);
        assert_eq!(first.changed, 2);
        assert_eq!(first.value_stats.len(), 2);
        assert_eq!(first.value_stats[0].hits, 1);
        assert_eq!(first.value_stats[0].changed, 1);
        assert_eq!(first.value_stats[1].hits, 1);
        assert_eq!(first.value_stats[1].changed, 1);
        assert_eq!(first.samples.len(), 2);
        assert_eq!(first.samples[0].value_index, 0);
        assert_eq!(first.samples[1].value_index, 1);

        let second = &result.rule_stats[1];
        assert_eq!(second.hits, 1);
        assert_eq!(second.empty, 1);
        assert_eq!(second.value_stats.len(), 1);
        assert_eq!(second.value_stats[0].empty, 1);
        assert_eq!(result.global_rule_stats[0].value_stats.len(), 2);
        assert_eq!(result.global_rule_stats[0].hits, 0);

        let row1 = result
            .rows
            .iter()
            .find(|row| row.raw_name == "CCTV-1")
            .expect("行存在");
        assert_eq!(row1.value_index, Some(0));
        assert_eq!(row1.final_name, "改名$1");
        let row5 = result
            .rows
            .iter()
            .find(|row| row.raw_name == "CCTV-5")
            .expect("行存在");
        assert_eq!(row5.value_index, Some(1));
        assert_eq!(row5.final_name, "改名5");
        let row9 = result
            .rows
            .iter()
            .find(|row| row.raw_name == "CCTV-9")
            .expect("行存在");
        assert_eq!(row9.value_index, Some(0));
        assert!(row9.empty_name);

        let sample5 = result
            .name_sample
            .iter()
            .find(|item| item.name == "CCTV-5")
            .expect("样例存在");
        assert_eq!(sample5.value_index, Some(1));
        assert_eq!(sample5.rule, Some(0));
    }

    #[test]
    fn preview_counts_orphan_override() {
        let entries = sample_entries();
        let mut source = PreviewSource {
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        let ghost = Entry {
            name: "已删除".into(),
            url: "http://up/gone".into(),
            tvg_id: Some("gone".into()),
            group_title: Some("远端组".into()),
            ..Entry::default()
        };
        set_override(&mut source, &ghost, "远端组", "exclude", None);
        let result = preview(&entries, &source, &[], 5);
        assert_eq!(result.orphan, 1);
        assert_eq!(result.ambiguous, 0);
    }

    #[test]
    fn preview_ambiguous_override_is_not_orphan() {
        let entries = vec![entry("同名频道", "重复", ""), entry("同名频道", "重复", "")];
        let mut source = PreviewSource {
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        for (suffix, action) in [("aaaaaaaa", "keep"), ("bbbbbbbb", "exclude")] {
            source.channel_overrides.insert(
                format!("name:重复\u{1f}同名频道#{suffix}"),
                ChannelOverride {
                    tvg_id: String::new(),
                    name: "同名频道".into(),
                    group: "重复".into(),
                    url_hash: suffix.repeat(8),
                    new_name: None,
                    action: action.into(),
                    target_group: None,
                },
            );
        }
        let result = preview_with_rows(&entries, &source, &[], 5, 10);
        assert_eq!(result.ambiguous, 2);
        assert_eq!(result.orphan, 0, "歧义覆盖不能重复计入孤立");
        assert_eq!(result.visible, 2);
        assert!(result
            .rows
            .iter()
            .all(|row| row.action == "default" && !row.name_from_channel));
    }

    fn set_target(source: &mut PreviewSource, ent: &Entry, group: &str, mode: &str, value: &str) {
        let key = crate::naming::rule_key(ent, group);
        let item = source
            .channel_overrides
            .entry(key)
            .or_insert_with(|| ChannelOverride {
                tvg_id: ent.tvg_id.clone().unwrap_or_default().to_lowercase(),
                name: ent.name.clone(),
                group: group.into(),
                url_hash: crate::naming::url_hash(&ent.url),
                ..ChannelOverride::default()
            });
        item.target_group = Some(ChannelGroupTarget {
            mode: mode.into(),
            value: value.into(),
        });
    }

    #[test]
    fn channel_targets_override_group_default_per_channel() {
        let entries = vec![
            entry("CCTV-1", "央视频道", "a"),
            entry("CCTV-5", "央视频道", "b"),
            entry("CCTV-9", "央视频道", "c"),
        ];
        let mut source = PreviewSource {
            unlisted_groups: "keep".into(),
            group_mode: "map".into(),
            ..PreviewSource::default()
        };
        source.group_map.insert("央视频道".into(), "央视".into());
        source.existing_groups.insert("g1".into(), "纪录片".into());
        set_target(&mut source, &entries[0], "央视频道", "map", "体育");
        set_target(&mut source, &entries[1], "央视频道", "existing", "g1");
        set_target(&mut source, &entries[2], "央视频道", "new", "新闻");
        let result = preview_with_rows(&entries, &source, &[], 5, 10);
        assert_eq!(result.visible, 3);
        assert_eq!(result.rows[0].group, "体育");
        assert_eq!(
            result.rows[0]
                .channel_target
                .as_ref()
                .map(|target| target.mode.as_str()),
            Some("map")
        );
        assert_eq!(result.rows[1].group, "纪录片");
        assert_eq!(result.rows[2].group, "新闻");
        assert_eq!(
            result.rows[2]
                .channel_target
                .as_ref()
                .map(|t| t.value.as_str()),
            Some("新闻")
        );
        let summary = &result.groups[0];
        assert_eq!(summary.channel_targets, 3);
        assert_eq!(summary.channel_target_groups.len(), 3);
    }

    #[test]
    fn channel_target_bypasses_drop_and_group_whitelist() {
        let entries = vec![
            entry("A", "新闻", "a"),
            entry("B", "新闻", "b"),
            entry("C", "体育", "c"),
        ];
        let mut dropped = PreviewSource {
            unlisted_groups: "drop".into(),
            group_mode: "map".into(),
            ..PreviewSource::default()
        };
        dropped.group_map.insert("体育".into(), "体育".into());
        dropped
            .group_include
            .insert("新闻".into(), vec!["name:B".into()]);
        set_target(&mut dropped, &entries[0], "新闻", "map", "专题");
        let result = preview_with_rows(&entries, &dropped, &[], 5, 10);
        assert_eq!(
            result.rows[0].base_state, "kept",
            "单独目标不受分组丢弃影响"
        );
        assert_eq!(result.rows[0].group, "专题");
        assert_eq!(result.rows[1].base_state, "group_dropped");
        assert_eq!(result.rows[2].base_state, "kept");
        assert_eq!(result.dropped_groups, vec!["新闻"]);
        let news = result
            .groups
            .iter()
            .find(|group| group.original == "新闻")
            .expect("存在新闻分组汇总");
        assert_eq!(news.group_dropped, 1);
        assert_eq!(news.channel_targets, 1);

        let mut kept = PreviewSource {
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        kept.group_include
            .insert("新闻".into(), vec!["name:B".into()]);
        set_target(&mut kept, &entries[0], "新闻", "map", "专题");
        let result = preview_with_rows(&entries[..2], &kept, &[], 5, 10);
        assert_eq!(
            result.rows[0].base_state, "kept",
            "单独目标不受组内白名单影响"
        );
        assert_eq!(result.rows[1].base_state, "kept");
    }

    #[test]
    fn channel_target_keeps_source_filters() {
        let entries = vec![entry("A", "新闻", "a"), entry("B", "新闻", "b")];
        let mut source = PreviewSource {
            unlisted_groups: "keep".into(),
            include: vec!["B".into()],
            ..PreviewSource::default()
        };
        set_target(&mut source, &entries[0], "新闻", "map", "专题");
        let result = preview_with_rows(&entries, &source, &[], 5, 10);
        assert_eq!(result.rows[0].base_state, "not_in_include");
        assert_eq!(result.rows[0].state, "filtered");
        assert_eq!(result.rows[0].group, "专题");

        let key = crate::naming::rule_key(&entries[0], "新闻");
        source.channel_overrides.get_mut(&key).expect("覆盖").action = "keep".into();
        let result = preview_with_rows(&entries, &source, &[], 5, 10);
        assert_eq!(result.rows[0].base_state, "not_in_include");
        assert_eq!(result.rows[0].state, "kept", "保留仍可救回源级过滤");
        assert_eq!(result.kept, 2);
    }

    #[test]
    fn ambiguous_channel_target_is_ignored() {
        let entries = vec![entry("同名频道", "重复", ""), entry("同名频道", "重复", "")];
        let mut source = PreviewSource {
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        for (suffix, value) in [("aaaaaaaa", "体育"), ("bbbbbbbb", "新闻")] {
            source.channel_overrides.insert(
                format!("name:重复\u{1f}同名频道#{suffix}"),
                ChannelOverride {
                    tvg_id: String::new(),
                    name: "同名频道".into(),
                    group: "重复".into(),
                    url_hash: suffix.repeat(8),
                    target_group: Some(ChannelGroupTarget {
                        mode: "map".into(),
                        value: value.into(),
                    }),
                    ..ChannelOverride::default()
                },
            );
        }
        let result = preview_with_rows(&entries, &source, &[], 5, 10);
        assert_eq!(result.ambiguous, 2);
        assert_eq!(result.orphan, 0);
        assert!(result.rows.iter().all(|row| row.channel_target.is_none()));
        assert!(result.rows.iter().all(|row| row.group == "重复"));
    }

    #[test]
    fn target_only_override_counts_as_orphan_when_unmatched() {
        let mut source = PreviewSource {
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        let ghost = entry("已删除", "远端组", "gone");
        set_target(&mut source, &ghost, "远端组", "map", "体育");
        let result = preview(&sample_entries(), &source, &[], 5);
        assert_eq!(result.orphan, 1);
    }

    #[test]
    fn fallback_channel_target_reports_override_key() {
        let ent = crate::m3u::Entry {
            name: "CCTV-1".into(),
            url: "http://up/new.m3u8".into(),
            tvg_id: Some("cctv1".into()),
            group_title: Some("央视".into()),
            ..Entry::default()
        };
        let old_key = "id:cctv1#deadbeef";
        let mut source = PreviewSource {
            unlisted_groups: "keep".into(),
            ..PreviewSource::default()
        };
        source.channel_overrides.insert(
            old_key.into(),
            ChannelOverride {
                tvg_id: "cctv1".into(),
                name: "CCTV-1".into(),
                group: "央视".into(),
                url_hash: "a".repeat(64),
                target_group: Some(ChannelGroupTarget {
                    mode: "map".into(),
                    value: "专题".into(),
                }),
                ..ChannelOverride::default()
            },
        );
        let result = preview_with_rows(&[ent], &source, &[], 5, 10);
        assert_eq!(result.rows[0].group, "专题");
        assert_eq!(result.rows[0].override_key.as_deref(), Some(old_key));
        assert_eq!(
            result.rows[0]
                .channel_target
                .as_ref()
                .map(|target| target.value.as_str()),
            Some("专题")
        );
    }
}

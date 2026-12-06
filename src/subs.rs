//! 订阅源预检：`/api/panel/subs/{groups,preview}` 的纯逻辑。
//!
//! 证据：S-GAP-07、F-020。分组模式、全局排除、白/黑名单的先后顺序见 `trace`。

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::config::model::{ChannelOverride, NameRule};
use crate::m3u::Entry;
use crate::naming::{Action, RefParts, Resolver};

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
    /// 源级名称规则。
    pub name_rules: Vec<NameRule>,
    /// 频道级名称与输出动作。
    pub channel_overrides: BTreeMap<String, ChannelOverride>,
}

impl PreviewSource {
    /// 只补默认值。`drop` 是有效配置，不做归一。
    pub fn normalize(&mut self) {
        if self.unlisted_groups.trim().is_empty() {
            self.unlisted_groups = "keep".to_string();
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
    /// 命中的源级规则下标，0 起。
    pub rule: Option<usize>,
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
    pub url_hash: String,
    pub base_state: String,
    pub state: String,
    pub action: String,
    pub rule: Option<usize>,
    pub name_from_channel: bool,
    pub empty_name: bool,
    pub fixed: bool,
    pub current_name: Option<String>,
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
    pub empty_name: usize,
    pub rule_hits: Vec<usize>,
    pub channel_total: usize,
    pub truncated: bool,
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
    let detailed = select_detailed(entries, source, global_exclude);
    let resolver = Resolver::from_parts(&source.name_rules, &source.channel_overrides);
    let rules_only = crate::naming::CompiledRules::new(&source.name_rules);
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
    let mut name_changed = 0usize;
    let mut empty_name = 0usize;
    let mut rule_hits = vec![0usize; source.name_rules.len()];
    for row in &detailed.rows {
        let raw_name = crate::naming::upstream_name(row.entry);
        let parts = RefParts::from_entry(row.entry, &row.original);
        let resolution = resolver.resolve_parts(&parts, &raw_name);
        let base_name = {
            let base = rules_only.resolve(&raw_name);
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
        let visible = row.member && !row.output_hidden;
        if visible {
            if final_name != raw_name {
                name_changed += 1;
                if name_sample.len() < sample_limit {
                    name_sample.push(NameSample {
                        name: raw_name.clone(),
                        final_name: final_name.clone(),
                        rule: resolution.rule,
                        group: row.group.clone().unwrap_or_else(|| row.original.clone()),
                        tvg_id: row.entry.tvg_id.clone().unwrap_or_default(),
                        from_override: resolution.from_override,
                    });
                }
            }
            if resolution.empty {
                empty_name += 1;
            }
            if let Some(index) = resolution.rule {
                if let Some(hit) = rule_hits.get_mut(index) {
                    *hit += 1;
                }
            }
        }
        if row_limit > 0 && rows.len() < row_limit {
            rows.push(PreviewRow {
                key: if row.rule_key.is_empty() {
                    parts.key
                } else {
                    row.rule_key.clone()
                },
                raw_name,
                base_name,
                final_name,
                group: row.group.clone().unwrap_or_else(|| row.original.clone()),
                original_group: row.original.clone(),
                tvg_id: row.entry.tvg_id.clone().unwrap_or_default(),
                url_hash: crate::naming::url_hash(&row.entry.url),
                base_state: row.base_state.as_str().to_string(),
                state: row.state().to_string(),
                action: row.action.as_str().to_string(),
                rule: resolution.rule,
                name_from_channel: resolution.from_override,
                empty_name: resolution.empty,
                fixed: false,
                current_name: None,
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
        name_changed,
        empty_name,
        rule_hits,
        channel_total: detailed.rows.len(),
        truncated: row_limit > 0 && detailed.rows.len() > row_limit,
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
    Kept,
}

impl BaseState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GroupDropped => "group_dropped",
            Self::GlobalExcluded => "global_excluded",
            Self::NotInInclude => "not_in_include",
            Self::SourceExcluded => "source_excluded",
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
    /// 目标分组。分组被丢弃时为空。
    pub group: Option<String>,
    pub base_state: BaseState,
    pub action: Action,
    pub rule_key: String,
    pub member: bool,
    pub output_hidden: bool,
    pub matched_override: bool,
    pub matched_key: Option<String>,
    pub ambiguous: bool,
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
    let resolver = Resolver::from_parts(&source.name_rules, &source.channel_overrides);
    let rule_active = !source.name_rules.is_empty() || !source.channel_overrides.is_empty();

    let mut rows = Vec::with_capacity(entries.len());
    let mut kept = Vec::new();
    let mut dropped_groups: Vec<String> = Vec::new();
    let mut after_group = 0usize;
    let mut after_global_exclude = 0usize;
    let mut after_include = 0usize;
    let mut after_exclude = 0usize;
    let mut channel_kept = 0usize;
    let mut output_excluded = 0usize;
    let mut ambiguous = 0usize;
    let mut ambiguous_keys: HashSet<String> = HashSet::new();

    for entry in entries {
        let original = group_of(entry);
        let group = rules.target(&original);
        let (action, matched_key, is_ambiguous, rule_key, row_ambiguous_keys) = if rule_active {
            let parts = RefParts::from_entry(entry, &original);
            let (action, matched_key, ambiguous) = resolver.action_parts(&parts);
            let keys = if ambiguous {
                resolver.ambiguous_keys(&parts)
            } else {
                Vec::new()
            };
            (
                action,
                matched_key.map(str::to_string),
                ambiguous,
                parts.key,
                keys,
            )
        } else {
            (Action::Default, None, false, String::new(), Vec::new())
        };
        if is_ambiguous {
            ambiguous += 1;
            ambiguous_keys.extend(row_ambiguous_keys.into_iter().map(str::to_string));
        }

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
            });
            continue;
        };
        after_group += 1;

        let item = FilterItem {
            name: &entry.name,
            original: &original,
            group: &group,
            tvg_id: entry.tvg_id.as_deref().unwrap_or_default(),
            url: &entry.url,
        };
        let global = matches_filter(global_exclude, &item);
        let included = source.include.is_empty() || matches_filter(&source.include, &item);
        let excluded = matches_filter(&source.exclude, &item);

        if global {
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
            });
            continue;
        }
        after_global_exclude += 1;
        if included {
            after_include += 1;
        }
        let base_kept = included && !excluded;
        if base_kept {
            after_exclude += 1;
        }
        let base_state = if !included {
            BaseState::NotInInclude
        } else if excluded {
            BaseState::SourceExcluded
        } else {
            BaseState::Kept
        };

        // 分组与全局排除已在上面处理。`keep` 可救回其余两种源级过滤。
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
}

/// 过滤需要的频道字段。预检、托管同步与聚合共用。
pub(crate) struct FilterItem<'a> {
    pub name: &'a str,
    pub original: &'a str,
    pub group: &'a str,
    pub tvg_id: &'a str,
    pub url: &'a str,
}

fn group_of(entry: &Entry) -> String {
    match entry.group_title.as_deref().map(str::trim) {
        Some(group) if !group.is_empty() => group.to_string(),
        _ => "(无分组)".to_string(),
    }
}

/// 过滤词命中规则。
///
/// 不含 `*` 或 `?` 时保持原语义：裸词与 `group:` 是子串，`id:` 是精确匹配。
/// 含通配符时按整串匹配。`idname:` 与 `url:` 始终精确匹配。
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
            name_rules: vec![NameRule {
                kind: "literal".into(),
                pattern: "CCTV-1".into(),
                replacement: "央视一套".into(),
            }],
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
        assert!(result.truncated);
        assert_eq!(result.visible, 3);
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
}

//! 订阅源配置档案：导出、预检与导入规划。
//!
//! 档案包含所选订阅源与全局 `[playlist]` 设置（不含源列表）。导入向导先
//! 调用预检获取冲突与引用，再提交逐源决策并原子应用。

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    config::model::{Config, Group, PlaylistCfg, PlaylistSource},
    subscription,
};

/// 配置档案的标识。
pub const FORMAT: &str = "tv-buddy-source-profile";
/// 当前支持的档案版本。
pub const VERSION: u32 = 1;

/// 配置档案。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceProfile {
    pub format: String,
    pub version: u32,
    pub exported_at: u64,
    pub app_version: String,
    pub sources: Vec<PlaylistSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist: Option<PlaylistCfg>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub group_refs: BTreeMap<String, GroupRefMeta>,
}

impl Default for SourceProfile {
    fn default() -> Self {
        Self {
            format: String::new(),
            version: 0,
            exported_at: 0,
            app_version: String::new(),
            sources: Vec::new(),
            playlist: None,
            group_refs: BTreeMap::new(),
        }
    }
}

/// 引用分组的显示信息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GroupRefMeta {
    pub name: String,
    pub origin: String,
}

/// 当前配置的全局设置写入目标。源列表不变。
pub(crate) fn apply_global_settings(target: &mut PlaylistCfg, cfg: &PlaylistCfg) {
    target.merge_ttl_secs = cfg.merge_ttl_secs.clamp(30, 86_400);
    target.merge_position = cfg.merge_position.clone();
    target.global_exclude = cfg.global_exclude.clone();
    target.name_rules = cfg.name_rules.clone();
    target.group_matches = cfg.group_matches.clone();
    target.sync_enabled = cfg.sync_enabled;
    target.sync_schedule = cfg.sync_schedule.clone();
    target.sync_interval_secs = cfg.sync_interval_secs;
    target.sync_daily_times = cfg.sync_daily_times.clone();
    target.sync_allow_empty = cfg.sync_allow_empty;
    target.sync_warn_removal_ratio = cfg.sync_warn_removal_ratio;
    target.sync_max_channels = cfg.sync_max_channels;
    target.sync_total_warn = cfg.sync_total_warn;
    target.sync_concurrency = cfg.sync_concurrency;
    target.sync_fetch_timeout_secs = cfg.sync_fetch_timeout_secs;
}

/// 导出配置档案。`ids` 为空时导出全部源。
pub fn export(config: &Config, ids: Option<&[String]>) -> Result<SourceProfile, String> {
    let sources = match ids {
        None => config.playlist.sources.clone(),
        Some(ids) => {
            let mut seen = BTreeSet::new();
            let mut selected = Vec::with_capacity(ids.len());
            for id in ids {
                if !seen.insert(id.clone()) {
                    continue;
                }
                let Some(source) = config
                    .playlist
                    .sources
                    .iter()
                    .find(|source| &source.id == id)
                else {
                    return Err(format!("订阅源不存在: {id}"));
                };
                selected.push(source.clone());
            }
            selected
        }
    };
    let mut playlist = config.playlist.clone();
    playlist.sources.clear();
    let group_refs = collect_ref_metadata(config, &sources, &playlist);
    Ok(SourceProfile {
        format: FORMAT.to_string(),
        version: VERSION,
        exported_at: crate::schedule::now_epoch() as u64,
        app_version: crate::VERSION.to_string(),
        sources,
        playlist: Some(playlist),
        group_refs,
    })
}

/// 收集引用分组的显示信息。只写导出侧存在的分组。
fn collect_ref_metadata(
    config: &Config,
    sources: &[PlaylistSource],
    playlist: &PlaylistCfg,
) -> BTreeMap<String, GroupRefMeta> {
    let mut ids = BTreeSet::new();
    for source in sources {
        for value in source.merge_into.values() {
            let id = value.trim();
            if !id.is_empty() {
                ids.insert(id.to_string());
            }
        }
        for item in source.channel_overrides.values() {
            if let Some(target) = &item.target_group {
                if target.mode.trim().eq_ignore_ascii_case("existing") {
                    let id = target.value.trim();
                    if !id.is_empty() {
                        ids.insert(id.to_string());
                    }
                }
            }
        }
    }
    for rule in &playlist.group_matches {
        if !rule.enabled {
            continue;
        }
        let id = rule.target_group.trim();
        if !id.is_empty() {
            ids.insert(id.to_string());
        }
    }
    ids.into_iter()
        .filter_map(|id| {
            config
                .groups
                .iter()
                .find(|group| group.id == id)
                .map(|group| {
                    (
                        id,
                        GroupRefMeta {
                            name: group.name.clone(),
                            origin: group.origin.clone(),
                        },
                    )
                })
        })
        .collect()
}

/// 解析并校验上传的档案 JSON。
pub fn parse_and_validate(config: &Config, value: &Value) -> Result<SourceProfile, String> {
    let mut profile: SourceProfile = serde_json::from_value(value.clone())
        .map_err(|error| format!("配置档案格式错误：{error}"))?;
    if profile.format != FORMAT {
        return Err(if profile.format.trim().is_empty() {
            "不是订阅源配置档案：缺少 format".to_string()
        } else {
            format!("不是订阅源配置档案：format={}", profile.format)
        });
    }
    if profile.version == 0 {
        return Err("配置档案缺少 version".to_string());
    }
    if profile.version != VERSION {
        return Err(format!(
            "配置档案版本 {} 不受支持（当前支持 {VERSION}）",
            profile.version
        ));
    }
    if let Some(playlist) = &mut profile.playlist {
        if !playlist.sources.is_empty() {
            return Err("配置档案的 playlist 不应包含 sources".to_string());
        }
        // 归一规则与时间列表，使预检与导入规划看到同一份数据。
        for rule in &mut playlist.group_matches {
            rule.normalize();
        }
        for rule in &mut playlist.name_rules {
            rule.normalize();
        }
        playlist.sync_daily_times = crate::config::model::normalize_daily_times(std::mem::take(
            &mut playlist.sync_daily_times,
        ));
        playlist.merge_ttl_secs = playlist.merge_ttl_secs.clamp(30, 86_400);
    }
    for source in &mut profile.sources {
        source.normalize();
        source.name = source.name.trim().to_string();
        source.url = source.url.trim().to_string();
        if source.enabled
            && !(source.url.starts_with("http://") || source.url.starts_with("https://"))
        {
            let label = if source.name.is_empty() {
                source.id.as_str()
            } else {
                source.name.as_str()
            };
            return Err(format!("源 {label} 的 url 必须是 HTTP(S)"));
        }
    }
    let mut ids = BTreeSet::new();
    for source in &profile.sources {
        if !source.id.is_empty() && !ids.insert(source.id.clone()) {
            return Err(format!("档案内订阅源 id 重复: {}", source.id));
        }
    }
    // 以当前配置为底校验：先套用档案全局设置，再放入档案源。
    // 清空本机分组与频道：跳过决策下它们保持原样，跨配置的质量有效值
    // 由导入阶段的候选配置校验判定。
    let mut candidate = config.clone();
    candidate.groups.clear();
    if let Some(playlist) = &profile.playlist {
        apply_global_settings(&mut candidate.playlist, playlist);
    }
    candidate.playlist.sources = profile
        .sources
        .iter()
        .map(|source| {
            let mut copy = source.clone();
            if copy.id.trim().is_empty() {
                copy.id = uuid::Uuid::new_v4().to_string();
            }
            copy
        })
        .collect();
    candidate.normalize();
    crate::config::validate(&candidate).map_err(|error| format!("配置档案校验失败：{error:#}"))?;
    Ok(profile)
}

/// 预检响应。
#[derive(Debug, Clone, Serialize)]
pub struct InspectReport {
    pub format: String,
    pub version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exported_at: Option<u64>,
    pub sources: Vec<InspectSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<InspectProfile>,
    pub group_refs: Vec<InspectGroupRef>,
    pub missing_source_refs: Vec<MissingSourceRef>,
}

/// 预检里的一个源。
#[derive(Debug, Clone, Serialize)]
pub struct InspectSource {
    pub index: usize,
    pub id: String,
    pub name: String,
    pub url: String,
    pub mode: String,
    pub enabled: bool,
    pub conflict: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existing: Option<InspectExisting>,
}

/// 预检里的本机同名源。
#[derive(Debug, Clone, Serialize)]
pub struct InspectExisting {
    pub id: String,
    pub name: String,
    pub mode: String,
    pub enabled: bool,
    pub channels: usize,
    pub leaves_sync: bool,
    pub keep_content_required: bool,
}

/// 预检里的全局设置摘要。
#[derive(Debug, Clone, Serialize)]
pub struct InspectProfile {
    pub name_rules: usize,
    pub group_matches: usize,
    pub global_exclude: usize,
    pub sync_enabled: bool,
    pub sync_schedule: String,
    pub sync_interval_secs: u64,
    pub sync_daily_times: Vec<String>,
    pub merge_position: String,
    pub merge_ttl_secs: u64,
}

/// 预检里的分组引用。
#[derive(Debug, Clone, Serialize)]
pub struct InspectGroupRef {
    pub group_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle: Option<GroupRefMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local: Option<LocalGroupMeta>,
    pub refs: Vec<GroupRefOwner>,
}

/// 本机分组信息。
#[derive(Debug, Clone, Serialize)]
pub struct LocalGroupMeta {
    pub name: String,
    pub origin: String,
}

/// 一个分组引用的出处。
#[derive(Debug, Clone, Serialize)]
pub struct GroupRefOwner {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    pub label: String,
}

/// 档案规则引用了未知源。
#[derive(Debug, Clone, Serialize)]
pub struct MissingSourceRef {
    pub rule_id: String,
    pub source_id: String,
}

/// 对比档案与当前配置。
pub fn inspect(config: &Config, profile: &SourceProfile) -> InspectReport {
    let sources = profile
        .sources
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let existing = if source.id.is_empty() {
                None
            } else {
                config
                    .playlist
                    .sources
                    .iter()
                    .find(|item| item.id == source.id)
            };
            let existing = existing.map(|item| {
                let channels = subscription::content_count(config, &item.id);
                let leaves_sync = item.mode == "sync" && source.mode != "sync";
                InspectExisting {
                    id: item.id.clone(),
                    name: item.name.clone(),
                    mode: item.mode.clone(),
                    enabled: item.enabled,
                    channels,
                    leaves_sync,
                    keep_content_required: leaves_sync && channels > 0,
                }
            });
            InspectSource {
                index,
                id: source.id.clone(),
                name: source.name.clone(),
                url: source.url.clone(),
                mode: source.mode.clone(),
                enabled: source.enabled,
                conflict: existing.is_some(),
                existing,
            }
        })
        .collect();

    let profile_info = profile.playlist.as_ref().map(|playlist| InspectProfile {
        name_rules: playlist.name_rules.len(),
        group_matches: playlist.group_matches.len(),
        global_exclude: playlist.global_exclude.len(),
        sync_enabled: playlist.sync_enabled,
        sync_schedule: playlist.sync_schedule.clone(),
        sync_interval_secs: playlist.sync_interval_secs,
        sync_daily_times: playlist.sync_daily_times.clone(),
        merge_position: playlist.merge_position.clone(),
        merge_ttl_secs: playlist.merge_ttl_secs,
    });

    let mut owners: BTreeMap<String, Vec<GroupRefOwner>> = BTreeMap::new();
    for source in &profile.sources {
        for (upstream, value) in &source.merge_into {
            let id = value.trim();
            if id.is_empty() {
                continue;
            }
            owners
                .entry(id.to_string())
                .or_default()
                .push(GroupRefOwner {
                    kind: "merge_into".into(),
                    source_id: Some(source.id.clone()),
                    source_name: Some(source.name.clone()),
                    rule_id: None,
                    label: upstream.clone(),
                });
        }
        for (key, item) in &source.channel_overrides {
            let Some(target) = &item.target_group else {
                continue;
            };
            if !target.mode.trim().eq_ignore_ascii_case("existing") {
                continue;
            }
            let id = target.value.trim();
            if id.is_empty() {
                continue;
            }
            owners
                .entry(id.to_string())
                .or_default()
                .push(GroupRefOwner {
                    kind: "channel_target".into(),
                    source_id: Some(source.id.clone()),
                    source_name: Some(source.name.clone()),
                    rule_id: None,
                    label: key.clone(),
                });
        }
    }
    if let Some(playlist) = &profile.playlist {
        for rule in &playlist.group_matches {
            if !rule.enabled {
                continue;
            }
            let id = rule.target_group.trim();
            if id.is_empty() {
                continue;
            }
            owners
                .entry(id.to_string())
                .or_default()
                .push(GroupRefOwner {
                    kind: "group_match".into(),
                    source_id: None,
                    source_name: None,
                    rule_id: Some(rule.id.clone()),
                    label: rule.id.clone(),
                });
        }
    }
    let group_refs = owners
        .into_iter()
        .map(|(group_id, refs)| {
            let bundle = profile.group_refs.get(&group_id).cloned();
            let local = config
                .groups
                .iter()
                .find(|group| group.id == group_id)
                .map(local_group_meta);
            InspectGroupRef {
                group_id,
                bundle,
                local,
                refs,
            }
        })
        .collect();

    let mut missing_source_refs = Vec::new();
    if let Some(playlist) = &profile.playlist {
        let bundle_ids: BTreeSet<&str> = profile
            .sources
            .iter()
            .map(|source| source.id.as_str())
            .filter(|id| !id.is_empty())
            .collect();
        for rule in &playlist.group_matches {
            if !rule.enabled || rule.source_scope != "selected" {
                continue;
            }
            for source_id in &rule.sources {
                let known = bundle_ids.contains(source_id.as_str())
                    || config
                        .playlist
                        .sources
                        .iter()
                        .any(|source| &source.id == source_id);
                if !known {
                    missing_source_refs.push(MissingSourceRef {
                        rule_id: rule.id.clone(),
                        source_id: source_id.clone(),
                    });
                }
            }
        }
    }

    InspectReport {
        format: profile.format.clone(),
        version: profile.version,
        app_version: (!profile.app_version.is_empty()).then(|| profile.app_version.clone()),
        exported_at: (profile.exported_at > 0).then_some(profile.exported_at),
        sources,
        profile: profile_info,
        group_refs,
        missing_source_refs,
    }
}

fn local_group_meta(group: &Group) -> LocalGroupMeta {
    LocalGroupMeta {
        name: group.name.clone(),
        origin: group.origin.clone(),
    }
}

/// 导入时一个源的冲突处理动作。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum DecisionAction {
    #[default]
    Create,
    Skip,
    Overwrite,
    NewId,
}

/// 一个源的导入决策。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceDecision {
    pub action: DecisionAction,
    pub keep_content: bool,
}

impl Default for SourceDecision {
    fn default() -> Self {
        Self {
            action: DecisionAction::Create,
            keep_content: true,
        }
    }
}

/// 导入请求。
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct ImportRequest {
    pub profile: Option<Value>,
    pub decisions: Vec<SourceDecision>,
    pub apply_profile: Option<bool>,
    pub group_map: BTreeMap<String, String>,
}

/// 规划错误。冲突返回 409，其它返回 400。
#[derive(Debug)]
pub enum PlanError {
    BadRequest(String),
    Conflict(String),
}

/// 一个源的导入操作。
#[derive(Debug, Clone)]
pub enum ImportOp {
    Skip {
        index: usize,
        id: String,
    },
    Create {
        index: usize,
        source: PlaylistSource,
    },
    Overwrite {
        index: usize,
        id: String,
        source: PlaylistSource,
        keep_content: bool,
    },
}

/// 新 ID 映射。
#[derive(Debug, Clone, Serialize)]
pub struct RemappedSource {
    pub old_id: String,
    pub new_id: String,
    pub name: String,
}

/// 导入计划。
#[derive(Debug, Clone)]
pub struct ImportPlan {
    pub operations: Vec<ImportOp>,
    /// 要应用的全局设置（已重映射源 id、映射分组、停用无效规则）。
    pub profile: Option<PlaylistCfg>,
    pub disabled_rules: Vec<String>,
    pub remapped: Vec<RemappedSource>,
    pub mapped_groups: usize,
}

/// 由档案与决策生成导入计划。纯计算，不改当前配置。
pub fn plan_import(
    config: &Config,
    profile: &SourceProfile,
    request: &ImportRequest,
) -> Result<ImportPlan, PlanError> {
    let decisions = if request.decisions.is_empty() {
        vec![SourceDecision::default(); profile.sources.len()]
    } else if request.decisions.len() == profile.sources.len() {
        request.decisions.clone()
    } else {
        return Err(PlanError::BadRequest(format!(
            "导入决策数量与源数量不匹配：{} 条决策，{} 个源",
            request.decisions.len(),
            profile.sources.len()
        )));
    };
    let local_ids: BTreeSet<&str> = config
        .playlist
        .sources
        .iter()
        .map(|source| source.id.as_str())
        .collect();
    let local_groups: BTreeMap<&str, &Group> = config
        .groups
        .iter()
        .map(|group| (group.id.as_str(), group))
        .collect();
    let mut group_map: BTreeMap<String, String> = BTreeMap::new();
    for (old, new) in &request.group_map {
        let old = old.trim();
        let new = new.trim();
        if old.is_empty() {
            return Err(PlanError::BadRequest("分组映射的旧 id 不能为空".into()));
        }
        if new.is_empty() {
            return Err(PlanError::BadRequest(format!(
                "分组映射的目标不能为空：{old}"
            )));
        }
        if !local_groups.contains_key(new) {
            return Err(PlanError::BadRequest(format!(
                "映射的目标分组不存在：{new}"
            )));
        }
        group_map.insert(old.to_string(), new.to_string());
    }

    let mut operations = Vec::with_capacity(profile.sources.len());
    let mut remapped = Vec::new();
    let mut remap_ids: BTreeMap<String, String> = BTreeMap::new();
    let mut used_mappings: BTreeSet<String> = BTreeSet::new();

    for (index, source) in profile.sources.iter().enumerate() {
        let decision = &decisions[index];
        let mut next = source.clone();
        match decision.action {
            DecisionAction::Skip => {
                operations.push(ImportOp::Skip {
                    index,
                    id: source.id.clone(),
                });
                continue;
            }
            DecisionAction::Create => {
                if next.id.trim().is_empty() {
                    next.id = uuid::Uuid::new_v4().to_string();
                } else if local_ids.contains(next.id.as_str()) {
                    return Err(PlanError::Conflict(format!(
                        "订阅源 id 冲突：{}，请重新检查",
                        next.id
                    )));
                }
            }
            DecisionAction::Overwrite => {
                if next.id.trim().is_empty() || !local_ids.contains(next.id.as_str()) {
                    return Err(PlanError::Conflict(format!(
                        "订阅源不存在：{}，请重新检查",
                        next.id
                    )));
                }
            }
            DecisionAction::NewId => {
                let old = next.id.clone();
                let new_id = uuid::Uuid::new_v4().to_string();
                next.id = new_id.clone();
                if !old.trim().is_empty() {
                    remap_ids.insert(old.clone(), new_id.clone());
                    remapped.push(RemappedSource {
                        old_id: old,
                        new_id,
                        name: source.name.clone(),
                    });
                }
            }
        }
        for value in next.merge_into.values_mut() {
            let key = value.trim().to_string();
            if let Some(mapped) = group_map.get(&key) {
                *value = mapped.clone();
                used_mappings.insert(key);
            }
        }
        for item in next.channel_overrides.values_mut() {
            let Some(target) = &mut item.target_group else {
                continue;
            };
            if !target.mode.trim().eq_ignore_ascii_case("existing") {
                continue;
            }
            let key = target.value.trim().to_string();
            if let Some(mapped) = group_map.get(&key) {
                target.value = mapped.clone();
                used_mappings.insert(key);
            }
        }
        match decision.action {
            DecisionAction::Overwrite => operations.push(ImportOp::Overwrite {
                index,
                id: next.id.clone(),
                source: next,
                keep_content: decision.keep_content,
            }),
            _ => operations.push(ImportOp::Create {
                index,
                source: next,
            }),
        }
    }

    let apply_profile = request.apply_profile.unwrap_or(true);
    let mut prepared = None;
    let mut disabled_rules = Vec::new();
    if apply_profile {
        if let Some(playlist) = &profile.playlist {
            let mut next = playlist.clone();
            next.sources.clear();
            for rule in &mut next.group_matches {
                rule.normalize();
                let mut rewritten = Vec::new();
                for source_id in &rule.sources {
                    let mapped = remap_ids
                        .get(source_id)
                        .cloned()
                        .unwrap_or_else(|| source_id.clone());
                    if !rewritten.contains(&mapped) {
                        rewritten.push(mapped);
                    }
                }
                rule.sources = rewritten;
                let old_target = rule.target_group.trim().to_string();
                if let Some(mapped) = group_map.get(&old_target) {
                    rule.target_group = mapped.clone();
                    used_mappings.insert(old_target);
                }
                let valid = local_groups
                    .get(rule.target_group.as_str())
                    .is_some_and(|group| group.origin != "sync");
                if !valid {
                    if rule.enabled {
                        disabled_rules.push(rule.id.clone());
                    }
                    rule.enabled = false;
                }
            }
            prepared = Some(next);
        }
    }

    Ok(ImportPlan {
        operations,
        profile: prepared,
        disabled_rules,
        remapped,
        mapped_groups: used_mappings.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::{ChannelGroupTarget, ChannelOverride, GroupMatchRule, NameRule};

    fn base_config() -> Config {
        let mut config = Config::default();
        config.groups.push(Group {
            id: "g1".into(),
            name: "央视".into(),
            ..Group::default()
        });
        config.groups.push(Group {
            id: "gs".into(),
            name: "托管组".into(),
            origin: "sync".into(),
            source_id: "sx".into(),
            ..Group::default()
        });
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            name: "源一".into(),
            url: "http://up/a.m3u".into(),
            ..PlaylistSource::default()
        });
        config
    }

    fn base_profile() -> SourceProfile {
        SourceProfile {
            format: FORMAT.into(),
            version: VERSION,
            sources: vec![PlaylistSource {
                id: "s2".into(),
                name: "源二".into(),
                url: "http://up/b.m3u".into(),
                mode: "sync".into(),
                ..PlaylistSource::default()
            }],
            playlist: Some(PlaylistCfg::default()),
            ..SourceProfile::default()
        }
    }

    #[test]
    fn export_roundtrips_sources_and_globals() {
        let mut config = base_config();
        config
            .playlist
            .name_rules
            .push(NameRule::single("literal", "旧", "新"));
        config.playlist.sources[0]
            .merge_into
            .insert("组".into(), "g1".into());
        let profile = export(&config, Some(&["s1".to_string()])).expect("导出");
        assert_eq!(profile.format, FORMAT);
        assert_eq!(profile.sources.len(), 1);
        assert_eq!(profile.playlist.as_ref().unwrap().name_rules.len(), 1);
        assert!(profile.playlist.as_ref().unwrap().sources.is_empty());
        assert_eq!(profile.group_refs.get("g1").unwrap().name, "央视");
        let value = serde_json::to_value(&profile).expect("序列化");
        let parsed = parse_and_validate(&config, &value).expect("解析");
        assert_eq!(parsed.sources[0].id, "s1");
    }

    #[test]
    fn export_unknown_id_fails() {
        let config = base_config();
        let error = export(&config, Some(&["missing".into()])).expect_err("应失败");
        assert!(error.contains("missing"), "{error}");
    }

    #[test]
    fn parse_rejects_bad_format_and_version() {
        let config = base_config();
        let mut value = serde_json::to_value(base_profile()).expect("序列化");
        value["format"] = serde_json::json!("other");
        assert!(parse_and_validate(&config, &value).is_err());
        value["format"] = serde_json::json!(FORMAT);
        value["version"] = serde_json::json!(2);
        let error = parse_and_validate(&config, &value).expect_err("应拒绝");
        assert!(error.contains("版本"), "{error}");
    }

    #[test]
    fn parse_rejects_profile_sources_and_duplicate_ids() {
        let config = base_config();
        let mut value = serde_json::to_value(base_profile()).expect("序列化");
        value["playlist"]["sources"] = serde_json::json!([{"id":"x","url":"http://up/x"}]);
        assert!(parse_and_validate(&config, &value).is_err());
        let mut value = serde_json::to_value(base_profile()).expect("序列化");
        let source = value["sources"][0].clone();
        value["sources"] = serde_json::json!([source.clone(), source]);
        let error = parse_and_validate(&config, &value).expect_err("应拒绝");
        assert!(error.contains("重复"), "{error}");
    }

    #[test]
    fn inspect_reports_conflicts_and_group_refs() {
        let config = base_config();
        let mut profile = base_profile();
        profile.sources[0].id = "s1".into();
        profile.sources[0]
            .merge_into
            .insert("组".into(), "missing-group".into());
        profile.group_refs.insert(
            "missing-group".into(),
            GroupRefMeta {
                name: "远端组".into(),
                origin: "manual".into(),
            },
        );
        profile
            .playlist
            .as_mut()
            .unwrap()
            .group_matches
            .push(GroupMatchRule {
                id: "r1".into(),
                target_group: "g1".into(),
                include: vec!["*".into()],
                ..GroupMatchRule::default()
            });
        let report = inspect(&config, &profile);
        assert!(report.sources[0].conflict);
        assert_eq!(report.sources[0].existing.as_ref().unwrap().id, "s1");
        let refs = &report.group_refs;
        assert!(refs.iter().any(|item| item.group_id == "missing-group"
            && item.bundle.as_ref().unwrap().name == "远端组"
            && item.local.is_none()));
        assert!(refs
            .iter()
            .any(|item| item.group_id == "g1" && item.local.is_some()));
    }

    #[test]
    fn plan_skips_overwrites_and_creates_new_ids() {
        let config = base_config();
        let mut profile = base_profile();
        profile.sources[0].id = "s1".into();
        let request = ImportRequest {
            decisions: vec![SourceDecision {
                action: DecisionAction::Skip,
                ..SourceDecision::default()
            }],
            ..ImportRequest::default()
        };
        let plan = plan_import(&config, &profile, &request).expect("计划");
        assert!(matches!(plan.operations[0], ImportOp::Skip { .. }));

        let request = ImportRequest {
            decisions: vec![SourceDecision {
                action: DecisionAction::Overwrite,
                keep_content: false,
            }],
            ..ImportRequest::default()
        };
        let plan = plan_import(&config, &profile, &request).expect("计划");
        assert!(matches!(
            plan.operations[0],
            ImportOp::Overwrite {
                keep_content: false,
                ..
            }
        ));

        let request = ImportRequest {
            decisions: vec![SourceDecision {
                action: DecisionAction::NewId,
                ..SourceDecision::default()
            }],
            ..ImportRequest::default()
        };
        let plan = plan_import(&config, &profile, &request).expect("计划");
        assert_eq!(plan.remapped[0].old_id, "s1");
        assert!(matches!(plan.operations[0], ImportOp::Create { .. }));
    }

    #[test]
    fn plan_conflict_create_is_rejected() {
        let config = base_config();
        let mut profile = base_profile();
        profile.sources[0].id = "s1".into();
        let request = ImportRequest::default();
        let error = plan_import(&config, &profile, &request).expect_err("应冲突");
        assert!(matches!(error, PlanError::Conflict(_)));
    }

    #[test]
    fn plan_maps_group_and_disables_invalid_rules() {
        let config = base_config();
        let mut profile = base_profile();
        profile.playlist.as_mut().unwrap().group_matches = vec![
            GroupMatchRule {
                id: "r1".into(),
                target_group: "old".into(),
                include: vec!["*".into()],
                ..GroupMatchRule::default()
            },
            GroupMatchRule {
                id: "r2".into(),
                target_group: "gs".into(),
                include: vec!["*".into()],
                ..GroupMatchRule::default()
            },
        ];
        let request = ImportRequest {
            group_map: BTreeMap::from([("old".to_string(), "g1".to_string())]),
            ..ImportRequest::default()
        };
        let plan = plan_import(&config, &profile, &request).expect("计划");
        let prepared = plan.profile.expect("全局配置");
        let first = &prepared.group_matches[0];
        assert_eq!(first.target_group, "g1");
        assert!(first.enabled);
        let second = &prepared.group_matches[1];
        assert!(!second.enabled, "同步分组不能作为规则目标");
        assert_eq!(plan.disabled_rules, vec!["r2".to_string()]);
        assert_eq!(plan.mapped_groups, 1);
    }

    #[test]
    fn plan_remaps_rule_sources_for_new_ids() {
        let config = base_config();
        let mut profile = base_profile();
        profile.sources[0].id = "s1".into();
        profile.playlist.as_mut().unwrap().group_matches = vec![GroupMatchRule {
            id: "r1".into(),
            source_scope: "selected".into(),
            sources: vec!["s1".into(), "other".into()],
            target_group: "g1".into(),
            include: vec!["*".into()],
            ..GroupMatchRule::default()
        }];
        let request = ImportRequest {
            decisions: vec![SourceDecision {
                action: DecisionAction::NewId,
                ..SourceDecision::default()
            }],
            ..ImportRequest::default()
        };
        let plan = plan_import(&config, &profile, &request).expect("计划");
        let new_id = plan.remapped[0].new_id.clone();
        let rule = &plan.profile.unwrap().group_matches[0];
        assert_eq!(rule.sources, vec![new_id, "other".to_string()]);
    }

    #[test]
    fn plan_validates_group_map_target() {
        let config = base_config();
        let profile = base_profile();
        let request = ImportRequest {
            group_map: BTreeMap::from([("old".to_string(), "missing".to_string())]),
            ..ImportRequest::default()
        };
        let error = plan_import(&config, &profile, &request).expect_err("应失败");
        assert!(matches!(error, PlanError::BadRequest(_)));
    }

    #[test]
    fn plan_applies_group_map_to_source_references() {
        let config = base_config();
        let mut profile = base_profile();
        let source = &mut profile.sources[0];
        source.merge_into.insert("组".into(), "old".into());
        source.channel_overrides.insert(
            "name:组\u{1f}频道#abcd1234".into(),
            ChannelOverride {
                tvg_id: "t".into(),
                name: "频道".into(),
                group: "组".into(),
                url_hash: "a".repeat(64),
                new_name: Some("新名".into()),
                target_group: Some(ChannelGroupTarget {
                    mode: "existing".into(),
                    value: "old".into(),
                }),
                ..ChannelOverride::default()
            },
        );
        // 补一个动作，满足覆盖项至少一项有效字段的校验。
        profile.sources[0]
            .channel_overrides
            .get_mut("name:组\u{1f}频道#abcd1234")
            .unwrap()
            .action = "keep".into();
        let request = ImportRequest {
            group_map: BTreeMap::from([("old".to_string(), "g1".to_string())]),
            ..ImportRequest::default()
        };
        let plan = plan_import(&config, &profile, &request).expect("计划");
        let ImportOp::Create { source, .. } = &plan.operations[0] else {
            panic!("应为新增");
        };
        assert_eq!(source.merge_into.get("组").map(String::as_str), Some("g1"));
        let item = source
            .channel_overrides
            .get("name:组\u{1f}频道#abcd1234")
            .expect("覆盖");
        assert_eq!(
            item.target_group
                .as_ref()
                .map(|target| target.value.as_str()),
            Some("g1")
        );
    }

    #[test]
    fn parse_normalizes_profile_playlist_rules_before_inspect() {
        let config = base_config();
        let mut value = serde_json::to_value(base_profile()).expect("序列化");
        value["playlist"]["group_matches"] = serde_json::json!([{
            "id": " r1 ",
            "enabled": true,
            "source_scope": " selected ",
            "sources": [" s1 ", " ghost "],
            "target_group": " g1 ",
            "include": ["*"]
        }]);
        let parsed = parse_and_validate(&config, &value).expect("解析");
        let rule = &parsed.playlist.as_ref().unwrap().group_matches[0];
        assert_eq!(rule.id, "r1");
        assert_eq!(rule.source_scope, "selected");
        assert_eq!(rule.sources, vec!["s1".to_string(), "ghost".to_string()]);
        assert_eq!(rule.target_group, "g1");
        let report = inspect(&config, &parsed);
        assert_eq!(report.missing_source_refs.len(), 1);
        assert_eq!(report.missing_source_refs[0].source_id, "ghost");
        assert!(report.group_refs.iter().any(|item| item.group_id == "g1"
            && item
                .refs
                .iter()
                .any(|owner| owner.rule_id.as_deref() == Some("r1"))));
    }

    #[test]
    fn inspect_ignores_disabled_rules_for_missing_source_refs() {
        let config = base_config();
        let mut profile = base_profile();
        profile.playlist.as_mut().unwrap().group_matches = vec![GroupMatchRule {
            id: "r1".into(),
            enabled: false,
            source_scope: "selected".into(),
            sources: vec!["gone".into()],
            target_group: "g1".into(),
            include: vec!["*".into()],
            ..GroupMatchRule::default()
        }];
        let report = inspect(&config, &profile);
        assert!(
            report.missing_source_refs.is_empty(),
            "停用规则不参与匹配，不应提示未知源"
        );
        profile.playlist.as_mut().unwrap().group_matches[0].enabled = true;
        let report = inspect(&config, &profile);
        assert_eq!(report.missing_source_refs.len(), 1);
        assert_eq!(report.missing_source_refs[0].source_id, "gone");
    }

    #[test]
    fn parse_ignores_local_channel_quality_cross_check() {
        use crate::config::model::{Channel, QualityOverride};

        let mut config = base_config();
        config.groups[0].channels.push(Channel {
            id: "c1".into(),
            name: "频道".into(),
            url: "http://up/c1.m3u8".into(),
            source_id: "s1".into(),
            quality: Some(QualityOverride {
                max_resolution: Some("1280x720".into()),
                ..QualityOverride::default()
            }),
            ..Channel::default()
        });
        let mut profile = base_profile();
        profile.sources[0].id = "s1".into();
        profile.sources[0].quality = Some(QualityOverride {
            min_resolution: Some("1920x1080".into()),
            ..QualityOverride::default()
        });
        let value = serde_json::to_value(&profile).expect("序列化");
        parse_and_validate(&config, &value).expect("预检不校验档案源与本机频道的有效质量");
    }

    #[test]
    fn parse_rejects_invalid_merge_position() {
        let config = base_config();
        let mut value = serde_json::to_value(base_profile()).expect("序列化");
        value["playlist"]["merge_position"] = serde_json::json!("middle");
        let error = parse_and_validate(&config, &value).expect_err("应拒绝");
        assert!(error.contains("merge_position"), "{error}");
    }
}

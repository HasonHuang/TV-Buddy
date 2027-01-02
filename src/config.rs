//! 配置模型、校验与持久化入口。
//!
//! 存：SQLite 单行 JSON 文档，见 [`store`]。
//! 运行时只认数据库里的 JSON，不读写 TOML。

pub mod model;
pub mod store;

use anyhow::bail;

pub use model::Config;
pub use store::ConfigStore;

/// 每天时间点的上限。
pub(crate) const MAX_DAILY_TIMES: usize = 24;

/// 全量保存时，调用方持有的版本已过期。
#[derive(Debug, thiserror::Error)]
#[error("配置已被更新，当前版本 {0}")]
pub struct StaleRevision(pub u64);

/// 基本校验。只拦会破坏运行的值。
pub fn validate(config: &Config) -> anyhow::Result<()> {
    if config.server.bind.trim().is_empty() {
        bail!("server.bind 不能为空");
    }
    if config.cache.disk_path.trim().is_empty() {
        bail!("cache.disk_path 不能为空");
    }
    if (1..60).contains(&config.cache.gc.max_age_secs) {
        bail!("cache.gc.max_age_secs 必须是 0 或至少 60");
    }
    let window = config.auth.slice_sign_window_secs;
    if !(crate::sign::WINDOW_MIN..=crate::sign::WINDOW_MAX).contains(&window) {
        bail!(
            "auth.slice_sign_window_secs 必须在 {}–{} 之间",
            crate::sign::WINDOW_MIN,
            crate::sign::WINDOW_MAX
        );
    }
    let secret = config.auth.slice_sign_secret.trim();
    if !secret.is_empty()
        && (secret.len() < 32
            || secret.len() > 128
            || !secret.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        bail!("auth.slice_sign_secret 必须是 32–128 位十六进制字符串");
    }
    let mut seen = std::collections::HashSet::new();
    for group in &config.groups {
        if group.id.trim().is_empty() {
            bail!("分组 id 不能为空");
        }
        if !seen.insert(&group.id) {
            bail!("分组 id 重复: {}", group.id);
        }
        let mut chans = std::collections::HashSet::new();
        for channel in &group.channels {
            if !chans.insert(&channel.id) {
                bail!("频道 id 重复: {}/{}", group.id, channel.id);
            }
            validate_channel_mode(group, channel)?;
        }
        validate_group_mode(group)?;
        if group.origin != "manual" && group.origin != "sync" {
            bail!("分组 {} 的 origin 必须是 manual 或 sync", group.id);
        }
        if let Some(view) = &group.sort_view {
            crate::sort_view::validate(view)
                .map_err(|err| anyhow::anyhow!("分组 {} 的排序视图无效：{err}", group.id))?;
        }
        if let Some(policy) = &group.same_name {
            crate::same_name::validate(policy)
                .map_err(|err| anyhow::anyhow!("分组 {} 的同名规则无效：{err}", group.id))?;
        }
    }
    validate_playlist(&config.playlist)?;
    validate_quality(&config.quality)?;
    for source in &config.playlist.sources {
        if let Some(quality) = &source.quality {
            validate_quality_override(quality, &format!("源 {} 的 quality", source.id))?;
        }
    }
    for group in &config.groups {
        if let Some(quality) = &group.quality {
            validate_quality_override(quality, &format!("分组 {} 的 quality", group.id))?;
        }
        for channel in &group.channels {
            if let Some(quality) = &channel.quality {
                validate_quality_override(
                    quality,
                    &format!("频道 {}/{} 的 quality", group.id, channel.id),
                )?;
            }
        }
    }
    for group in &config.groups {
        for channel in &group.channels {
            let rules = crate::quality::rules::effective_rules(config, group, channel);
            if let (Some(min), Some(max)) = (rules.min_resolution_px, rules.max_resolution_px) {
                if min > max {
                    bail!("频道 {}/{} 的有效分辨率下限高于上限", group.id, channel.id);
                }
            }
        }
    }
    Ok(())
}

/// 频道工作模式规则。面板接口与配置校验共用。
pub fn validate_channel_mode(
    group: &crate::config::model::Group,
    channel: &crate::config::model::Channel,
) -> anyhow::Result<()> {
    if let Some(mode) = channel.mode.as_deref() {
        if !crate::config::model::valid_mode(mode) {
            bail!("频道 {}/{} 的 mode 不支持 {mode}", group.id, channel.id);
        }
    }
    Ok(())
}

/// 分组工作模式规则。面板接口与配置校验共用。
pub fn validate_group_mode(group: &crate::config::model::Group) -> anyhow::Result<()> {
    if !crate::config::model::valid_mode(&group.mode) {
        bail!("分组 {} 的 mode 不支持 {}", group.id, group.mode);
    }
    Ok(())
}

fn validate_quality(quality: &crate::config::model::QualityCfg) -> anyhow::Result<()> {
    if !matches!(
        quality.probe_mode.as_str(),
        "reachability" | "playlist" | "speed" | "full"
    ) {
        bail!("quality.probe_mode 不支持 {}", quality.probe_mode);
    }
    if !matches!(quality.schedule.as_str(), "interval" | "cron" | "daily") {
        bail!("quality.schedule 只能是 interval、cron 或 daily");
    }
    if quality.schedule == "daily" {
        if quality.daily_times.is_empty() {
            bail!("quality.daily_times 至少需要一个 HH:MM");
        }
        if !valid_daily_times(&quality.daily_times) {
            bail!("quality.daily_times 必须是 HH:MM，且最多 24 个");
        }
    } else if !quality.daily_times.is_empty() && !valid_daily_times(&quality.daily_times) {
        bail!("quality.daily_times 必须是 HH:MM，且最多 24 个");
    }
    if !(1..=8760).contains(&quality.interval_hours) {
        bail!("quality.interval_hours 必须在 1–8760 之间");
    }
    if crate::cron::parse_cron(&quality.cron).is_err() {
        bail!("quality.cron 不是有效的 5 段表达式");
    }
    if !quality.max_remove_ratio.is_finite()
        || !(0.0..=1.0).contains(&quality.max_remove_ratio)
        || quality.max_remove_ratio == 0.0
    {
        bail!("quality.max_remove_ratio 必须在 (0,1] 之间");
    }
    if !(1..=100_000).contains(&quality.min_remove_count) {
        bail!("quality.min_remove_count 必须在 1–100000 之间");
    }
    if quality.result_retention_days > 3650 {
        bail!("quality.result_retention_days 不能超过 3650");
    }
    if quality.gate_time_budget_secs > 86_400 {
        bail!("quality.gate_time_budget_secs 不能超过 86400");
    }
    if !(1..=32).contains(&quality.concurrency) {
        bail!("quality.concurrency 必须在 1–32 之间");
    }
    if !(1..=32).contains(&quality.worker_count) {
        bail!("quality.worker_count 必须在 1–32 之间");
    }
    if quality.probe_cache_ttl_secs > 600 {
        bail!("quality.probe_cache_ttl_secs 必须在 0–600 之间");
    }
    if !(16..=16_384).contains(&quality.probe_cache_max_entries) {
        bail!("quality.probe_cache_max_entries 必须在 16–16384 之间");
    }
    if !(1..=120).contains(&quality.timeout_secs) {
        bail!("quality.timeout_secs 必须在 1–120 之间");
    }
    if !(1..=120).contains(&quality.speed_timeout_secs) {
        bail!("quality.speed_timeout_secs 必须在 1–120 之间");
    }
    if !(1..=30).contains(&quality.ffprobe_timeout_secs) {
        bail!("quality.ffprobe_timeout_secs 必须在 1–30 之间");
    }
    if !(1..=4).contains(&quality.probe_concurrency) {
        bail!("quality.probe_concurrency 必须在 1–4 之间");
    }
    if !(64..=2048).contains(&quality.ffprobe_sample_kb) {
        bail!("quality.ffprobe_sample_kb 必须在 64–2048 之间");
    }
    if !quality.ffprobe_min_speed_mib.is_finite() || quality.ffprobe_min_speed_mib < 0.0 {
        bail!("quality.ffprobe_min_speed_mib 必须是非负数");
    }
    if !(64..=65_536).contains(&quality.sample_bytes_kb) {
        bail!("quality.sample_bytes_kb 必须在 64–65536 之间");
    }
    if !(0.5..=30.0).contains(&quality.sample_secs) {
        bail!("quality.sample_secs 必须在 0.5–30 之间");
    }
    if !(1..=8).contains(&quality.sample_segments) {
        bail!("quality.sample_segments 必须在 1–8 之间");
    }
    if !(64..=16_384).contains(&quality.max_playlist_kb) {
        bail!("quality.max_playlist_kb 必须在 64–16384 之间");
    }
    if quality.stale_keep_secs > 86_400 {
        bail!("quality.stale_keep_secs 不能超过 86400");
    }
    validate_quality_rules(&quality.rules, "quality.rules")
}

fn validate_quality_rules(
    rules: &crate::config::model::QualityRules,
    label: &str,
) -> anyhow::Result<()> {
    if !rules.min_speed_mib.is_finite() || rules.min_speed_mib < 0.0 {
        bail!("{label}.min_speed_mib 必须是非负数");
    }
    if !rules.fallback_speed_mib.is_finite() || rules.fallback_speed_mib < 0.0 {
        bail!("{label}.fallback_speed_mib 必须是非负数");
    }
    let min = parse_resolution_px(&rules.min_resolution, label)?;
    let max = parse_resolution_px(&rules.max_resolution, label)?;
    if let (Some(min), Some(max)) = (min, max) {
        if min > max {
            bail!("{label}.min_resolution 不能大于 max_resolution");
        }
    }
    for (key, value) in &rules.resolution_speed_map {
        let Some(_) = parse_resolution_px(key, label)? else {
            bail!("{label}.resolution_speed_map 含空分辨率");
        };
        if !value.is_finite() || *value < 0.0 {
            bail!("{label}.resolution_speed_map 的速率必须是非负数");
        }
    }
    Ok(())
}

fn validate_quality_override(
    quality: &crate::config::model::QualityOverride,
    label: &str,
) -> anyhow::Result<()> {
    if let Some(speed) = quality.min_speed_mib {
        if !speed.is_finite() || speed < 0.0 {
            bail!("{label}.min_speed_mib 必须是非负数");
        }
    }
    if let Some(speed) = quality.fallback_speed_mib {
        if !speed.is_finite() || speed < 0.0 {
            bail!("{label}.fallback_speed_mib 必须是非负数");
        }
    }
    let min = match &quality.min_resolution {
        Some(value) => parse_resolution_px(value, label)?,
        None => None,
    };
    let max = match &quality.max_resolution {
        Some(value) => parse_resolution_px(value, label)?,
        None => None,
    };
    if let (Some(min), Some(max)) = (min, max) {
        if min > max {
            bail!("{label}.min_resolution 不能大于 max_resolution");
        }
    }
    if let Some(map) = &quality.resolution_speed_map {
        for (key, value) in map {
            let Some(_) = parse_resolution_px(key, label)? else {
                bail!("{label}.resolution_speed_map 含空分辨率");
            };
            if !value.is_finite() || *value < 0.0 {
                bail!("{label}.resolution_speed_map 的速率必须是非负数");
            }
        }
    }
    if let Some(secs) = quality.stale_keep_secs {
        if secs > 86_400 {
            bail!("{label}.stale_keep_secs 不能超过 86400");
        }
    }
    Ok(())
}

/// 解析 `宽x高`。空字符串返回 `None`。
fn parse_resolution_px(value: &str, label: &str) -> anyhow::Result<Option<u64>> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let Some((width, height)) = value.split_once('x') else {
        bail!("{label} 的分辨率必须是 宽x高");
    };
    let width: u64 = width
        .parse()
        .map_err(|_| anyhow::anyhow!("{label} 的分辨率宽度不合法"))?;
    let height: u64 = height
        .parse()
        .map_err(|_| anyhow::anyhow!("{label} 的分辨率高度不合法"))?;
    if !(1..=99_999).contains(&width) || !(1..=99_999).contains(&height) {
        bail!("{label} 的分辨率超出范围");
    }
    Ok(Some(width * height))
}

/// 校验订阅与同步设置。
///
/// 只拦会破坏运行的值。调度值与抓取参数可以留空，留空表示继承。
/// 全局频道匹配规则的常量。
pub(crate) const MAX_GROUP_MATCH_RULES: usize = 64;
const MAX_GROUP_MATCH_SOURCES: usize = 200;
const MAX_GROUP_MATCH_GROUPS: usize = 200;
const MAX_GROUP_MATCH_GROUP_BYTES: usize = 512;
const MAX_GROUP_MATCH_PER_LIST: usize = 64;
const MAX_GROUP_MATCH_TOTAL: usize = 2000;
const MAX_GROUP_MATCH_PATTERN_BYTES: usize = 256;
const MAX_GROUP_MATCH_ID_CHARS: usize = 64;

/// 全局频道匹配规则的结构错误。带规则与字段定位。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GroupMatchIssue {
    pub code: &'static str,
    pub message: String,
    pub rule_index: Option<usize>,
    pub field: Option<&'static str>,
    pub pattern_index: Option<usize>,
}

impl GroupMatchIssue {
    pub fn to_json(&self) -> serde_json::Value {
        let mut body = serde_json::json!({
            "error": self.message,
            "code": self.code,
        });
        if let Some(index) = self.rule_index {
            body["rule_index"] = serde_json::json!(index);
        }
        if let Some(field) = self.field {
            body["field"] = serde_json::json!(field);
        }
        if let Some(index) = self.pattern_index {
            body["pattern_index"] = serde_json::json!(index);
        }
        body
    }
}

/// 校验原始输入的字段、模式与配额，在归一前去重前拒绝超限输入。
pub(crate) fn validate_group_matches_elements(
    rules: &[crate::config::model::GroupMatchRule],
) -> Result<(), GroupMatchIssue> {
    validate_group_matches_inner(rules, true)
}

/// 校验全局频道匹配规则的结构与配额并返回定位信息。不校验引用存在性。
pub(crate) fn validate_group_matches_detailed(
    rules: &[crate::config::model::GroupMatchRule],
) -> Result<(), GroupMatchIssue> {
    validate_group_matches_inner(rules, true)
}

fn validate_group_matches_inner(
    rules: &[crate::config::model::GroupMatchRule],
    check_quota: bool,
) -> Result<(), GroupMatchIssue> {
    let err = |code: &'static str, message: String| GroupMatchIssue {
        code,
        message,
        rule_index: None,
        field: None,
        pattern_index: None,
    };
    if check_quota && rules.len() > MAX_GROUP_MATCH_RULES {
        return Err(err(
            "group_match_invalid",
            format!("全局频道匹配规则超过 {MAX_GROUP_MATCH_RULES} 条"),
        ));
    }
    let mut ids = std::collections::HashSet::new();
    let mut total_patterns = 0usize;
    for (index, rule) in rules.iter().enumerate() {
        let label = format!("第 {} 条规则", index + 1);
        let rule_err = |code: &'static str,
                        message: String,
                        field: &'static str,
                        pattern_index: Option<usize>| GroupMatchIssue {
            code,
            message,
            rule_index: Some(index),
            field: Some(field),
            pattern_index,
        };
        if rule.id.is_empty()
            || rule.id.len() > MAX_GROUP_MATCH_ID_CHARS
            || !rule
                .id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        {
            return Err(rule_err(
                "group_match_invalid",
                format!("{label}的 id 不合法"),
                "id",
                None,
            ));
        }
        if !ids.insert(&rule.id) {
            return Err(rule_err(
                "group_match_invalid",
                format!("{label}的 id 重复：{}", rule.id),
                "id",
                None,
            ));
        }
        if rule.source_scope != "all" && rule.source_scope != "selected" {
            return Err(rule_err(
                "group_match_invalid",
                format!("{label}的 source_scope 只能是 all 或 selected"),
                "source_scope",
                None,
            ));
        }
        if rule.sources.len() > MAX_GROUP_MATCH_SOURCES {
            return Err(rule_err(
                "group_match_invalid",
                format!("{label}的源超过 {MAX_GROUP_MATCH_SOURCES} 个"),
                "sources",
                None,
            ));
        }
        for source_id in &rule.sources {
            if source_id.trim().is_empty()
                || source_id.trim().len() > 128
                || source_id.chars().any(char::is_control)
            {
                return Err(rule_err(
                    "group_match_invalid",
                    format!("{label}的源 id 不合法"),
                    "sources",
                    None,
                ));
            }
        }
        if rule.groups.len() > MAX_GROUP_MATCH_GROUPS {
            return Err(rule_err(
                "group_match_invalid",
                format!("{label}的上游分组超过 {MAX_GROUP_MATCH_GROUPS} 个"),
                "groups",
                None,
            ));
        }
        for group in &rule.groups {
            let group = group.trim();
            if group.is_empty() {
                return Err(rule_err(
                    "group_match_invalid",
                    format!("{label}的上游分组不能为空"),
                    "groups",
                    None,
                ));
            }
            if group.len() > MAX_GROUP_MATCH_GROUP_BYTES {
                return Err(rule_err(
                    "group_match_invalid",
                    format!("{label}的上游分组超过 {MAX_GROUP_MATCH_GROUP_BYTES} 字节"),
                    "groups",
                    None,
                ));
            }
            if group.chars().any(char::is_control) {
                return Err(rule_err(
                    "group_match_invalid",
                    format!("{label}的上游分组包含控制字符"),
                    "groups",
                    None,
                ));
            }
        }
        if rule.target_group.trim().is_empty() {
            return Err(rule_err(
                "group_match_invalid",
                format!("{label}的目标分组不能为空"),
                "target_group",
                None,
            ));
        }
        if rule.target_group.trim().len() > 512 || rule.target_group.chars().any(char::is_control) {
            return Err(rule_err(
                "group_match_invalid",
                format!("{label}的目标分组超过 512 字节或包含控制字符"),
                "target_group",
                None,
            ));
        }
        if rule.include.is_empty() {
            return Err(rule_err(
                "group_match_invalid",
                format!("{label}至少需要一条匹配模式"),
                "include",
                None,
            ));
        }
        if check_quota
            && (rule.include.len() > MAX_GROUP_MATCH_PER_LIST
                || rule.exclude.len() > MAX_GROUP_MATCH_PER_LIST)
        {
            return Err(rule_err(
                "group_match_invalid",
                format!("{label}的匹配模式超过 {MAX_GROUP_MATCH_PER_LIST} 条"),
                if rule.include.len() > MAX_GROUP_MATCH_PER_LIST {
                    "include"
                } else {
                    "exclude"
                },
                None,
            ));
        }
        for (field, list) in [("include", &rule.include), ("exclude", &rule.exclude)] {
            for (pattern_index, pattern) in list.iter().enumerate() {
                let trimmed = pattern.trim();
                if trimmed.is_empty() {
                    return Err(rule_err(
                        "group_match_invalid",
                        format!("{label}的 {field} 第 {} 个匹配模式为空", pattern_index + 1),
                        field,
                        Some(pattern_index),
                    ));
                }
                if trimmed.len() > MAX_GROUP_MATCH_PATTERN_BYTES {
                    return Err(rule_err(
                        "group_match_invalid",
                        format!(
                            "{label}的 {field} 第 {} 个匹配模式超过 {MAX_GROUP_MATCH_PATTERN_BYTES} 字节",
                            pattern_index + 1
                        ),
                        field,
                        Some(pattern_index),
                    ));
                }
                if pattern.chars().any(char::is_control) {
                    return Err(rule_err(
                        "group_match_invalid",
                        format!(
                            "{label}的 {field} 第 {} 个匹配模式包含控制字符",
                            pattern_index + 1
                        ),
                        field,
                        Some(pattern_index),
                    ));
                }
            }
        }
        if check_quota {
            total_patterns += rule.include.len() + rule.exclude.len();
        }
    }
    if check_quota && total_patterns > MAX_GROUP_MATCH_TOTAL {
        return Err(err(
            "group_match_invalid",
            format!("全局频道匹配模式超过 {MAX_GROUP_MATCH_TOTAL} 条"),
        ));
    }
    Ok(())
}

/// 校验全局频道匹配规则的结构。错误转成 anyhow 供配置校验使用。
pub(crate) fn validate_group_matches(
    rules: &[crate::config::model::GroupMatchRule],
) -> anyhow::Result<()> {
    validate_group_matches_detailed(rules).map_err(|issue| anyhow::anyhow!("{}", issue.message))
}

fn validate_playlist(playlist: &crate::config::model::PlaylistCfg) -> anyhow::Result<()> {
    match playlist.sync_schedule.as_str() {
        "interval" | "daily" => {}
        other => bail!("playlist.sync_schedule 不支持 {other}"),
    }
    if playlist.merge_position != "top" && playlist.merge_position != "bottom" {
        bail!("merge_position 只能是 top 或 bottom");
    }
    if playlist.sync_interval_secs != 0 && !(300..=2_592_000).contains(&playlist.sync_interval_secs)
    {
        bail!("playlist.sync_interval_secs 必须在 300–2592000 之间");
    }
    crate::naming::validate_rules(&playlist.name_rules, "全局名称规则")?;
    validate_group_matches(&playlist.group_matches)?;
    if playlist.sync_schedule == "daily" {
        if playlist.sync_daily_times.is_empty() {
            bail!("playlist.sync_daily_times 至少需要一个 HH:MM");
        }
        if !valid_daily_times(&playlist.sync_daily_times) {
            bail!("playlist.sync_daily_times 必须是 HH:MM，且最多 24 个");
        }
    } else if !playlist.sync_daily_times.is_empty()
        && !valid_daily_times(&playlist.sync_daily_times)
    {
        bail!("playlist.sync_daily_times 必须是 HH:MM，且最多 24 个");
    }
    if playlist.sync_fetch_timeout_secs == 0 || playlist.sync_fetch_timeout_secs > 600 {
        bail!("playlist.sync_fetch_timeout_secs 必须在 1–600 之间");
    }
    if playlist.sync_concurrency == 0 || playlist.sync_concurrency > 16 {
        bail!("playlist.sync_concurrency 必须在 1–16 之间");
    }
    if !(0.0..=1.0).contains(&playlist.sync_warn_removal_ratio) {
        bail!("playlist.sync_warn_removal_ratio 必须在 0–1 之间");
    }
    let mut ids = std::collections::HashSet::new();
    for source in &playlist.sources {
        if source.id.trim().is_empty() {
            bail!("订阅源 id 不能为空");
        }
        if !ids.insert(&source.id) {
            bail!("订阅源 id 重复: {}", source.id);
        }
        match source.mode.as_str() {
            "aggregate" | "sync" => {}
            other => bail!("订阅源 {} 的 mode 不支持 {other}", source.id),
        }
        match source.schedule.as_str() {
            "inherit" | "interval" | "daily" => {}
            other => bail!("订阅源 {} 的 schedule 不支持 {other}", source.id),
        }
        // 每天定时必须有可用的 HH:MM。源级留空时用全局；
        // 全局为间隔模式且时间为空时，拒绝保存，避免退化成「上次 +24h」。
        let daily = match source.schedule.as_str() {
            "daily" => true,
            "interval" => false,
            _ => playlist.sync_schedule == "daily",
        };
        if daily {
            let times = effective_daily_times(playlist, source);
            if times.is_empty() {
                bail!(
                    "订阅源 {} 为每天定时，但源级与全局的每天时间都为空",
                    source.id
                );
            }
            if !valid_daily_times(times) {
                bail!("订阅源 {} 的每天时间必须是 HH:MM，且最多 24 个", source.id);
            }
        }
        if source.sync_interval_secs != 0 && !(300..=2_592_000).contains(&source.sync_interval_secs)
        {
            bail!(
                "订阅源 {} 的 sync_interval_secs 必须在 300–2592000 之间",
                source.id
            );
        }
        if !source.sync_daily_times.is_empty() && !valid_daily_times(&source.sync_daily_times) {
            bail!(
                "订阅源 {} 的 sync_daily_times 必须是 HH:MM，且最多 24 个",
                source.id
            );
        }
        match source.playback_mode.as_str() {
            "auto" | "proxy" | "remux" | "dash" | "redirect" | "rewrite" | "passthrough" => {}
            other => bail!("订阅源 {} 的 playback_mode 不支持 {other}", source.id),
        }
        match source.format.as_str() {
            "auto" | "hls" | "mpd" => {}
            other => bail!("订阅源 {} 的 format 不支持 {other}", source.id),
        }
        match source.position.as_str() {
            "" | "top" | "bottom" => {}
            other => bail!("订阅源 {} 的 position 不支持 {other}", source.id),
        }
        for (from, to) in &source.merge_into {
            if from.trim().is_empty() || to.trim().is_empty() {
                bail!("订阅源 {} 的 merge_into 不能有空键或空值", source.id);
            }
        }
        for (from, to) in &source.merge_new {
            if from.trim().is_empty() || to.trim().is_empty() {
                bail!("订阅源 {} 的 merge_new 不能有空键或空值", source.id);
            }
        }
        validate_group_include(source)?;
        validate_quality_maps(source)?;
        crate::naming::validate_source(source)?;
    }
    Ok(())
}

/// 质量三态映射的键检查。
pub(crate) fn validate_quality_maps(
    source: &crate::config::model::PlaylistSource,
) -> anyhow::Result<()> {
    if source.quality_groups.len() > 2000 {
        bail!("订阅源 {} 的免检分组超过 2000 条", source.id);
    }
    for key in source.quality_groups.keys() {
        if key.trim().is_empty() || key.chars().any(char::is_control) {
            bail!("订阅源 {} 的免检分组不能有空键或控制字符", source.id);
        }
        if key.len() > 512 {
            bail!("订阅源 {} 的免检分组名超过 512 字节", source.id);
        }
    }
    if source.quality_channels.len() > 5000 {
        bail!("订阅源 {} 的免检频道超过 5000 条", source.id);
    }
    for key in source.quality_channels.keys() {
        // `name:` 规则键用 `\u{1f}` 分隔分组与名称，属于合法键。
        if key.trim().is_empty() || key.chars().any(|ch| ch.is_control() && ch != '\u{1f}') {
            bail!("订阅源 {} 的免检频道不能有空键或控制字符", source.id);
        }
        if key.len() > 512 {
            bail!("订阅源 {} 的免检频道键超过 512 字节", source.id);
        }
        crate::naming::validate_rule_key(key)?;
    }
    Ok(())
}

/// 逐组白名单的上限与模式检查。
pub(crate) fn validate_group_include(
    source: &crate::config::model::PlaylistSource,
) -> anyhow::Result<()> {
    let total: usize = source.group_include.values().map(Vec::len).sum();
    if total > crate::naming::MAX_CHANNEL_OVERRIDES {
        bail!(
            "订阅源 {} 的组内白名单超过 {} 条",
            source.id,
            crate::naming::MAX_CHANNEL_OVERRIDES
        );
    }
    for (group, patterns) in &source.group_include {
        if group.trim().is_empty() || group.chars().any(char::is_control) {
            bail!("订阅源 {} 的组内白名单不能有空分组名或控制字符", source.id);
        }
        if group.len() > crate::naming::MAX_PATTERN_BYTES {
            bail!("订阅源 {} 的组内白名单分组名过长", source.id);
        }
        for pattern in patterns {
            if pattern.trim().is_empty() || pattern.chars().any(char::is_control) {
                bail!(
                    "订阅源 {} 的分组 {} 的组内白名单不能有空模式或控制字符",
                    source.id,
                    group
                );
            }
            if pattern.len() > crate::naming::MAX_PATTERN_BYTES {
                bail!(
                    "订阅源 {} 的分组 {} 的组内白名单模式超过 {} 字节",
                    source.id,
                    group,
                    crate::naming::MAX_PATTERN_BYTES
                );
            }
        }
    }
    Ok(())
}

/// `HH:MM`，24 小时制。
pub(crate) fn valid_daily_at(value: &str) -> bool {
    let Some((hour, minute)) = value.split_once(':') else {
        return false;
    };
    if hour.len() != 2 || minute.len() != 2 {
        return false;
    }
    let (Ok(hour), Ok(minute)) = (hour.parse::<u32>(), minute.parse::<u32>()) else {
        return false;
    };
    hour < 24 && minute < 60
}

/// 非空、上限内、全部是 `HH:MM`。
pub(crate) fn valid_daily_times(times: &[String]) -> bool {
    !times.is_empty()
        && times.len() <= MAX_DAILY_TIMES
        && times.iter().all(|value| valid_daily_at(value))
}

/// 源级非空用源级，否则用全局。
pub(crate) fn effective_daily_times<'a>(
    playlist: &'a crate::config::model::PlaylistCfg,
    source: &'a crate::config::model::PlaylistSource,
) -> &'a [String] {
    if source.sync_daily_times.is_empty() {
        &playlist.sync_daily_times
    } else {
        &source.sync_daily_times
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::{Channel, Group, PlaylistSource};

    #[test]
    fn quality_channel_key_allows_unit_separator() {
        let mut source = source("sync");
        source
            .quality_channels
            .insert("name:央视\u{1f}cctv1#abcd1234".into(), false);
        validate_quality_maps(&source).expect("name: 规则键可以带分隔符");
    }

    #[test]
    fn quality_group_key_rejects_unit_separator() {
        let mut source = source("sync");
        source.quality_groups.insert("组\u{1f}名".into(), false);
        assert!(validate_quality_maps(&source).is_err());
    }

    #[test]
    fn quality_channel_url_key_is_valid() {
        let mut source = source("sync");
        source
            .quality_channels
            .insert(format!("url:{}", "a".repeat(64)), false);
        validate_quality_maps(&source).expect("完整地址键可以保存");
    }

    #[test]
    fn quality_channel_url_key_rejects_short_hash() {
        let mut source = source("sync");
        source.quality_channels.insert("url:abcd1234".into(), false);
        assert!(validate_quality_maps(&source).is_err());
    }

    fn config_with_source(source: PlaylistSource) -> Config {
        let mut config = Config::default();
        config.playlist.sources.push(source);
        config
    }

    fn source(mode: &str) -> PlaylistSource {
        PlaylistSource {
            id: "s1".into(),
            name: "源".into(),
            url: "http://up/a.m3u".into(),
            mode: mode.into(),
            ..PlaylistSource::default()
        }
    }

    fn group_with_channel(group_mode: &str, channel_mode: Option<&str>, source_id: &str) -> Config {
        let mut config = Config::default();
        config.groups.push(Group {
            id: "g".into(),
            mode: group_mode.into(),
            channels: vec![Channel {
                id: "c".into(),
                mode: channel_mode.map(str::to_string),
                source_id: source_id.into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        config
    }

    #[test]
    fn validate_rejects_unknown_group_and_channel_modes() {
        let mut config = group_with_channel("proxy", Some("magic"), "");
        let error = validate(&config).expect_err("非法频道模式应拒绝");
        assert!(error.to_string().contains("magic"), "{error}");

        config = group_with_channel("magic", None, "");
        let error = validate(&config).expect_err("非法分组模式应拒绝");
        assert!(error.to_string().contains("magic"), "{error}");
    }

    #[test]
    fn validate_allows_sync_channel_passthrough() {
        let config = group_with_channel("proxy", Some("passthrough"), "s1");
        validate(&config).expect("同步频道允许直通");
    }

    #[test]
    fn validate_allows_passthrough_group_with_unset_sync_channel() {
        let config = group_with_channel("passthrough", None, "s1");
        validate(&config).expect("直通分组允许继承的同步频道");
    }

    #[test]
    fn default_config_is_valid() {
        validate(&Config::default()).expect("默认配置应合法");
    }

    #[test]
    fn validate_rejects_empty_cache_disk_path() {
        let mut config = Config::default();
        config.cache.disk_path = "  ".into();
        let error = validate(&config).expect_err("空白路径应拒绝");
        assert!(error.to_string().contains("disk_path"), "{error}");
    }

    #[test]
    fn validate_rejects_short_gc_max_age() {
        let mut config = Config::default();
        config.cache.gc.max_age_secs = 59;
        assert!(validate(&config).is_err());
        config.cache.gc.max_age_secs = 60;
        validate(&config).expect("60 秒起合法");
        config.cache.gc.max_age_secs = 0;
        validate(&config).expect("0 表示关闭");
    }

    #[test]
    fn sync_source_allows_passthrough() {
        let mut source = source("sync");
        source.playback_mode = "passthrough".into();
        validate(&config_with_source(source)).expect("托管源允许直通");
    }

    #[test]
    fn aggregate_source_allows_passthrough() {
        let mut source = source("aggregate");
        source.playback_mode = "passthrough".into();
        validate(&config_with_source(source)).expect("聚合源可保留 passthrough");
    }

    #[test]
    fn daily_source_without_time_is_rejected() {
        let mut config = config_with_source(source("sync"));
        config.playlist.sync_schedule = "interval".into();
        config.playlist.sync_daily_times.clear();
        config.playlist.sources[0].schedule = "daily".into();
        let error = validate(&config).expect_err("源级与全局都没有时间时应拒绝");
        assert!(error.to_string().contains("每天时间"), "{error}");
    }

    #[test]
    fn daily_quality_schedule_requires_valid_times() {
        let mut config = Config::default();
        config.quality.schedule = "daily".into();
        config.quality.daily_times.clear();
        let error = validate(&config).expect_err("每天定时没有时间点应拒绝");
        assert!(error.to_string().contains("daily_times"), "{error}");

        config.quality.daily_times = vec!["3:30".into()];
        assert!(validate(&config).is_err(), "非法时间格式应拒绝");

        config.quality.daily_times = vec!["03:30".into(), "18:00".into()];
        validate(&config).expect("多个合法时间点应通过");

        config.quality.schedule = "interval".into();
        validate(&config).expect("非每天定时模式也接受已设置的每天时间");
    }

    #[test]
    fn daily_source_inherits_global_time() {
        let mut config = config_with_source(source("sync"));
        config.playlist.sync_schedule = "daily".into();
        config.playlist.sync_daily_times = vec!["04:15".into()];
        config.playlist.sources[0].schedule = "daily".into();
        validate(&config).expect("源级留空应继承全局时间");
    }

    #[test]
    fn duplicate_source_ids_are_rejected() {
        let mut config = Config::default();
        config.playlist.sources.push(source("aggregate"));
        config.playlist.sources.push(source("sync"));
        let error = validate(&config).expect_err("应拒绝");
        assert!(error.to_string().contains("重复"), "{error}");
    }

    #[test]
    fn bad_schedule_values_are_rejected() {
        let mut source = source("sync");
        source.schedule = "hourly".into();
        assert!(validate(&config_with_source(source)).is_err());

        let mut config = Config::default();
        config.playlist.sync_daily_times = vec!["3:30".into()];
        assert!(validate(&config).is_err());

        let mut config = Config::default();
        config.playlist.sync_interval_secs = 10;
        assert!(validate(&config).is_err());
    }

    #[test]
    fn unknown_playback_mode_is_rejected() {
        let mut source = source("sync");
        source.playback_mode = "magic".into();
        assert!(validate(&config_with_source(source)).is_err());
    }

    #[test]
    fn empty_merge_into_is_rejected() {
        let mut source = source("sync");
        source.merge_into.insert("组".into(), " ".into());
        assert!(validate(&config_with_source(source)).is_err());
    }

    #[test]
    fn empty_merge_new_is_rejected() {
        let mut source = source("sync");
        source.merge_new.insert("组".into(), " ".into());
        assert!(validate(&config_with_source(source)).is_err());
    }

    #[test]
    fn unknown_group_origin_is_rejected() {
        let mut config = Config::default();
        config.groups.push(Group {
            id: "g".into(),
            origin: "other".into(),
            channels: vec![Channel::default()],
            ..Group::default()
        });
        assert!(validate(&config).is_err());
    }

    #[test]
    fn daily_time_check_accepts_full_day() {
        assert!(valid_daily_at("00:00"));
        assert!(valid_daily_at("23:59"));
        assert!(!valid_daily_at("24:00"));
        assert!(!valid_daily_at("12:60"));
        assert!(!valid_daily_at(""));
    }

    #[test]
    fn interval_schedule_allows_empty_daily_time() {
        let mut config = Config::default();
        config.playlist.sync_schedule = "interval".into();
        config.playlist.sync_daily_times.clear();
        validate(&config).expect("间隔调度不要求每天时间");
    }

    #[test]
    fn daily_schedule_requires_daily_time() {
        let mut config = Config::default();
        config.playlist.sync_schedule = "daily".into();
        config.playlist.sync_daily_times.clear();
        assert!(validate(&config).is_err());
    }

    #[test]
    fn daily_schedule_accepts_multiple_times() {
        let mut config = Config::default();
        config.playlist.sync_schedule = "daily".into();
        config.playlist.sync_daily_times = vec!["15:00".into(), "03:30".into()];
        validate(&config).expect("多个时间点合法");
        config.playlist.sync_daily_times = vec!["25:00".into()];
        assert!(validate(&config).is_err());
        config.playlist.sync_daily_times = (0..25)
            .map(|index| format!("{:02}:00", index % 24))
            .collect();
        assert!(validate(&config).is_err());
    }

    #[test]
    fn global_name_rules_are_validated() {
        let mut config = Config::default();
        config.playlist.name_rules = vec![crate::config::model::NameRule::single("regex", "(", "")];
        let error = validate(&config).expect_err("非法全局规则应拒绝");
        assert!(error.to_string().contains("全局名称规则"), "{error}");
    }

    #[test]
    fn legacy_sync_daily_at_is_ignored() {
        let mut config: Config = serde_json::from_str(
            r#"{"playlist":{"sync_daily_at":"04:00","sources":[{"id":"s","sync_daily_at":"05:00"}]}}"#,
        )
        .expect("旧配置可读");
        config.normalize();
        assert_eq!(config.playlist.sync_daily_times, vec!["03:30"]);
        assert!(!config.playlist.extra.contains_key("sync_daily_at"));
        assert!(config.playlist.sources[0].sync_daily_times.is_empty());
        assert!(!config.playlist.sources[0]
            .extra
            .contains_key("sync_daily_at"));
    }

    #[test]
    fn group_include_rejects_empty_pattern() {
        let mut source = source("sync");
        source.group_include.insert("组".into(), vec!["  ".into()]);
        let error = validate(&config_with_source(source)).expect_err("空模式应拒绝");
        assert!(error.to_string().contains("组内白名单"), "{error}");
    }

    #[test]
    fn quality_admission_rejects_bad_schedule_and_guard() {
        let mut config = Config::default();
        config.quality.interval_hours = 0;
        assert!(validate(&config).is_err());
        config.quality.interval_hours = 6;
        config.quality.schedule = "cron".into();
        config.quality.cron = "bad".into();
        assert!(validate(&config).is_err());
        config.quality.cron = "0 */6 * * *".into();
        config.quality.max_remove_ratio = 0.0;
        assert!(validate(&config).is_err());
        config.quality.max_remove_ratio = 0.5;
        config.quality.min_remove_count = 0;
        assert!(validate(&config).is_err());
        config.quality.min_remove_count = 10;
        config.quality.gate_time_budget_secs = 86_401;
        assert!(validate(&config).is_err());
    }

    #[test]
    fn rejects_invalid_quality_ffprobe_fields() {
        let mut config = Config::default();
        config.quality.probe_concurrency = 0;
        assert!(validate(&config).is_err());
        config.quality.probe_concurrency = 1;
        config.quality.ffprobe_sample_kb = 4096;
        assert!(validate(&config).is_err());
        config.quality.ffprobe_sample_kb = 512;
        config.quality.ffprobe_timeout_secs = 0;
        assert!(validate(&config).is_err());
        config.quality.ffprobe_timeout_secs = 5;
        config.quality.rules.fallback_speed_mib = -0.1;
        assert!(validate(&config).is_err());
        config.quality.rules.fallback_speed_mib = 0.0;
        config.quality.ffprobe_min_speed_mib = -0.1;
        assert!(validate(&config).is_err());
    }

    #[test]
    fn quality_rejects_bad_values() {
        let mut config = Config::default();
        config.quality.probe_mode = "turbo".into();
        assert!(validate(&config).is_err());

        let mut config = Config::default();
        config.quality.concurrency = 0;
        assert!(validate(&config).is_err());

        let mut config = Config::default();
        config.quality.rules.min_resolution = "1080".into();
        assert!(validate(&config).is_err());

        let mut config = Config::default();
        config.quality.rules.min_resolution = "1920x1080".into();
        config.quality.rules.max_resolution = "1280x720".into();
        assert!(validate(&config).is_err());

        let mut config = Config::default();
        config.quality.rules.max_resolution = "1280x720".into();
        config.groups.push(Group {
            id: "g".into(),
            channels: vec![Channel {
                id: "c".into(),
                quality: Some(crate::config::model::QualityOverride {
                    min_resolution: Some("1920x1080".into()),
                    ..Default::default()
                }),
                ..Channel::default()
            }],
            ..Group::default()
        });
        assert!(
            validate(&config).is_err(),
            "跨层组合后 min 大于 max 必须拒绝"
        );
    }

    #[test]
    fn quality_runtime_defaults_and_bounds() {
        let config = crate::config::model::Config::default();
        assert_eq!(config.quality.worker_count, 2);
        assert!(config.quality.queue_enabled);
        let mut bad = config.clone();
        bad.quality.worker_count = 0;
        assert!(crate::config::validate(&bad).is_err());
        bad.quality.worker_count = 33;
        assert!(crate::config::validate(&bad).is_err());
        bad.quality.worker_count = 32;
        assert!(crate::config::validate(&bad).is_ok());
    }

    #[test]
    fn probe_cache_config_defaults_and_bounds() {
        let config = Config::default();
        assert!(config.quality.probe_cache_enabled);
        assert_eq!(config.quality.probe_cache_ttl_secs, 120);
        assert_eq!(config.quality.probe_cache_max_entries, 2048);
        let legacy: crate::config::model::QualityCfg =
            serde_json::from_str("{}").expect("旧配置缺字段用默认值");
        assert!(legacy.probe_cache_enabled);
        assert_eq!(legacy.probe_cache_ttl_secs, 120);
        assert_eq!(legacy.probe_cache_max_entries, 2048);
        for (ttl, ok) in [(0u64, true), (600, true), (601, false)] {
            let mut changed = config.clone();
            changed.quality.probe_cache_ttl_secs = ttl;
            assert_eq!(crate::config::validate(&changed).is_ok(), ok, "ttl={ttl}");
        }
        for (entries, ok) in [(15usize, false), (16, true), (16384, true), (16385, false)] {
            let mut changed = config.clone();
            changed.quality.probe_cache_max_entries = entries;
            assert_eq!(
                crate::config::validate(&changed).is_ok(),
                ok,
                "entries={entries}"
            );
        }
        let json = serde_json::to_string(&config.quality).unwrap();
        assert!(!json.contains("negative"));
    }

    #[test]
    fn probe_cache_config_rejects_with_exact_messages() {
        let mut config = Config::default();
        config.quality.probe_cache_ttl_secs = 601;
        let error = crate::config::validate(&config).expect_err("ttl 超限");
        assert_eq!(
            error.to_string(),
            "quality.probe_cache_ttl_secs 必须在 0–600 之间"
        );
        config.quality.probe_cache_ttl_secs = 0;
        config.quality.probe_cache_max_entries = 15;
        let error = crate::config::validate(&config).expect_err("条目过少");
        assert_eq!(
            error.to_string(),
            "quality.probe_cache_max_entries 必须在 16–16384 之间"
        );
        config.quality.probe_cache_max_entries = 16385;
        let error = crate::config::validate(&config).expect_err("条目过多");
        assert_eq!(
            error.to_string(),
            "quality.probe_cache_max_entries 必须在 16–16384 之间"
        );
        config.quality.probe_cache_max_entries = 2048;
        assert!(crate::config::validate(&config).is_ok());
    }

    #[test]
    fn group_match_validation_checks_structure_not_references() {
        use crate::config::model::GroupMatchRule;
        let mut config = Config::default();
        let mut rule = GroupMatchRule {
            id: "gm-1".into(),
            source_scope: "all".into(),
            target_group: "missing".into(),
            include: vec!["卫生".into()],
            ..GroupMatchRule::default()
        };
        config.playlist.group_matches.push(rule.clone());
        assert!(crate::config::validate(&config).is_ok(), "悬空引用允许保存");
        assert!(rule.enabled, "缺省启用");

        rule.include.clear();
        config.playlist.group_matches[0] = rule.clone();
        assert!(crate::config::validate(&config).is_err(), "空匹配列表拒绝");

        rule.include = vec!["卫生".into()];
        rule.id = "bad id".into();
        config.playlist.group_matches[0] = rule.clone();
        assert!(crate::config::validate(&config).is_err(), "非法 id 拒绝");

        rule.id = "gm-1".into();
        rule.include = vec!["卫生\u{0}".into()];
        config.playlist.group_matches[0] = rule.clone();
        assert!(crate::config::validate(&config).is_err(), "控制字符拒绝");

        rule.include = vec!["卫生".into()];
        config.playlist.group_matches.push(rule.clone());
        assert!(crate::config::validate(&config).is_err(), "重复 id 拒绝");

        config.playlist.group_matches = vec![GroupMatchRule {
            id: "gm-groups".into(),
            source_scope: "all".into(),
            target_group: "missing".into(),
            groups: vec!["央视频道".into()],
            include: vec!["卫生".into()],
            ..GroupMatchRule::default()
        }];
        assert!(
            crate::config::validate(&config).is_ok(),
            "上游分组可正常保存"
        );
        config.playlist.group_matches[0].groups = vec!["卫生\u{0}".into()];
        let issue = crate::config::validate_group_matches_elements(&config.playlist.group_matches)
            .expect_err("分组控制字符拒绝");
        assert_eq!(issue.field.as_deref(), Some("groups"));
        config.playlist.group_matches = vec![GroupMatchRule {
            id: "gm-1".into(),
            source_scope: "all".into(),
            target_group: "missing".into(),
            include: vec!["卫生".into(); 65],
            ..GroupMatchRule::default()
        }];
        let issue = crate::config::validate_group_matches_elements(&config.playlist.group_matches)
            .expect_err("原始输入重复模式也计入配额");
        assert_eq!(issue.field.as_deref(), Some("include"));
        let mut normalized = config.playlist.group_matches.clone();
        normalized[0].normalize();
        assert!(
            crate::config::validate_group_matches_detailed(&normalized).is_ok(),
            "归一后去重不掩盖原始超限"
        );

        let json = serde_json::to_string(&crate::config::model::PlaylistCfg::default()).unwrap();
        assert!(json.contains("\"group_matches\":[]"), "空列表仍写出");
        let parsed: crate::config::model::PlaylistCfg = serde_json::from_str("{}").unwrap();
        assert!(parsed.group_matches.is_empty());
    }

    #[test]
    fn merge_position_must_be_top_or_bottom() {
        let mut config = Config::default();
        config.playlist.merge_position = "middle".into();
        let error = crate::config::validate(&config).expect_err("非法合并位置应拒绝");
        assert!(error.to_string().contains("merge_position"), "{error}");
        for valid in ["top", "bottom"] {
            config.playlist.merge_position = valid.into();
            crate::config::validate(&config).expect("合法合并位置");
        }
    }
}

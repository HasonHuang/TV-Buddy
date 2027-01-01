//! 订阅源名称规则、频道覆盖与输出可见性。
//!
//! 本模块是纯函数集合。聚合渲染、托管同步、预检与保存重算共用同一套
//! 定位键与匹配规则，避免两条链路结论不同。

use std::collections::{BTreeMap, HashMap};

use anyhow::{bail, Context, Result};
use fancy_regex::{Regex as FancyRegex, RegexBuilder as FancyRegexBuilder};
use regex::{NoExpand, Regex, RegexBuilder};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::model::{
    Channel, ChannelGroupTarget, ChannelOverride, Config, NameRule, NameValue, PlaylistSource,
};
use crate::m3u::Entry;

/// 每源最多名称规则数。
pub const MAX_NAME_RULES: usize = 64;
/// 每个规则列表（单源或全局）最多匹配值总数。
pub const MAX_VALUES_TOTAL: usize = 256;
/// 单条匹配模式最大字节数。
pub const MAX_PATTERN_BYTES: usize = 512;
/// 单条替换内容最大字节数。
pub const MAX_REPLACEMENT_BYTES: usize = 1024;
/// 最终频道名最大字符数。
pub const MAX_FINAL_NAME_CHARS: usize = 200;
/// 每源最多频道覆盖数。
pub const MAX_CHANNEL_OVERRIDES: usize = 5000;
/// 每源最多频道单独目标数。
pub const MAX_CHANNEL_TARGET_GROUPS: usize = 5000;
/// 规则键最大字节数。
const MAX_KEY_BYTES: usize = 512;
/// 通配规则最多 `*` 数。
const MAX_WILDCARD_STARS: usize = 16;
/// 单条正则匹配最多回溯步数。
const MAX_BACKTRACK_STEPS: usize = 1_000_000;
/// 编译后程序最大字节数。
const MAX_COMPILED_SIZE: usize = 1 << 20;

/// 频道级输出动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Default,
    Keep,
    Exclude,
}

impl Action {
    /// 解析配置值。未知值按 `default`。保存校验会拒绝未知值。
    pub fn parse(value: &str) -> Self {
        match value.trim() {
            "keep" => Self::Keep,
            "exclude" => Self::Exclude,
            _ => Self::Default,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Keep => "keep",
            Self::Exclude => "exclude",
        }
    }
}

/// 规则定位所需的稳定字段。
#[derive(Debug, Clone)]
pub struct RefParts {
    /// 规则键：基键 + URL 摘要后缀。
    pub key: String,
    pub tvg_id: String,
    pub name: String,
    pub group: String,
    pub url_hash: String,
}

impl RefParts {
    /// 从上游条目构造。
    pub fn from_entry(entry: &Entry, original_group: &str) -> Self {
        let name = upstream_name(entry);
        let tvg_id = entry
            .tvg_id
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let group = normalize_group(original_group);
        let url_hash = url_hash(&entry.url);
        let base = base_key_from(&tvg_id, &name, &group, &entry.url);
        let key = with_url_suffix(base, &entry.url);
        Self {
            key,
            tvg_id,
            name,
            group,
            url_hash,
        }
    }

    /// 从已物化频道构造。`source_name` 为空时回退当前名称。
    pub fn from_channel(channel: &Channel) -> Self {
        let name = channel_upstream_name(channel).to_string();
        let tvg_id = extra_str(channel, "tvg_id").to_lowercase();
        let group = normalize_group(extra_str(channel, "group_title"));
        let url_hash = url_hash(&channel.url);
        let base = if channel.source_key.trim().is_empty() {
            base_key_from(&tvg_id, &name, &group, &channel.url)
        } else {
            key_base(&channel.source_key).to_string()
        };
        let key = with_url_suffix(base, &channel.url);
        Self {
            key,
            tvg_id,
            name,
            group,
            url_hash,
        }
    }
}

/// 上游显示名：`#EXTINF` 逗号后的名称，空时用 `tvg-name`。
pub fn upstream_name(entry: &Entry) -> String {
    let name = entry.name.trim();
    if !name.is_empty() {
        return name.to_string();
    }
    entry
        .tvg_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// 频道的上游原名。手工频道没有该字段时回退当前名称。
pub fn channel_upstream_name(channel: &Channel) -> &str {
    let source = channel.source_name.trim();
    if source.is_empty() {
        channel.name.trim()
    } else {
        &channel.source_name
    }
}

/// 上游 `tvg-name` 基线键。改名覆盖 `tvg_name` 时保存原值，供取消改名恢复。
pub const SOURCE_TVG_NAME_KEY: &str = "source_tvg_name";

/// 频道是否已被改名：上游原名存在且与当前显示名不同。
pub fn channel_renamed(channel: &Channel) -> bool {
    let source = channel.source_name.trim();
    let name = channel.name.trim();
    !source.is_empty() && !name.is_empty() && source != name
}

/// 频道改名后写入的 EPG 名称与上游 `tvg-name` 基线。
///
/// 返回 `(tvg_name, source_tvg_name)`。`source_tvg_name` 为 `Some`
/// 表示当前名称来自改名，值为上游原 `tvg-name`（空串也算存在）。
pub fn synced_epg_names(
    name: &str,
    source_name: &str,
    upstream_tvg_name: Option<&str>,
) -> (Option<String>, Option<String>) {
    let name = name.trim();
    let source_name = source_name.trim();
    let renamed = !source_name.is_empty() && !name.is_empty() && source_name != name;
    if renamed {
        (
            Some(name.to_string()),
            Some(upstream_tvg_name.unwrap_or("").trim().to_string()),
        )
    } else {
        (upstream_tvg_name.map(str::to_string), None)
    }
}

/// EPG 频道名称。
///
/// 改名后的频道跟随显示名，避免仍用上游原名或旧 `tvg-name`。未改名时
/// 优先用频道上的 `tvg_name`，其次上游原名，最后当前显示名。
pub fn channel_epg_name(channel: &Channel) -> String {
    let renamed = channel_renamed(channel);
    if renamed && channel.sync_follow {
        return channel.name.trim().to_string();
    }
    for key in ["tvg_name", "tvg-name"] {
        if let Some(value) = channel
            .extra
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return value.to_string();
        }
    }
    if renamed {
        return channel.name.trim().to_string();
    }
    let source = channel.source_name.trim();
    if !source.is_empty() {
        return source.to_string();
    }
    channel.name.clone()
}

/// URL 的 SHA-256 十六进制。
pub fn url_hash(url: &str) -> String {
    hex::encode(Sha256::digest(url.trim().as_bytes()))
}

/// 地址键哈希。忽略 `$描述` 后缀。
pub fn address_hash(url: &str) -> String {
    let cleaned = url.split('$').next().unwrap_or(url).trim();
    hex::encode(Sha256::digest(cleaned.as_bytes()))
}

/// URL 摘要前 8 位。
pub fn url_suffix(url: &str) -> String {
    url_hash(url).chars().take(8).collect()
}

/// 基键：`id:`、`name:` 或 `url:`。
pub fn base_key(entry: &Entry, original_group: &str) -> String {
    let tvg_id = entry
        .tvg_id
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    base_key_from(
        &tvg_id,
        &upstream_name(entry),
        &normalize_group(original_group),
        &entry.url,
    )
}

/// 规则键。`id:`/`name:` 键始终带 URL 后缀；`url:` 键自身含完整摘要。
pub fn rule_key(entry: &Entry, original_group: &str) -> String {
    with_url_suffix(base_key(entry, original_group), &entry.url)
}

/// 频道的规则键。
pub fn channel_rule_key(channel: &Channel) -> String {
    RefParts::from_channel(channel).key
}

/// 频道的三个质量查找键：预检 RefParts 形主键、物化兜底键与 URL 键。
///
/// 主键与 [`rule_key`] 同形。兜底键与 [`channel_rule_key`] 同形。
/// URL 键覆盖无名称且无 `tvg_id` 的上游条目。三键共用一次 URL 哈希。
pub fn channel_quality_keys(channel: &Channel) -> (String, String, String) {
    let hash = url_hash(&channel.url);
    let address = address_hash(&channel.url);
    let tvg_id = extra_str(channel, "tvg_id").trim().to_lowercase();
    let name = channel_upstream_name(channel).trim();
    let group = normalize_group(extra_str(channel, "group_title"));
    let base = if !tvg_id.is_empty() {
        format!("id:{tvg_id}")
    } else if !name.is_empty() {
        format!("name:{}\u{1f}{}", group.to_lowercase(), name.to_lowercase())
    } else {
        format!("url:{hash}")
    };
    let primary = if base.starts_with("url:") {
        base.clone()
    } else {
        format!("{base}#{}", hash.chars().take(8).collect::<String>())
    };
    // 兜底键与 `RefParts::from_channel` 同形。用已算好的基键，避免二次哈希。
    // `url:` 源键会跟随旧地址，不能用于当前地址的查找。
    let fallback_base =
        if channel.source_key.trim().is_empty() || channel.source_key.starts_with("url:") {
            base
        } else {
            key_base(&channel.source_key).to_string()
        };
    let fallback = if fallback_base.starts_with("url:") {
        fallback_base
    } else {
        format!(
            "{fallback_base}#{}",
            hash.chars().take(8).collect::<String>()
        )
    };
    (primary, fallback, format!("url:{address}"))
}

fn base_key_from(tvg_id: &str, name: &str, group: &str, url: &str) -> String {
    let tvg_id = tvg_id.trim().to_lowercase();
    if !tvg_id.is_empty() {
        return format!("id:{tvg_id}");
    }
    let name = name.trim();
    if !name.is_empty() {
        return format!(
            "name:{}\u{1f}{}",
            group.trim().to_lowercase(),
            name.to_lowercase()
        );
    }
    format!("url:{}", url_hash(url))
}

fn with_url_suffix(base: String, url: &str) -> String {
    if base.starts_with("url:") {
        return base;
    }
    format!("{base}#{}", url_suffix(url))
}

/// 去掉规则键末尾的 `#<8 hex>` 后缀。`url:` 键不带后缀。
pub(crate) fn key_base(key: &str) -> &str {
    if let Some((head, tail)) = key.rsplit_once('#') {
        if tail.len() == 8 && tail.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return head;
        }
    }
    key
}

fn normalize_group(group: &str) -> String {
    let group = group.trim();
    if group.is_empty() {
        "(无分组)".to_string()
    } else {
        group.to_string()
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

/// 规则作用域。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RuleScope {
    #[default]
    Source,
    Global,
}

impl RuleScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Global => "global",
        }
    }
}

/// 命中的规则。`index` 与 `value_index` 都是原始数组下标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleRef {
    pub scope: RuleScope,
    pub index: usize,
    pub value_index: usize,
}

/// 规则编译后的名称解析结果。
#[derive(Debug, Clone)]
pub struct ResolvedName {
    pub name: String,
    /// 命中的规则。
    pub rule: Option<RuleRef>,
    /// 规则结果为空并回退原名。
    pub empty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleKind {
    Literal,
    Contains,
    Wildcard,
    Regex,
}

#[derive(Debug, Clone)]
enum CompiledPattern {
    /// literal、contains、通配使用线性引擎。
    Linear(Regex),
    /// 正则类型使用 fancy-regex，支持 lookaround 与反向引用。
    Fancy(FancyRegex),
}

#[derive(Debug, Clone)]
struct CompiledValue {
    index: usize,
    kind: RuleKind,
    pattern: CompiledPattern,
}

impl CompiledValue {
    /// 执行单个匹配值并返回替换结果。未命中返回 `None`。
    fn apply(&self, upstream: &str, replacement: &str) -> Option<String> {
        match (&self.kind, &self.pattern) {
            (RuleKind::Literal | RuleKind::Contains, CompiledPattern::Linear(regex)) => {
                if !regex.is_match(upstream) {
                    return None;
                }
                Some(regex.replace(upstream, NoExpand(replacement)).into_owned())
            }
            (RuleKind::Wildcard, CompiledPattern::Linear(regex)) => {
                let captures = regex.captures(upstream)?;
                let mut out = String::new();
                captures.expand(replacement, &mut out);
                Some(out)
            }
            // 回溯超限或栈溢出按不命中处理。
            (RuleKind::Regex, CompiledPattern::Fancy(regex)) => {
                let captures = regex.captures(upstream).ok()??;
                let mut out = String::new();
                captures.expand(replacement, &mut out);
                Some(out)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct CompiledRule {
    index: usize,
    values: Vec<CompiledValue>,
    replacement: String,
}

impl CompiledRule {
    /// 按值顺序执行规则，返回首个命中的值下标与结果。
    fn apply(&self, upstream: &str) -> Option<(usize, String)> {
        for value in &self.values {
            if let Some(out) = value.apply(upstream, &self.replacement) {
                return Some((value.index, out));
            }
        }
        None
    }
}

/// 编译后的规则集。非法规则按不命中处理；保存校验会拒绝非法规则。
#[derive(Debug, Clone, Default)]
pub struct CompiledRules {
    scope: RuleScope,
    rules: Vec<CompiledRule>,
    pub warnings: Vec<String>,
}

impl CompiledRules {
    pub fn new(rules: &[NameRule]) -> Self {
        Self::with_scope(rules, RuleScope::Source)
    }

    pub fn with_scope(rules: &[NameRule], scope: RuleScope) -> Self {
        let mut compiled = Vec::new();
        let mut warnings = Vec::new();
        for (index, rule) in rules.iter().enumerate() {
            if rule.values.is_empty() {
                warnings.push(format!("第 {} 条规则无效：至少需要一个匹配值", index + 1));
                continue;
            }
            let mut values = Vec::new();
            for (value_index, value) in rule.values.iter().enumerate() {
                if value.pattern.trim().is_empty() {
                    warnings.push(format!(
                        "第 {} 条规则的第 {} 个匹配值无效：匹配模式不能为空",
                        index + 1,
                        value_index + 1
                    ));
                    continue;
                }
                match compile_rule(&value.kind, &value.pattern) {
                    Ok((kind, pattern)) => values.push(CompiledValue {
                        index: value_index,
                        kind,
                        pattern,
                    }),
                    Err(error) => warnings.push(format!(
                        "第 {} 条规则的第 {} 个匹配值无效：{error}",
                        index + 1,
                        value_index + 1
                    )),
                }
            }
            if values.is_empty() {
                continue;
            }
            compiled.push(CompiledRule {
                index,
                values,
                replacement: rule.replacement.clone(),
            });
        }
        Self {
            scope,
            rules: compiled,
            warnings,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// 按序首条命中。规则输入为空时不匹配。
    pub fn resolve(&self, upstream: &str) -> ResolvedName {
        if upstream.trim().is_empty() {
            return ResolvedName {
                name: String::new(),
                rule: None,
                empty: false,
            };
        }
        for rule in &self.rules {
            let Some((value_index, raw)) = rule.apply(upstream) else {
                continue;
            };
            let (name, empty) = sanitize_name(&raw, upstream);
            return ResolvedName {
                name,
                rule: Some(RuleRef {
                    scope: self.scope,
                    index: rule.index,
                    value_index,
                }),
                empty,
            };
        }
        ResolvedName {
            name: upstream.to_string(),
            rule: None,
            empty: false,
        }
    }
}

fn parse_kind(kind: &str) -> Result<RuleKind> {
    match kind.trim().to_lowercase().as_str() {
        "" | "literal" => Ok(RuleKind::Literal),
        "contains" => Ok(RuleKind::Contains),
        "wildcard" => Ok(RuleKind::Wildcard),
        "regex" => Ok(RuleKind::Regex),
        other => bail!("不支持的类型 {other}"),
    }
}

fn compile_pattern(kind: RuleKind, pattern: &str) -> Result<CompiledPattern> {
    match kind {
        RuleKind::Literal => Ok(CompiledPattern::Linear(
            RegexBuilder::new(&format!("^{}$", regex::escape(pattern)))
                .case_insensitive(true)
                .build()
                .context("整名规则无效")?,
        )),
        RuleKind::Contains => Ok(CompiledPattern::Linear(
            RegexBuilder::new(&regex::escape(pattern))
                .case_insensitive(true)
                .build()
                .context("包含规则无效")?,
        )),
        RuleKind::Wildcard => Ok(CompiledPattern::Linear(
            RegexBuilder::new(&wildcard_pattern(pattern)?)
                .case_insensitive(true)
                .build()
                .context("通配规则无效")?,
        )),
        RuleKind::Regex => Ok(CompiledPattern::Fancy(
            FancyRegexBuilder::new(pattern)
                .case_insensitive(true)
                .backtrack_limit(MAX_BACKTRACK_STEPS)
                .max_prog_size(MAX_COMPILED_SIZE)
                .delegate_size_limit(MAX_COMPILED_SIZE)
                .build()
                .context("正则规则无效")?,
        )),
    }
}

fn compile_rule(kind: &str, pattern: &str) -> Result<(RuleKind, CompiledPattern)> {
    let kind = parse_kind(kind)?;
    let pattern = compile_pattern(kind, pattern)?;
    Ok((kind, pattern))
}

fn wildcard_pattern(pattern: &str) -> Result<String> {
    let mut out = String::from("^");
    let mut stars = 0usize;
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some('*') => out.push_str(&regex::escape("*")),
                Some('?') => out.push_str(&regex::escape("?")),
                Some('\\') => out.push_str(&regex::escape("\\")),
                Some(other) => {
                    out.push_str(&regex::escape("\\"));
                    out.push_str(&regex::escape(&other.to_string()));
                }
                None => out.push_str(&regex::escape("\\")),
            },
            '*' => {
                stars += 1;
                if stars > MAX_WILDCARD_STARS {
                    bail!("通配规则最多 {MAX_WILDCARD_STARS} 个 *");
                }
                out.push_str("(.*)");
            }
            '?' => out.push_str("(.)"),
            other => out.push_str(&regex::escape(&other.to_string())),
        }
    }
    out.push('$');
    Ok(out)
}

fn sanitize_name(value: &str, fallback: &str) -> (String, bool) {
    let clean = |text: &str| {
        let text: String = text.chars().filter(|ch| !ch.is_control()).collect();
        let text = text.trim();
        text.chars().take(MAX_FINAL_NAME_CHARS).collect::<String>()
    };
    let name = clean(value);
    if name.is_empty() {
        return (clean(fallback), true);
    }
    (name, false)
}

/// 校验一组名称规则。错误信息带调用方给的标签。
pub fn validate_rules(rules: &[NameRule], label: &str) -> Result<()> {
    if rules.len() > MAX_NAME_RULES {
        bail!("{label}超过 {} 条", MAX_NAME_RULES);
    }
    if value_count(rules) > MAX_VALUES_TOTAL {
        bail!("{label}的匹配值总数超过 {MAX_VALUES_TOTAL} 个");
    }
    for (index, rule) in rules.iter().enumerate() {
        validate_rule(rule).with_context(|| format!("{label}的第 {} 条", index + 1))?;
    }
    Ok(())
}

/// 校验一个源。错误信息带源 id 与规则序号。
pub fn validate_source(source: &PlaylistSource) -> Result<()> {
    if source.name_rules.len() > MAX_NAME_RULES {
        bail!("订阅源 {} 的名称规则超过 {} 条", source.id, MAX_NAME_RULES);
    }
    if value_count(&source.name_rules) > MAX_VALUES_TOTAL {
        bail!(
            "订阅源 {} 的名称规则匹配值总数超过 {} 个",
            source.id,
            MAX_VALUES_TOTAL
        );
    }
    for (index, rule) in source.name_rules.iter().enumerate() {
        validate_rule(rule)
            .with_context(|| format!("订阅源 {} 的第 {} 条名称规则", source.id, index + 1))?;
    }
    let override_count = source
        .channel_overrides
        .values()
        .filter(|item| has_name_or_action(item))
        .count();
    if override_count > MAX_CHANNEL_OVERRIDES {
        bail!(
            "订阅源 {} 的频道覆盖超过 {} 条",
            source.id,
            MAX_CHANNEL_OVERRIDES
        );
    }
    let target_count = source
        .channel_overrides
        .values()
        .filter(|item| item.target_group.is_some())
        .count();
    if target_count > MAX_CHANNEL_TARGET_GROUPS {
        bail!(
            "订阅源 {} 的频道单独目标超过 {} 条",
            source.id,
            MAX_CHANNEL_TARGET_GROUPS
        );
    }
    for (key, item) in &source.channel_overrides {
        validate_override(key, item, &source.mode)
            .with_context(|| format!("订阅源 {} 的频道覆盖 {}", source.id, key))?;
    }
    Ok(())
}

/// 覆盖项是否包含名称或有效非默认动作。
fn has_name_or_action(item: &ChannelOverride) -> bool {
    let action = item.action.trim().to_lowercase();
    item.new_name.is_some() || (!action.is_empty() && action != "default")
}

fn value_count(rules: &[NameRule]) -> usize {
    rules.iter().map(|rule| rule.values.len()).sum()
}

fn validate_rule(rule: &NameRule) -> Result<()> {
    if rule.values.is_empty() {
        bail!("至少需要一个匹配值");
    }
    if rule.replacement.len() > MAX_REPLACEMENT_BYTES {
        bail!("替换内容超过 {MAX_REPLACEMENT_BYTES} 字节");
    }
    if rule.replacement.chars().any(char::is_control) {
        bail!("替换内容不能包含控制字符");
    }
    for (index, value) in rule.values.iter().enumerate() {
        validate_value(value).with_context(|| format!("第 {} 个匹配值", index + 1))?;
    }
    Ok(())
}

fn validate_value(value: &NameValue) -> Result<()> {
    let kind = value.kind.trim().to_lowercase();
    if !matches!(
        kind.as_str(),
        "" | "literal" | "contains" | "wildcard" | "regex"
    ) {
        bail!("不支持的类型 {}", value.kind);
    }
    if value.pattern.trim().is_empty() {
        bail!("匹配模式不能为空");
    }
    if value.pattern.len() > MAX_PATTERN_BYTES {
        bail!("匹配模式超过 {MAX_PATTERN_BYTES} 字节");
    }
    if value.pattern.chars().any(char::is_control) {
        bail!("匹配模式不能包含控制字符");
    }
    compile_rule(&kind, &value.pattern)?;
    Ok(())
}

fn validate_override(key: &str, item: &ChannelOverride, source_mode: &str) -> Result<()> {
    validate_rule_key(key)?;
    if item.url_hash.len() != 64 || !item.url_hash.chars().all(|ch| ch.is_ascii_hexdigit()) {
        bail!("url_hash 必须是 64 位十六进制");
    }
    if item.tvg_id.len() > MAX_KEY_BYTES
        || item.name.len() > MAX_KEY_BYTES
        || item.group.len() > MAX_KEY_BYTES
    {
        bail!("频道元数据超过 {MAX_KEY_BYTES} 字节");
    }
    if let Some(name) = &item.new_name {
        if name.trim().is_empty() {
            bail!("频道新名称不能为空");
        }
        if name.chars().count() > MAX_FINAL_NAME_CHARS {
            bail!("频道新名称超过 {MAX_FINAL_NAME_CHARS} 字符");
        }
        if name.chars().any(char::is_control) {
            bail!("频道新名称不能包含控制字符");
        }
    }
    let action = item.action.trim().to_lowercase();
    if !matches!(action.as_str(), "" | "default" | "keep" | "exclude") {
        bail!("不支持的动作 {}", item.action);
    }
    if let Some(target) = &item.target_group {
        if target.mode.chars().any(char::is_control) {
            bail!("频道目标方式不能包含控制字符");
        }
        let mode = target.mode.trim().to_lowercase();
        if !matches!(mode.as_str(), "map" | "existing" | "new") {
            bail!("频道目标方式不支持 {}", target.mode);
        }
        if target.value.trim().is_empty() {
            bail!("频道目标分组不能为空");
        }
        if target.value.chars().any(char::is_control) {
            bail!("频道目标分组不能包含控制字符");
        }
        if target.value.len() > MAX_KEY_BYTES {
            bail!("频道目标分组超过 {MAX_KEY_BYTES} 字节");
        }
        if source_mode.trim() != "sync" && mode != "map" {
            bail!("聚合源不能使用「并入已有组」或「新建组」频道目标");
        }
    }
    let has_action = !action.is_empty() && action != "default";
    if item.new_name.is_none() && !has_action && item.target_group.is_none() {
        bail!("频道覆盖至少需要新名称、保留/排除动作或单独目标");
    }
    Ok(())
}

pub(crate) fn validate_rule_key(key: &str) -> Result<()> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        bail!("规则键长度无效");
    }
    if let Some(hash) = key.strip_prefix("url:") {
        if hash.len() != 64 || !hash.chars().all(|ch| ch.is_ascii_hexdigit()) {
            bail!("url 规则键格式无效");
        }
        return Ok(());
    }
    if !(key.starts_with("id:") || key.starts_with("name:")) {
        bail!("规则键必须以 id:、name: 或 url: 开头");
    }
    let Some((_, suffix)) = key.rsplit_once('#') else {
        bail!("规则键缺少 URL 后缀");
    };
    if suffix.len() != 8 || !suffix.chars().all(|ch| ch.is_ascii_hexdigit()) {
        bail!("规则键的 URL 后缀无效");
    }
    Ok(())
}

type Indexed<'a> = (&'a str, &'a ChannelOverride);

/// 覆盖索引。精确键优先，其次 URL、`tvg-id` + 原名、原名 + 原分组回退。
pub struct OverrideIndex<'a> {
    by_key: HashMap<&'a str, Indexed<'a>>,
    by_url: HashMap<&'a str, Vec<Indexed<'a>>>,
    by_id_name: HashMap<(String, String), Vec<Indexed<'a>>>,
    by_name_group: HashMap<(String, String), Vec<Indexed<'a>>>,
}

/// 覆盖查找结果。
pub enum LookupResult<'a> {
    Found {
        key: &'a str,
        item: &'a ChannelOverride,
    },
    /// 多个覆盖命中同一频道。携带候选键，供统计使用。
    Ambiguous {
        keys: Vec<&'a str>,
    },
    None,
}

impl<'a> OverrideIndex<'a> {
    pub fn new(map: &'a BTreeMap<String, ChannelOverride>) -> Self {
        let mut by_key = HashMap::new();
        let mut by_url: HashMap<&str, Vec<Indexed<'_>>> = HashMap::new();
        let mut by_id_name: HashMap<(String, String), Vec<Indexed<'_>>> = HashMap::new();
        let mut by_name_group: HashMap<(String, String), Vec<Indexed<'_>>> = HashMap::new();
        for (key, item) in map {
            by_key.insert(key.as_str(), (key.as_str(), item));
            if !item.url_hash.is_empty() {
                by_url
                    .entry(item.url_hash.as_str())
                    .or_default()
                    .push((key.as_str(), item));
            }
            if !item.tvg_id.is_empty() && !item.name.is_empty() {
                by_id_name
                    .entry((item.tvg_id.clone(), item.name.to_lowercase()))
                    .or_default()
                    .push((key.as_str(), item));
            }
            if item.tvg_id.is_empty() && !item.name.is_empty() {
                by_name_group
                    .entry((item.name.to_lowercase(), item.group.to_lowercase()))
                    .or_default()
                    .push((key.as_str(), item));
            }
        }
        Self {
            by_key,
            by_url,
            by_id_name,
            by_name_group,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    pub fn lookup(&self, parts: &RefParts) -> LookupResult<'a> {
        if let Some((key, item)) = self.by_key.get(parts.key.as_str()).copied() {
            return LookupResult::Found { key, item };
        }
        if let Some(candidates) = self.by_url.get(parts.url_hash.as_str()) {
            if candidates.len() == 1 {
                let (key, item) = candidates[0];
                if tvg_compatible(item, parts) {
                    return LookupResult::Found { key, item };
                }
                return LookupResult::Ambiguous { keys: vec![key] };
            }
            return LookupResult::Ambiguous {
                keys: candidates.iter().map(|(key, _)| *key).collect(),
            };
        }
        if !parts.tvg_id.is_empty() && !parts.name.is_empty() {
            let key = (parts.tvg_id.clone(), parts.name.to_lowercase());
            if let Some(candidates) = self.by_id_name.get(&key) {
                if candidates.len() == 1 {
                    let (key, item) = candidates[0];
                    return LookupResult::Found { key, item };
                }
                return LookupResult::Ambiguous {
                    keys: candidates.iter().map(|(key, _)| *key).collect(),
                };
            }
        }
        if parts.tvg_id.is_empty() && !parts.name.is_empty() {
            let key = (parts.name.to_lowercase(), parts.group.to_lowercase());
            if let Some(candidates) = self.by_name_group.get(&key) {
                if candidates.len() == 1 {
                    let (key, item) = candidates[0];
                    return LookupResult::Found { key, item };
                }
                return LookupResult::Ambiguous {
                    keys: candidates.iter().map(|(key, _)| *key).collect(),
                };
            }
        }
        LookupResult::None
    }
}

fn tvg_compatible(item: &ChannelOverride, parts: &RefParts) -> bool {
    item.tvg_id.is_empty()
        || parts.tvg_id.is_empty()
        || item.tvg_id.eq_ignore_ascii_case(&parts.tvg_id)
}

/// 名称与动作解析结果。
#[derive(Debug, Clone)]
pub struct Resolution {
    pub key: String,
    pub name: String,
    pub rule: Option<RuleRef>,
    pub from_override: bool,
    pub empty: bool,
    pub action: Action,
    pub matched_override: bool,
    pub override_key: Option<String>,
    pub ambiguous: bool,
}

/// 频道覆盖匹配结果。
pub struct MatchedOverride<'a> {
    pub action: Action,
    pub target: Option<&'a ChannelGroupTarget>,
    pub key: Option<&'a str>,
    pub ambiguous: bool,
}

/// 一个源的解析器。
pub struct Resolver<'a> {
    rules: CompiledRules,
    global_rules: CompiledRules,
    overrides: OverrideIndex<'a>,
}

impl<'a> Resolver<'a> {
    pub fn new(source: &'a PlaylistSource, global_rules: &[NameRule]) -> Self {
        Self {
            rules: CompiledRules::new(&source.name_rules),
            global_rules: CompiledRules::with_scope(global_rules, RuleScope::Global),
            overrides: OverrideIndex::new(&source.channel_overrides),
        }
    }

    pub fn from_parts(
        rules: &[NameRule],
        global_rules: &[NameRule],
        overrides: &'a BTreeMap<String, ChannelOverride>,
    ) -> Self {
        Self {
            rules: CompiledRules::new(rules),
            global_rules: CompiledRules::with_scope(global_rules, RuleScope::Global),
            overrides: OverrideIndex::new(overrides),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.global_rules.is_empty() && self.overrides.is_empty()
    }

    pub fn warnings(&self) -> &[String] {
        &self.rules.warnings
    }

    pub fn resolve_entry(&self, entry: &Entry, original_group: &str) -> Resolution {
        let parts = RefParts::from_entry(entry, original_group);
        self.resolve_parts(&parts, &upstream_name(entry))
    }

    /// 只解析名称规则，不含频道级覆盖。源级命中后不回退全局。
    pub fn resolve_name(&self, upstream: &str) -> ResolvedName {
        let resolved = self.rules.resolve(upstream);
        if resolved.rule.is_some() {
            return resolved;
        }
        let global = self.global_rules.resolve(upstream);
        if global.rule.is_some() {
            global
        } else {
            resolved
        }
    }

    pub fn resolve_parts(&self, parts: &RefParts, upstream: &str) -> Resolution {
        let lookup = self.overrides.lookup(parts);
        let (action, matched_override, override_key, ambiguous, override_name) = match lookup {
            LookupResult::Found { key, item } => (
                Action::parse(&item.action),
                true,
                Some(key.to_string()),
                false,
                item.new_name.as_deref(),
            ),
            LookupResult::Ambiguous { .. } => (Action::Default, false, None, true, None),
            LookupResult::None => (Action::Default, false, None, false, None),
        };
        if let Some(name) = override_name {
            let (name, empty) = sanitize_name(name, upstream);
            return Resolution {
                key: parts.key.clone(),
                name,
                rule: None,
                from_override: true,
                empty,
                action,
                matched_override,
                override_key,
                ambiguous,
            };
        }
        let resolved = self.resolve_name(upstream);
        Resolution {
            key: parts.key.clone(),
            name: resolved.name,
            rule: resolved.rule,
            from_override: false,
            empty: resolved.empty,
            action,
            matched_override,
            override_key,
            ambiguous,
        }
    }

    /// 只算动作，供选择层使用。返回动作、匹配的覆盖键、是否歧义。
    pub fn action_entry(
        &self,
        entry: &Entry,
        original_group: &str,
    ) -> (Action, Option<&'a str>, bool) {
        let parts = RefParts::from_entry(entry, original_group);
        self.action_parts(&parts)
    }

    pub fn action_parts(&self, parts: &RefParts) -> (Action, Option<&'a str>, bool) {
        let matched = self.matched_parts(parts);
        (matched.action, matched.key, matched.ambiguous)
    }

    /// 一次查找同时返回动作与频道单独目标。
    pub fn matched_parts(&self, parts: &RefParts) -> MatchedOverride<'a> {
        match self.overrides.lookup(parts) {
            LookupResult::Found { key, item } => MatchedOverride {
                action: Action::parse(&item.action),
                target: item.target_group.as_ref(),
                key: Some(key),
                ambiguous: false,
            },
            LookupResult::Ambiguous { .. } => MatchedOverride {
                action: Action::Default,
                target: None,
                key: None,
                ambiguous: true,
            },
            LookupResult::None => MatchedOverride {
                action: Action::Default,
                target: None,
                key: None,
                ambiguous: false,
            },
        }
    }

    /// 歧义查找命中的候选覆盖键。只用于统计，不应用。
    pub fn ambiguous_keys(&self, parts: &RefParts) -> Vec<&'a str> {
        match self.overrides.lookup(parts) {
            LookupResult::Ambiguous { keys } => keys,
            _ => Vec::new(),
        }
    }
}

/// 输出可见性索引。按源构建一次，供渲染与 EPG 复用。
pub struct OutputIndex<'a> {
    sources: HashMap<&'a str, OverrideIndex<'a>>,
}

impl<'a> OutputIndex<'a> {
    pub fn new(config: &'a Config) -> Self {
        let mut sources = HashMap::new();
        for source in &config.playlist.sources {
            if !source.channel_overrides.is_empty() {
                sources.insert(
                    source.id.as_str(),
                    OverrideIndex::new(&source.channel_overrides),
                );
            }
        }
        Self { sources }
    }

    /// 频道是否应从输出中隐藏。歧义时保留输出，避免误隐藏。
    pub fn hidden(&self, channel: &Channel) -> bool {
        if channel.source_id.trim().is_empty() {
            return false;
        }
        let Some(index) = self.sources.get(channel.source_id.as_str()) else {
            return false;
        };
        let parts = RefParts::from_channel(channel);
        matches!(
            index.lookup(&parts),
            LookupResult::Found { item, .. } if Action::parse(&item.action) == Action::Exclude
        )
    }
}

/// 删除频道时移除匹配该频道的覆盖。返回是否删除。
///
/// 用与输出派生相同的查找逻辑，包含 URL/名称回退。
pub fn remove_override_for_channel(source: &mut PlaylistSource, channel: &Channel) -> bool {
    let parts = RefParts::from_channel(channel);
    let key = {
        let index = OverrideIndex::new(&source.channel_overrides);
        match index.lookup(&parts) {
            LookupResult::Found { key, .. } => Some(key.to_string()),
            LookupResult::Ambiguous { .. } | LookupResult::None => None,
        }
    };
    key.and_then(|key| source.channel_overrides.remove(&key))
        .is_some()
}

/// 保存前重算托管频道名称。返回发生变化的字段数。
///
/// 只处理 `sync` 源与 `sync_follow=true` 的频道。`source_name` 为空时先以
/// 当前名称作为上游基线。没有规则的源只恢复被旧规则改过的名称。
pub fn reapply_sync_names(config: &mut Config) -> usize {
    let mut updates: Vec<(String, String, String, String, String, Option<String>)> = Vec::new();
    {
        let global_rules = &config.playlist.name_rules;
        for source in &config.playlist.sources {
            if source.mode != "sync" {
                continue;
            }
            let has_rules = !source.name_rules.is_empty()
                || !source.channel_overrides.is_empty()
                || !global_rules.is_empty();
            let resolver = Resolver::new(source, global_rules);
            for group in &config.groups {
                for channel in &group.channels {
                    if channel.source_id != source.id || !channel.sync_follow {
                        continue;
                    }
                    if !has_rules && channel.source_name.trim().is_empty() {
                        continue;
                    }
                    let upstream = if channel.source_name.trim().is_empty() {
                        channel.name.clone()
                    } else {
                        channel.source_name.clone()
                    };
                    if upstream.trim().is_empty() {
                        continue;
                    }
                    let name = if resolver.is_empty() {
                        upstream.clone()
                    } else {
                        let parts = RefParts::from_channel(channel);
                        let resolved = resolver.resolve_parts(&parts, &upstream);
                        if resolved.name.trim().is_empty() {
                            upstream.clone()
                        } else {
                            resolved.name
                        }
                    };
                    let renamed = !upstream.trim().is_empty()
                        && !name.trim().is_empty()
                        && upstream.trim() != name.trim();
                    let baseline = match channel
                        .extra
                        .get(SOURCE_TVG_NAME_KEY)
                        .and_then(Value::as_str)
                    {
                        Some(value) => value.to_string(),
                        None => channel
                            .extra
                            .get("tvg_name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                    };
                    let tvg_name = if renamed {
                        name.trim().to_string()
                    } else {
                        baseline.clone()
                    };
                    let marker = renamed.then_some(baseline);
                    let current_tvg = channel
                        .extra
                        .get("tvg_name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let current_marker = channel
                        .extra
                        .get(SOURCE_TVG_NAME_KEY)
                        .and_then(Value::as_str);
                    if channel.source_name != upstream
                        || channel.name != name
                        || current_tvg != tvg_name
                        || current_marker != marker.as_deref()
                    {
                        updates.push((
                            group.id.clone(),
                            channel.id.clone(),
                            upstream,
                            name,
                            tvg_name,
                            marker,
                        ));
                    }
                }
            }
        }
    }
    let mut changed = 0usize;
    for (gid, cid, source_name, name, tvg_name, marker) in updates {
        let Some(group) = config.groups.iter_mut().find(|group| group.id == gid) else {
            continue;
        };
        let Some(channel) = group.channels.iter_mut().find(|channel| channel.id == cid) else {
            continue;
        };
        if channel.source_name != source_name {
            channel.source_name = source_name;
            changed += 1;
        }
        if channel.name != name {
            channel.name = name;
            changed += 1;
        }
        let current_tvg = channel
            .extra
            .get("tvg_name")
            .and_then(Value::as_str)
            .unwrap_or("");
        if current_tvg != tvg_name {
            if tvg_name.is_empty() {
                channel.extra.remove("tvg_name");
            } else {
                channel
                    .extra
                    .insert("tvg_name".to_string(), Value::String(tvg_name));
            }
            changed += 1;
        }
        let current_marker = channel
            .extra
            .get(SOURCE_TVG_NAME_KEY)
            .and_then(Value::as_str);
        if current_marker != marker.as_deref() {
            match marker {
                Some(value) => {
                    channel
                        .extra
                        .insert(SOURCE_TVG_NAME_KEY.to_string(), Value::String(value));
                }
                None => {
                    channel.extra.remove(SOURCE_TVG_NAME_KEY);
                }
            }
            changed += 1;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::{Channel, PlaylistSource};

    fn entry(name: &str, tvg_id: &str, group: &str, url: &str) -> Entry {
        Entry {
            name: name.into(),
            tvg_id: if tvg_id.is_empty() {
                None
            } else {
                Some(tvg_id.into())
            },
            group_title: Some(group.into()),
            url: url.into(),
            ..Entry::default()
        }
    }

    fn source(rules: Vec<NameRule>) -> PlaylistSource {
        PlaylistSource {
            id: "s1".into(),
            name_rules: rules,
            ..PlaylistSource::default()
        }
    }

    fn rule(kind: &str, pattern: &str, replacement: &str) -> NameRule {
        NameRule::single(kind, pattern, replacement)
    }

    #[test]
    fn literal_replaces_whole_name() {
        let rules = CompiledRules::new(&[rule("literal", "CCTV-1", "央视一套")]);
        let got = rules.resolve("cctv-1");
        assert_eq!(got.name, "央视一套");
        assert_eq!(got.rule.map(|rule| rule.index), Some(0));
        assert_eq!(got.rule.map(|rule| rule.scope), Some(RuleScope::Source));
        assert!(!got.empty);
        assert_eq!(rules.resolve("CCTV-1 HD").name, "CCTV-1 HD");
    }

    #[test]
    fn contains_replaces_first_substring() {
        let rules = CompiledRules::new(&[rule("contains", "高清", "")]);
        assert_eq!(rules.resolve("湖南卫视高清").name, "湖南卫视");
    }

    #[test]
    fn wildcard_captures_stars() {
        let rules = CompiledRules::new(&[rule("wildcard", "*高清*", "$1$2")]);
        assert_eq!(rules.resolve("湖南卫视高清频道").name, "湖南卫视频道");
        assert_eq!(rules.resolve("高清频道").name, "频道");
    }

    #[test]
    fn regex_expands_capture() {
        let rules = CompiledRules::new(&[rule("regex", r"^CCTV-(\d+) HD$", "CCTV-$1")]);
        assert_eq!(rules.resolve("CCTV-5 HD").name, "CCTV-5");
    }

    #[test]
    fn regex_supports_lookahead() {
        let rules = CompiledRules::new(&[rule("regex", r"^CCTV-(\d+)(?= HD$)", "CCTV-$1")]);
        assert_eq!(rules.resolve("CCTV-5 HD").name, "CCTV-5");
        assert_eq!(rules.resolve("CCTV-5 SD").name, "CCTV-5 SD");
    }

    #[test]
    fn regex_supports_negative_lookahead() {
        let rules = CompiledRules::new(&[rule("regex", r"^(?!.*备用).+$", "直播")]);
        assert_eq!(rules.resolve("CCTV-1").name, "直播");
        assert_eq!(rules.resolve("CCTV-1 备用").name, "CCTV-1 备用");
    }

    #[test]
    fn regex_supports_lookbehind_and_backreference() {
        let rules = CompiledRules::new(&[rule("regex", r"(?<=^)(\w+)-\1$", "重复")]);
        assert_eq!(rules.resolve("CCTV-CCTV").name, "重复");
        assert_eq!(rules.resolve("CCTV-1").name, "CCTV-1");
    }

    #[test]
    fn regex_backtrack_limit_treats_rule_as_miss() {
        let rules = CompiledRules::new(&[rule("regex", r"^(?=.*b)(a+)+$", "命中")]);
        let input = format!("{}bc", "a".repeat(40));
        assert_eq!(rules.resolve(&input).name, input);
    }

    #[test]
    fn first_match_wins() {
        let rules = CompiledRules::new(&[
            rule("literal", "CCTV-1", "一"),
            rule("literal", "CCTV-1", "二"),
        ]);
        assert_eq!(rules.resolve("CCTV-1").name, "一");
        assert_eq!(rules.resolve("CCTV-1").rule.map(|rule| rule.index), Some(0));
    }

    #[test]
    fn invalid_rule_keeps_original_index() {
        let rules =
            CompiledRules::new(&[rule("regex", "(", "坏"), rule("literal", "CCTV-1", "好")]);
        assert_eq!(rules.resolve("CCTV-1").name, "好");
        assert_eq!(rules.resolve("CCTV-1").rule.map(|rule| rule.index), Some(1));
    }

    #[test]
    fn empty_result_falls_back() {
        let rules = CompiledRules::new(&[rule("regex", r"^CCTV-1$", "")]);
        let got = rules.resolve("CCTV-1");
        assert_eq!(got.name, "CCTV-1");
        assert!(got.empty);
    }

    #[test]
    fn global_rule_applies_after_source_miss() {
        let ent = entry("CCTV-1", "a", "央视", "http://up/1.m3u8");
        let src = source(Vec::new());
        let resolver = Resolver::new(&src, &[rule("literal", "CCTV-1", "央视一套")]);
        let got = resolver.resolve_entry(&ent, "央视");
        assert_eq!(got.name, "央视一套");
        assert_eq!(
            got.rule,
            Some(RuleRef {
                scope: RuleScope::Global,
                index: 0,
                value_index: 0,
            })
        );
    }

    #[test]
    fn source_rule_stops_global_fallback() {
        let ent = entry("CCTV-1", "a", "央视", "http://up/1.m3u8");
        let src = source(vec![rule("literal", "CCTV-1", "源名")]);
        let resolver = Resolver::new(&src, &[rule("literal", "CCTV-1", "全局名")]);
        let got = resolver.resolve_entry(&ent, "央视");
        assert_eq!(got.name, "源名");
        assert_eq!(
            got.rule,
            Some(RuleRef {
                scope: RuleScope::Source,
                index: 0,
                value_index: 0,
            })
        );
    }

    #[test]
    fn empty_source_rule_does_not_fall_through_to_global() {
        let ent = entry("CCTV-1", "a", "央视", "http://up/1.m3u8");
        let src = source(vec![rule("regex", r"^CCTV-1$", "")]);
        let resolver = Resolver::new(&src, &[rule("literal", "CCTV-1", "全局名")]);
        let got = resolver.resolve_entry(&ent, "央视");
        assert_eq!(got.name, "CCTV-1");
        assert!(got.empty);
        assert_eq!(got.rule.map(|rule| rule.scope), Some(RuleScope::Source));
    }

    #[test]
    fn empty_input_skips_rules() {
        let rules = CompiledRules::new(&[rule("wildcard", "*", "新名")]);
        assert_eq!(rules.resolve("").name, "");
    }

    #[test]
    fn rule_key_is_independent_of_sibling_count() {
        let one = entry("新闻", "", "央视", "http://up/1.m3u8");
        let two = entry("新闻HD", "", "央视", "http://up/2.m3u8");
        let key_one = rule_key(&one, "央视");
        let key_two = rule_key(&two, "央视");
        assert_ne!(key_one, key_two);
        assert!(key_one.contains('#'));
        assert_eq!(key_one, rule_key(&one, "央视"));
    }

    #[test]
    fn override_exact_key_wins() {
        let ent = entry("CCTV-1", "cctv1", "央视", "http://up/1.m3u8");
        let mut src = source(Vec::new());
        let key = rule_key(&ent, "央视");
        src.channel_overrides.insert(
            key.clone(),
            ChannelOverride {
                tvg_id: "cctv1".into(),
                name: "CCTV-1".into(),
                group: "央视".into(),
                url_hash: url_hash(&ent.url),
                new_name: Some("央视一套".into()),
                action: "keep".into(),
                target_group: None,
            },
        );
        let resolver = Resolver::new(&src, &[]);
        let got = resolver.resolve_entry(&ent, "央视");
        assert_eq!(got.name, "央视一套");
        assert_eq!(got.action, Action::Keep);
        assert!(got.matched_override);
    }

    #[test]
    fn override_falls_back_to_url_after_rename() {
        let old = entry("旧名", "", "央视", "http://up/1.m3u8");
        let new = entry("新名", "", "央视", "http://up/1.m3u8");
        let mut src = source(Vec::new());
        src.channel_overrides.insert(
            rule_key(&old, "央视"),
            ChannelOverride {
                tvg_id: String::new(),
                name: "旧名".into(),
                group: "央视".into(),
                url_hash: url_hash(&old.url),
                new_name: Some("固定名".into()),
                action: String::new(),
                target_group: None,
            },
        );
        let resolver = Resolver::new(&src, &[]);
        let got = resolver.resolve_entry(&new, "央视");
        assert_eq!(got.name, "固定名");
        assert!(got.matched_override);
    }

    #[test]
    fn override_does_not_transfer_to_sibling_after_delete() {
        let survivor = entry("新闻", "x", "央视", "http://up/1.m3u8");
        let deleted = entry("新闻HD", "x", "央视", "http://up/2.m3u8");
        let mut src = source(Vec::new());
        src.channel_overrides.insert(
            rule_key(&deleted, "央视"),
            ChannelOverride {
                tvg_id: "x".into(),
                name: "新闻HD".into(),
                group: "央视".into(),
                url_hash: url_hash(&deleted.url),
                new_name: None,
                action: "exclude".into(),
                target_group: None,
            },
        );
        let resolver = Resolver::new(&src, &[]);
        let got = resolver.resolve_entry(&survivor, "央视");
        assert_eq!(got.action, Action::Default);
        assert!(!got.matched_override);
    }

    #[test]
    fn validate_rejects_bad_regex() {
        let mut src = source(vec![rule("regex", "(", "x")]);
        assert!(validate_source(&src).is_err());
        src.name_rules = vec![rule("regex", "^ok$", "x")];
        assert!(validate_source(&src).is_ok());
    }

    #[test]
    fn validate_rejects_bad_override_key() {
        let mut src = source(Vec::new());
        src.channel_overrides.insert(
            "id:nohash".into(),
            ChannelOverride {
                url_hash: url_hash("http://up/1.m3u8"),
                action: "exclude".into(),
                ..ChannelOverride::default()
            },
        );
        assert!(validate_source(&src).is_err());
    }

    #[test]
    fn reapply_restores_name_after_rule_removed() {
        let mut config = Config::default();
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        let mut group = crate::config::model::Group {
            id: "g1".into(),
            ..Default::default()
        };
        group.channels.push(Channel {
            id: "c1".into(),
            name: "旧名".into(),
            source_name: "上游名".into(),
            source_id: "s1".into(),
            source_key: "id:c1".into(),
            ..Channel::default()
        });
        config.groups.push(group);
        let changed = reapply_sync_names(&mut config);
        assert!(changed > 0);
        assert_eq!(config.groups[0].channels[0].name, "上游名");
    }

    #[test]
    fn reapply_applies_global_rule() {
        let mut config = Config::default();
        config
            .playlist
            .name_rules
            .push(rule("literal", "上游名", "全局名"));
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        let mut group = crate::config::model::Group {
            id: "g1".into(),
            ..Default::default()
        };
        group.channels.push(Channel {
            id: "c1".into(),
            name: "旧名".into(),
            source_name: "上游名".into(),
            source_id: "s1".into(),
            source_key: "id:c1".into(),
            ..Channel::default()
        });
        config.groups.push(group);
        let changed = reapply_sync_names(&mut config);
        assert!(changed > 0);
        assert_eq!(config.groups[0].channels[0].name, "全局名");
    }

    #[test]
    fn reapply_follows_rename_in_epg_name_and_restores_it() {
        let mut config = Config::default();
        config
            .playlist
            .name_rules
            .push(rule("literal", "上游名", "全局名"));
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        let mut group = crate::config::model::Group {
            id: "g1".into(),
            ..Default::default()
        };
        let mut channel = Channel {
            id: "c1".into(),
            name: "上游名".into(),
            source_name: "上游名".into(),
            source_id: "s1".into(),
            source_key: "id:c1".into(),
            ..Channel::default()
        };
        channel
            .extra
            .insert("tvg_name".into(), Value::String("上游Tvg".into()));
        group.channels.push(channel);
        config.groups.push(group);
        reapply_sync_names(&mut config);
        let channel = &config.groups[0].channels[0];
        assert_eq!(channel.name, "全局名");
        assert_eq!(channel.extra["tvg_name"], "全局名");
        assert_eq!(channel.extra["source_tvg_name"], "上游Tvg");

        config.playlist.name_rules.clear();
        reapply_sync_names(&mut config);
        let channel = &config.groups[0].channels[0];
        assert_eq!(channel.name, "上游名");
        assert_eq!(channel.extra["tvg_name"], "上游Tvg");
        assert!(!channel.extra.contains_key("source_tvg_name"));
    }

    #[test]
    fn output_index_hides_excluded_channel() {
        let ent = entry("CCTV-1", "cctv1", "央视", "http://up/1.m3u8");
        let mut config = Config::default();
        let mut src = source(Vec::new());
        src.channel_overrides.insert(
            rule_key(&ent, "央视"),
            ChannelOverride {
                tvg_id: "cctv1".into(),
                name: "CCTV-1".into(),
                group: "央视".into(),
                url_hash: url_hash(&ent.url),
                new_name: None,
                action: "exclude".into(),
                target_group: None,
            },
        );
        config.playlist.sources.push(src);
        let mut channel = Channel {
            id: "c1".into(),
            name: "CCTV-1".into(),
            url: ent.url.clone(),
            source_id: "s1".into(),
            source_key: "id:cctv1".into(),
            ..Channel::default()
        };
        channel
            .extra
            .insert("tvg_id".into(), Value::String("cctv1".into()));
        channel
            .extra
            .insert("group_title".into(), Value::String("央视".into()));
        let index = OutputIndex::new(&config);
        assert!(index.hidden(&channel));
    }

    #[test]
    fn channel_quality_keys_fallback_matches_rule_key() {
        let mut channel = Channel {
            id: "c1".into(),
            name: "CCTV-1".into(),
            source_name: "CCTV-1".into(),
            url: "https://example.test/c1.m3u8".into(),
            source_id: "s1".into(),
            source_key: "id:cctv1".into(),
            ..Channel::default()
        };
        channel
            .extra
            .insert("tvg_id".into(), Value::String("cctv1".into()));
        channel
            .extra
            .insert("group_title".into(), Value::String("央视".into()));
        let (primary, fallback, url_key) = channel_quality_keys(&channel);
        assert_eq!(fallback, channel_rule_key(&channel));
        assert_eq!(primary, format!("id:cctv1#{}", url_suffix(&channel.url)));
        assert_eq!(url_key, format!("url:{}", address_hash(&channel.url)));
    }

    #[test]
    fn address_hash_ignores_dollar_suffix() {
        assert_eq!(
            address_hash("http://up/a.m3u8$高清"),
            address_hash("http://up/a.m3u8")
        );
        assert_ne!(
            url_hash("http://up/a.m3u8$高清"),
            url_hash("http://up/a.m3u8")
        );
    }

    #[test]
    fn quality_url_key_ignores_dollar_suffix() {
        let channel = Channel {
            id: "c1".into(),
            name: "CCTV-1".into(),
            source_name: "CCTV-1".into(),
            url: "http://up/a.m3u8$高清".into(),
            source_id: "s1".into(),
            ..Channel::default()
        };
        let (_, _, url_key) = channel_quality_keys(&channel);
        assert_eq!(url_key, format!("url:{}", address_hash("http://up/a.m3u8")));
    }

    #[test]
    fn url_source_key_does_not_keep_old_address() {
        let old = "http://up/old.m3u8";
        let channel = Channel {
            id: "c1".into(),
            url: "http://up/new.m3u8".into(),
            source_id: "s1".into(),
            source_key: format!("url:{}", url_hash(old)),
            ..Channel::default()
        };
        let (primary, fallback, url_key) = channel_quality_keys(&channel);
        let old_key = format!("url:{}", url_hash(old));
        assert_ne!(primary, old_key);
        assert_ne!(fallback, old_key);
        assert_ne!(url_key, old_key);
    }

    fn target_override(mode: &str, value: &str) -> ChannelOverride {
        ChannelOverride {
            url_hash: "a".repeat(64),
            target_group: Some(ChannelGroupTarget {
                mode: mode.into(),
                value: value.into(),
            }),
            ..ChannelOverride::default()
        }
    }

    #[test]
    fn channel_target_override_validates_and_limits_mode() {
        let mut src = source(Vec::new());
        src.channel_overrides
            .insert("id:a#0123abcd".into(), target_override("map", "体育"));
        assert!(validate_source(&src).is_ok(), "聚合源允许映射目标");

        let mut bad_mode = src.clone();
        bad_mode
            .channel_overrides
            .insert("id:b#0123abcd".into(), target_override("merge", "体育"));
        assert!(validate_source(&bad_mode).is_err());

        let mut empty_value = src.clone();
        empty_value
            .channel_overrides
            .insert("id:c#0123abcd".into(), target_override("map", "   "));
        assert!(validate_source(&empty_value).is_err());

        let mut control_value = src.clone();
        control_value
            .channel_overrides
            .insert("id:g#0123abcd".into(), target_override("map", "体育\u{7}"));
        let error = validate_source(&control_value).expect_err("控制字符应拒绝");
        assert!(format!("{error:#}").contains("控制字符"), "{error:#}");

        let mut control_whitespace = src.clone();
        control_whitespace
            .channel_overrides
            .insert("id:h#0123abcd".into(), target_override("map\n", "体育\n"));
        let error = validate_source(&control_whitespace).expect_err("空白控制字符应拒绝");
        assert!(format!("{error:#}").contains("控制字符"), "{error:#}");

        let mut aggregate_existing = src.clone();
        aggregate_existing
            .channel_overrides
            .insert("id:d#0123abcd".into(), target_override("existing", "g1"));
        assert!(validate_source(&aggregate_existing).is_err());

        let mut sync = src.clone();
        sync.mode = "sync".into();
        sync.channel_overrides
            .insert("id:e#0123abcd".into(), target_override("existing", "g1"));
        sync.channel_overrides
            .insert("id:f#0123abcd".into(), target_override("new", "新组"));
        assert!(validate_source(&sync).is_ok());
    }

    #[test]
    fn channel_target_quota_is_independent_from_overrides() {
        let mut targets_only = source(Vec::new());
        for index in 0..=MAX_CHANNEL_TARGET_GROUPS {
            targets_only.channel_overrides.insert(
                format!("id:t{index}#00000000"),
                target_override("map", "体育"),
            );
        }
        let error = validate_source(&targets_only).expect_err("目标超过上限应拒绝");
        assert!(
            format!("{error:#}").contains("频道单独目标超过"),
            "{error:#}"
        );

        let mut overrides_only = source(Vec::new());
        for index in 0..=MAX_CHANNEL_OVERRIDES {
            overrides_only.channel_overrides.insert(
                format!("id:o{index}#00000000"),
                ChannelOverride {
                    url_hash: "b".repeat(64),
                    action: "keep".into(),
                    ..ChannelOverride::default()
                },
            );
        }
        let error = validate_source(&overrides_only).expect_err("覆盖超过上限应拒绝");
        assert!(format!("{error:#}").contains("频道覆盖超过"), "{error:#}");

        let mut both = source(Vec::new());
        for index in 0..MAX_CHANNEL_TARGET_GROUPS {
            both.channel_overrides.insert(
                format!("id:t{index}#00000000"),
                target_override("map", "体育"),
            );
        }
        for index in 0..MAX_CHANNEL_OVERRIDES {
            both.channel_overrides.insert(
                format!("id:o{index}#00000000"),
                ChannelOverride {
                    url_hash: "b".repeat(64),
                    action: "keep".into(),
                    ..ChannelOverride::default()
                },
            );
        }
        assert!(
            validate_source(&both).is_ok(),
            "两类设置各自 5000 条时应允许共存"
        );
    }

    fn multi_rule(values: &[(&str, &str)], replacement: &str) -> NameRule {
        NameRule {
            values: values
                .iter()
                .map(|(kind, pattern)| NameValue {
                    kind: (*kind).into(),
                    pattern: (*pattern).into(),
                })
                .collect(),
            replacement: replacement.into(),
        }
    }

    #[test]
    fn multi_value_rule_matches_first_value_with_its_own_kind() {
        let rules = CompiledRules::new(&[multi_rule(
            &[("literal", "CCTV1"), ("regex", r"^CCTV-(\d+) HD$")],
            "新$1",
        )]);
        let literal = rules.resolve("CCTV1");
        assert_eq!(literal.name, "新$1", "整名不展开捕获组");
        assert_eq!(
            literal.rule.map(|rule| rule.value_index),
            Some(0),
            "命中第 1 个值"
        );

        let regex = rules.resolve("CCTV-5 HD");
        assert_eq!(regex.name, "新5", "正则用自己的捕获组展开");
        assert_eq!(regex.rule.map(|rule| rule.value_index), Some(1));
        assert_eq!(regex.rule.map(|rule| rule.index), Some(0));
    }

    #[test]
    fn multi_value_rule_uses_value_order() {
        let literal_first = CompiledRules::new(&[multi_rule(
            &[("literal", "CCTV-5"), ("regex", r"^CCTV-(\d+)$")],
            "X$1",
        )]);
        let got = literal_first.resolve("CCTV-5");
        assert_eq!(got.name, "X$1");
        assert_eq!(got.rule.map(|rule| rule.value_index), Some(0));

        let got = literal_first.resolve("CCTV-6");
        assert_eq!(got.name, "X6");
        assert_eq!(got.rule.map(|rule| rule.value_index), Some(1));
    }

    #[test]
    fn empty_value_result_stops_later_values_and_global() {
        let ent = entry("CCTV-1", "a", "央视", "http://up/1.m3u8");
        let src = source(vec![multi_rule(
            &[("regex", r"^CCTV-1$"), ("literal", "CCTV-1")],
            "",
        )]);
        let resolver = Resolver::new(&src, &[rule("literal", "CCTV-1", "全局名")]);
        let got = resolver.resolve_entry(&ent, "央视");
        assert_eq!(got.name, "CCTV-1");
        assert!(got.empty);
        assert_eq!(got.rule.map(|rule| rule.scope), Some(RuleScope::Source));
        assert_eq!(got.rule.map(|rule| rule.value_index), Some(0));
    }

    #[test]
    fn invalid_value_is_skipped_and_keeps_index() {
        let rules =
            CompiledRules::new(&[multi_rule(&[("regex", "("), ("literal", "CCTV-1")], "好")]);
        assert!(
            rules
                .warnings
                .iter()
                .any(|item| item.contains("第 1 条规则的第 1 个匹配值无效")),
            "{:?}",
            rules.warnings
        );
        let got = rules.resolve("CCTV-1");
        assert_eq!(got.name, "好");
        assert_eq!(got.rule.map(|rule| rule.value_index), Some(1));
    }

    #[test]
    fn invalid_kind_is_skipped_and_other_values_work() {
        let rules = CompiledRules::new(&[multi_rule(
            &[("unknown", "CCTV-1"), ("literal", "CCTV-1")],
            "好",
        )]);
        assert!(
            rules
                .warnings
                .iter()
                .any(|item| item.contains("第 1 条规则的第 1 个匹配值无效")),
            "{:?}",
            rules.warnings
        );
        assert_eq!(rules.resolve("CCTV-1").name, "好");
    }

    #[test]
    fn empty_values_rule_is_skipped_and_keeps_rule_index() {
        let rules = CompiledRules::new(&[
            NameRule {
                values: Vec::new(),
                replacement: "坏".into(),
            },
            rule("literal", "CCTV-1", "好"),
        ]);
        assert!(
            rules
                .warnings
                .iter()
                .any(|item| item.contains("至少需要一个匹配值")),
            "{:?}",
            rules.warnings
        );
        let got = rules.resolve("CCTV-1");
        assert_eq!(got.name, "好");
        assert_eq!(got.rule.map(|rule| rule.index), Some(1));
    }

    #[test]
    fn multi_value_rule_validates_each_value_with_index() {
        let mut src = source(vec![multi_rule(
            &[("literal", "CCTV-1"), ("regex", "")],
            "新名",
        )]);
        let error = validate_source(&src).expect_err("空模式应拒绝");
        let text = format!("{error:#}");
        assert!(text.contains("第 1 条名称规则"), "{text}");
        assert!(text.contains("第 2 个匹配值"), "{text}");
        assert!(text.contains("匹配模式不能为空"), "{text}");

        src.name_rules = vec![NameRule {
            values: Vec::new(),
            replacement: String::new(),
        }];
        let error = validate_source(&src).expect_err("空值列表应拒绝");
        assert!(format!("{error:#}").contains("至少需要一个匹配值"));

        src.name_rules = vec![multi_rule(&[("literal", "A"), ("bad-kind", "B")], "")];
        let error = validate_source(&src).expect_err("未知类型应拒绝");
        let text = format!("{error:#}");
        assert!(text.contains("第 2 个匹配值"), "{text}");
        assert!(text.contains("不支持的类型"), "{text}");
    }

    #[test]
    fn values_total_limit_counts_per_rule_list() {
        let mut rules = Vec::new();
        for index in 0..MAX_NAME_RULES {
            let values = if index == 0 {
                vec![("literal", "a"); 5]
            } else {
                vec![("literal", "a"); 4]
            };
            rules.push(multi_rule(&values, "x"));
        }
        assert_eq!(value_count(&rules), MAX_VALUES_TOTAL + 1);
        let mut src = source(rules.clone());
        let error = validate_source(&src).expect_err("总数应拒绝");
        assert!(format!("{error:#}").contains("匹配值总数超过"));
        let error = validate_rules(&rules, "全局名称规则").expect_err("总数应拒绝");
        assert!(format!("{error:#}").contains("匹配值总数超过"));

        rules[0].values.truncate(4);
        src.name_rules = rules.clone();
        assert!(validate_source(&src).is_ok(), "正好 256 个值应允许");
        assert!(validate_rules(&rules, "全局名称规则").is_ok());
    }

    #[test]
    fn many_values_stay_within_match_budget() {
        let values: Vec<NameValue> = (0..MAX_VALUES_TOTAL)
            .map(|index| NameValue {
                kind: "literal".into(),
                pattern: format!("频道-{index}"),
            })
            .collect();
        let rules = CompiledRules::new(&[NameRule {
            values,
            replacement: "目标".into(),
        }]);
        let start = std::time::Instant::now();
        for index in 0..200 {
            assert_eq!(rules.resolve(&format!("频道-{index}")).name, "目标");
            assert_eq!(
                rules.resolve(&format!("不匹配-{index}")).name,
                format!("不匹配-{index}")
            );
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "256 个值匹配 400 个名称耗时过长：{:?}",
            start.elapsed()
        );
    }
}

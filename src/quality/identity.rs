//! 质量任务队列的身份指纹、计划哈希与错误文本清洗。

use std::collections::BTreeMap;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::model::{Channel, ChannelOverride, Config, Group, NameRule, PlaylistSource};
use crate::quality::task_store::{PendingPayload, PendingRow};
use crate::subscription::PlannedGroup;

/// 当前 pending 载荷版本。
pub const PENDING_PAYLOAD_VERSION: u32 = 1;

/// pending 行类型。决定身份键取计划键还是现有键。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingKind {
    New,
    UrlChange,
}

impl PendingKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::New => "new",
            Self::UrlChange => "url_change",
        }
    }

    /// 从存储值恢复类型。未知值返回 `None`。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "new" => Some(Self::New),
            "url_change" => Some(Self::UrlChange),
            _ => None,
        }
    }
}

/// 候选指纹的输入字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FingerprintInput<'a> {
    pub source_id: &'a str,
    pub incarnation: &'a str,
    pub identity_key: &'a str,
    pub canonical_url: &'a str,
    pub headers_digest: &'a str,
    pub proxy_digest: &'a str,
    pub rule_hash: &'a str,
    pub probe_fingerprint: &'a str,
}

/// 按给定顺序编码多段字节。每段写 u64 小端长度，再写内容。
pub fn encode_length_prefixed(fields: &[&[u8]]) -> Vec<u8> {
    let capacity = fields.iter().map(|field| 8 + field.len()).sum();
    let mut encoded = Vec::with_capacity(capacity);
    for field in fields {
        encoded.extend_from_slice(&(field.len() as u64).to_le_bytes());
        encoded.extend_from_slice(field);
    }
    encoded
}

/// 计算 SHA-256，返回小写十六进制。
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// 计算候选指纹。顺序见 Spec §6.2。
pub fn candidate_fingerprint(input: &FingerprintInput<'_>) -> String {
    let fields = encode_length_prefixed(&[
        input.source_id.as_bytes(),
        input.incarnation.as_bytes(),
        input.identity_key.as_bytes(),
        input.canonical_url.as_bytes(),
        input.headers_digest.as_bytes(),
        input.proxy_digest.as_bytes(),
        input.rule_hash.as_bytes(),
        input.probe_fingerprint.as_bytes(),
    ]);
    let mut payload = b"quality-ledger:v1".to_vec();
    payload.extend_from_slice(&fields);
    sha256_hex(&payload)
}

/// 按当前配置重新计算 pending 候选指纹。
///
/// 源不存在、载荷缺少 URL 变化旧频道或构造失败时返回空串。
pub fn pending_candidate_fingerprint(
    config: &Config,
    pending: &PendingRow,
    payload: &PendingPayload,
    ffprobe_ready: bool,
) -> String {
    let Some(source) = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == pending.source_id)
    else {
        return String::new();
    };
    let Ok(Some(candidate)) =
        crate::quality::worker::pending_candidate(config, source, pending, payload)
    else {
        return String::new();
    };
    let key = identity_key(pending.kind, &pending.planned_key, &pending.existing_key);
    crate::quality::worker::candidate_fingerprint_for(
        &pending.source_id,
        &pending.incarnation,
        key,
        &candidate,
        config,
        ffprobe_ready,
    )
}

/// 按 pending 类型选择身份键。判定前身份保持稳定。
pub fn identity_key<'a>(kind: PendingKind, planned_key: &'a str, existing_key: &'a str) -> &'a str {
    match kind {
        PendingKind::New => planned_key,
        PendingKind::UrlChange => existing_key,
    }
}

#[derive(Serialize)]
struct PlanProjection<'a> {
    source: SourceProjection<'a>,
    playlist: PlaylistProjection<'a>,
    groups: Vec<GroupProjection<'a>>,
}

#[derive(Serialize)]
struct SourceProjection<'a> {
    id: &'a str,
    url: &'a str,
    mode: &'a str,
    group_map: &'a BTreeMap<String, String>,
    group_mode: &'a str,
    merge_group: &'a str,
    unlisted_groups: &'a str,
    include: &'a [String],
    exclude: &'a [String],
    group_include: &'a BTreeMap<String, Vec<String>>,
    group_prefix: &'a str,
    position: &'a str,
    max_channels: u64,
    merge_into: &'a BTreeMap<String, String>,
    merge_new: &'a BTreeMap<String, String>,
    name_rules: &'a [NameRule],
    channel_overrides: &'a BTreeMap<String, ChannelOverride>,
}

#[derive(Serialize)]
struct PlaylistProjection<'a> {
    global_exclude: &'a [String],
    name_rules: &'a [NameRule],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    group_matches: Vec<GroupMatchProjection<'a>>,
}

#[derive(Serialize)]
struct GroupMatchProjection<'a> {
    id: &'a str,
    target_group: &'a str,
    target_name: &'a str,
    access: &'a str,
    #[serde(skip_serializing_if = "slice_is_empty")]
    groups: &'a [String],
    include: &'a [String],
    exclude: &'a [String],
    quality: Option<&'a crate::config::model::QualityOverride>,
}

fn slice_is_empty<T>(value: &[T]) -> bool {
    value.is_empty()
}

#[derive(Serialize)]
struct GroupProjection<'a> {
    id: &'a str,
    name: &'a str,
    origin: &'a str,
    source_id: &'a str,
    source_group: &'a str,
    channels: Vec<ChannelProjection<'a>>,
}

#[derive(Serialize)]
struct ChannelProjection<'a> {
    id: &'a str,
    source_id: &'a str,
    source_key: &'a str,
    sync_follow: bool,
    url: &'a str,
}

/// 全局匹配规则是否把指定分组作为该源的目标。
pub(crate) fn rule_targets_group(config: &Config, source: &PlaylistSource, group_id: &str) -> bool {
    let id = group_id.trim();
    !id.is_empty()
        && config.playlist.group_matches.iter().any(|rule| {
            rule.target_group.trim() == id
                && rule.matches_source(source)
                && config
                    .groups
                    .iter()
                    .any(|group| group.id == id && group.origin != "sync")
        })
}

/// 分组是否与源规划相关：归属该源、包含该源频道或被显式目标引用。
pub(crate) fn related_group(config: &Config, group: &Group, source: &PlaylistSource) -> bool {
    group.source_id == source.id
        || group
            .channels
            .iter()
            .any(|channel| channel.source_id == source.id)
        || source.references_group_id(&group.id)
        || rule_targets_group(config, source, &group.id)
}

/// 定位 pending 的目标分组。缺少同步标记时退回显式 id 或同来源同名分组。
pub(crate) fn pending_target_group<'a>(
    config: &'a Config,
    source: &PlaylistSource,
    planned: &PlannedGroup,
) -> Option<&'a Group> {
    if let Some(index) = crate::subscription::find_target_group(&config.groups, source, planned) {
        return Some(&config.groups[index]);
    }
    if planned.target.starts_with("mgid:") {
        return None;
    }
    if !planned.merge_id.is_empty() {
        return config.group(&planned.merge_id);
    }
    // 只有默认分组目标允许按名称或原分组回退。显式或频道目标只认同步标记。
    if !(planned.target.starts_with("group:") || planned.target.starts_with("merge:")) {
        return None;
    }
    config.groups.iter().find(|group| {
        group.origin == "sync"
            && group.source_id == source.id
            && (group.name == planned.name
                || (!planned.original.is_empty() && group.source_group == planned.original))
    })
}

/// 定位 URL 变化 pending 对应的现有频道。优先按 id，再按源内稳定键。
pub(crate) fn locate_existing_channel<'a>(
    config: &'a Config,
    source: &PlaylistSource,
    row: &PendingRow,
) -> Option<(&'a Group, &'a Channel)> {
    if let Some(group) = config
        .groups
        .iter()
        .find(|group| group.id == row.existing_gid)
    {
        if let Some(channel) = group
            .channels
            .iter()
            .find(|channel| channel.id == row.existing_cid)
        {
            if (channel.source_id.is_empty() || channel.source_id == source.id)
                && (row.existing_key.is_empty()
                    || channel.source_key.is_empty()
                    || channel.source_key == row.existing_key)
            {
                return Some((group, channel));
            }
        }
    }
    if !row.existing_key.is_empty() {
        for group in &config.groups {
            if let Some(channel) = group.channels.iter().find(|channel| {
                !channel.source_id.is_empty()
                    && channel.source_id == source.id
                    && !channel.source_key.is_empty()
                    && channel.source_key == row.existing_key
            }) {
                return Some((group, channel));
            }
        }
    }
    None
}

/// 计算规划相关配置的指纹。不含质量、调度、缓存与 worker 字段。
///
/// 只纳入该源自身的规划字段、全局过滤/名称规则与相关分组及该源频道。
pub fn plan_hash(config: &Config, source: &PlaylistSource) -> String {
    let projection = PlanProjection {
        source: SourceProjection {
            id: &source.id,
            url: &source.url,
            mode: &source.mode,
            group_map: &source.group_map,
            group_mode: &source.group_mode,
            merge_group: &source.merge_group,
            unlisted_groups: &source.unlisted_groups,
            include: &source.include,
            exclude: &source.exclude,
            group_include: &source.group_include,
            group_prefix: &source.group_prefix,
            position: &source.position,
            max_channels: source.max_channels,
            merge_into: &source.merge_into,
            merge_new: &source.merge_new,
            name_rules: &source.name_rules,
            channel_overrides: &source.channel_overrides,
        },
        playlist: PlaylistProjection {
            global_exclude: &config.playlist.global_exclude,
            name_rules: &config.playlist.name_rules,
            group_matches: config
                .playlist
                .group_matches
                .iter()
                .filter(|rule| {
                    rule.matches_source(source)
                        && config.groups.iter().any(|group| {
                            group.id == rule.target_group.trim() && group.origin != "sync"
                        })
                })
                .map(|rule| {
                    let target = config
                        .groups
                        .iter()
                        .find(|group| group.id == rule.target_group.trim());
                    GroupMatchProjection {
                        id: &rule.id,
                        target_group: rule.target_group.trim(),
                        target_name: target.map(|group| group.name.as_str()).unwrap_or(""),
                        access: target.map(|group| group.access.as_str()).unwrap_or(""),
                        groups: &rule.groups,
                        include: &rule.include,
                        exclude: &rule.exclude,
                        quality: target.and_then(|group| group.quality.as_ref()),
                    }
                })
                .collect(),
        },
        groups: config
            .groups
            .iter()
            .filter(|group| related_group(config, group, source))
            .map(|group| GroupProjection {
                id: &group.id,
                name: &group.name,
                origin: &group.origin,
                source_id: &group.source_id,
                source_group: &group.source_group,
                channels: group
                    .channels
                    .iter()
                    .filter(|channel| channel.source_id == source.id)
                    .map(|channel| ChannelProjection {
                        id: &channel.id,
                        source_id: &channel.source_id,
                        source_key: &channel.source_key,
                        sync_follow: channel.sync_follow,
                        url: &channel.url,
                    })
                    .collect(),
            })
            .collect(),
    };
    let body = serde_json::to_vec(&projection).expect("规划投影序列化不会失败");
    let mut payload = b"tvb-plan-hash-v1".to_vec();
    payload.extend_from_slice(&encode_length_prefixed(&[&body]));
    sha256_hex(&payload)
}

/// 返回 URL 段的结束位置。不是 URL 时返回 `None`。
fn url_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start;
    if !bytes.get(index).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    index += 1;
    while let Some(&byte) = bytes.get(index) {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.') {
            index += 1;
        } else {
            break;
        }
    }
    if !bytes
        .get(index..)
        .is_some_and(|rest| rest.starts_with(b"://"))
    {
        return None;
    }
    index += 3;
    while let Some(&byte) = bytes.get(index) {
        if byte.is_ascii_whitespace() || matches!(byte, b'"' | b'\'' | b'<' | b'>') {
            break;
        }
        index += 1;
    }
    Some(index)
}

/// 移除 URL 段，折叠空白，截断到 160 字符。
pub fn sanitize_error_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut cleaned = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if let Some(end) = url_end(bytes, index) {
            index = end;
            continue;
        }
        let ch = text[index..].chars().next().expect("合法 UTF-8");
        cleaned.push(ch);
        index += ch.len_utf8();
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(160).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::{Config, PlaylistSource};

    #[test]
    fn fingerprint_uses_length_prefix_boundaries() {
        let mk = |source_id: &'static str, incarnation: &'static str| FingerprintInput {
            source_id,
            incarnation,
            identity_key: "k",
            canonical_url: "http://a/1",
            headers_digest: "",
            proxy_digest: "",
            rule_hash: "r",
            probe_fingerprint: "p",
        };
        assert_ne!(
            candidate_fingerprint(&mk("ab", "c")),
            candidate_fingerprint(&mk("a", "bc"))
        );
    }

    #[test]
    fn fingerprint_changes_with_every_field() {
        let fp = |v: [&str; 8]| {
            candidate_fingerprint(&FingerprintInput {
                source_id: v[0],
                incarnation: v[1],
                identity_key: v[2],
                canonical_url: v[3],
                headers_digest: v[4],
                proxy_digest: v[5],
                rule_hash: v[6],
                probe_fingerprint: v[7],
            })
        };
        let base = ["s", "i", "k", "u", "h", "p", "r", "f"];
        let first = fp(base);
        for index in 0..8 {
            let mut changed = base;
            changed[index] = "changed";
            assert_ne!(fp(changed), first, "字段 {index} 未进入指纹");
        }
    }

    #[test]
    fn identity_key_selects_by_kind() {
        assert_eq!(
            identity_key(PendingKind::New, "planned", "existing"),
            "planned"
        );
        assert_eq!(
            identity_key(PendingKind::UrlChange, "planned", "existing"),
            "existing"
        );
    }

    #[test]
    fn plan_hash_tracks_planning_fields_only() {
        let config = Config::default();
        let source = PlaylistSource {
            id: "s1".into(),
            url: "http://up/list.m3u".into(),
            ..PlaylistSource::default()
        };
        let base = plan_hash(&config, &source);
        let mut quality_only = config.clone();
        quality_only.quality.rules.min_speed_mib = 9.0;
        quality_only.quality.interval_hours = 12;
        assert_eq!(plan_hash(&quality_only, &source), base);
        let mut url = source.clone();
        url.url = "http://up/other.m3u".into();
        assert_ne!(plan_hash(&config, &url), base);
        let mut mapped = source.clone();
        mapped.group_map.insert("新闻".into(), "资讯".into());
        assert_ne!(plan_hash(&config, &mapped), base);
    }

    #[test]
    fn plan_hash_is_scoped_to_source_groups_and_channels() {
        use crate::config::model::{Channel, Group};
        let mk_source = |id: &str| PlaylistSource {
            id: id.into(),
            url: format!("http://up/{id}.m3u"),
            mode: "sync".into(),
            ..PlaylistSource::default()
        };
        let mk_channel = |source_id: &str, id: &str, url: &str| Channel {
            id: id.into(),
            source_id: source_id.into(),
            source_key: format!("key-{id}"),
            url: url.into(),
            sync_follow: true,
            ..Channel::default()
        };
        let mut config = Config::default();
        let s1 = mk_source("s1");
        let s2 = mk_source("s2");
        config.playlist.sources.push(s1.clone());
        config.playlist.sources.push(s2.clone());
        config.groups.push(Group {
            id: "g1".into(),
            source_id: "s1".into(),
            channels: vec![mk_channel("s1", "c1", "http://up/1.m3u8")],
            ..Group::default()
        });
        config.groups.push(Group {
            id: "g2".into(),
            source_id: "s2".into(),
            channels: vec![mk_channel("s2", "c2", "http://up/2.m3u8")],
            ..Group::default()
        });
        config.groups.push(Group {
            id: "manual".into(),
            channels: vec![Channel {
                id: "mc".into(),
                url: "http://up/m.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let s1_hash = plan_hash(&config, &s1);
        let s2_hash = plan_hash(&config, &s2);

        let mut changed_s2 = config.clone();
        changed_s2.groups[1].channels[0].url = "http://up/2-new.m3u8".into();
        assert_eq!(plan_hash(&changed_s2, &s1), s1_hash);
        assert_ne!(plan_hash(&changed_s2, &s2), s2_hash);

        let mut changed_manual = config.clone();
        changed_manual.groups[2].channels[0].url = "http://up/m-new.m3u8".into();
        assert_eq!(plan_hash(&changed_manual, &s1), s1_hash);

        let mut merged = config.clone();
        merged.playlist.sources[0]
            .merge_into
            .insert("体育".into(), "g2".into());
        let merged_hash = plan_hash(&merged, &merged.playlist.sources[0]);
        assert_ne!(merged_hash, s1_hash);
        let mut renamed_ref = merged.clone();
        renamed_ref.groups[1].name = "改名".into();
        assert_ne!(
            plan_hash(&renamed_ref, &renamed_ref.playlist.sources[0]),
            merged_hash,
            "merge_into 引用的分组纳入本源规划哈希"
        );
    }

    #[test]
    fn error_text_is_redacted_and_bounded() {
        let clean = sanitize_error_text("connect http://user:secret@host/a?token=abc timeout");
        assert!(!clean.contains("user:secret"));
        assert!(!clean.contains("token=abc"));
        assert!(clean.chars().count() <= 160);
    }

    #[test]
    fn pending_kind_round_trips() {
        for kind in [PendingKind::New, PendingKind::UrlChange] {
            assert_eq!(PendingKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(PendingKind::parse("未知"), None);
    }

    #[test]
    fn error_text_collapses_whitespace_and_truncates() {
        let long = format!("  first\n\tsecond {}  ", "长".repeat(200));
        let clean = sanitize_error_text(&long);
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\t'));
        assert_eq!(clean.chars().count(), 160);
        assert_eq!(sanitize_error_text("  a \n b  "), "a b");
    }

    #[test]
    fn pending_target_group_does_not_fallback_for_channel_targets() {
        let mut config = Config::default();
        config.groups.push(Group {
            id: "news".into(),
            name: "新闻".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            source_group: "新闻".into(),
            ..Group::default()
        });
        let source = PlaylistSource {
            id: "s1".into(),
            mode: "sync".into(),
            ..PlaylistSource::default()
        };
        let planned = |target: &str, name: &str, merge_id: &str| PlannedGroup {
            original: "新闻".into(),
            target: target.into(),
            name: name.into(),
            merge_id: merge_id.into(),
            count: 1,
            quality: None,
        };
        assert!(
            pending_target_group(
                &config,
                &source,
                &planned("cmap:新闻\u{1f}专题", "专题", "")
            )
            .is_none(),
            "频道映射目标不能退回默认分组"
        );
        assert!(
            pending_target_group(&config, &source, &planned("new:专题", "专题", "")).is_none(),
            "新建组目标不能退回默认分组"
        );
        assert_eq!(
            pending_target_group(&config, &source, &planned("group:新闻", "新闻", ""))
                .map(|group| group.id.as_str()),
            Some("news"),
            "默认分组目标仍可回退"
        );
    }

    #[test]
    fn related_group_tracks_channel_existing_target_group() {
        use crate::config::model::{ChannelGroupTarget, ChannelOverride};
        let mut config = Config::default();
        let source = PlaylistSource {
            id: "s1".into(),
            url: "http://up/list.m3u".into(),
            ..PlaylistSource::default()
        };
        let mut referenced = Group {
            id: "g1".into(),
            name: "体育".into(),
            origin: "manual".into(),
            ..Group::default()
        };
        assert!(!related_group(&config, &referenced, &source));
        let mut source = source;
        source.channel_overrides.insert(
            "id:c1#0123abcd".into(),
            ChannelOverride {
                url_hash: "a".repeat(64),
                target_group: Some(ChannelGroupTarget {
                    mode: "existing".into(),
                    value: "g1".into(),
                }),
                ..ChannelOverride::default()
            },
        );
        config.groups.push(referenced.clone());
        assert!(related_group(&config, &referenced, &source));
        let before = plan_hash(&config, &source);
        referenced.name = "体育新名".into();
        config.groups[0] = referenced;
        assert_ne!(plan_hash(&config, &source), before);
    }

    #[test]
    fn plan_hash_golden_single_name_rules() {
        use crate::config::model::NameRule;
        let mut config = Config::default();
        let source = PlaylistSource {
            id: "s1".into(),
            url: "http://up/list.m3u".into(),
            name_rules: vec![NameRule::single("regex", r"^CCTV-(\d+)$", "CCTV$1")],
            ..PlaylistSource::default()
        };
        config.playlist.sources.push(source.clone());
        config.playlist.name_rules = vec![NameRule::single("literal", "测试", "新名")];
        assert_eq!(
            serde_json::to_string(&config.playlist.name_rules[0]).unwrap(),
            r#"{"kind":"literal","pattern":"测试","replacement":"新名"}"#
        );
        assert_eq!(
            plan_hash(&config, &source),
            "7e2e951705018565b686521559657d578b0fd059b8a3cbcd198be45ced252ddf"
        );
    }
}

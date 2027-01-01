//! 质量检测免检判定。
//!
//! 就近覆盖：频道 > 源频道 > 分组 > 源分组 > 源。

use serde_json::Value;

use crate::{
    config::model::{Channel, Config, Group, PlaylistSource},
    naming,
};

/// 免检来源层。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    Channel,
    SourceChannel,
    Group,
    SourceGroup,
    Source,
}

impl Layer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Channel => "channel",
            Self::SourceChannel => "source_channel",
            Self::Group => "group",
            Self::SourceGroup => "source_group",
            Self::Source => "source",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Inherit,
    Participate,
    Exempt,
}

fn decision(value: Option<bool>) -> Decision {
    match value {
        Some(true) => Decision::Participate,
        Some(false) => Decision::Exempt,
        None => Decision::Inherit,
    }
}

/// 物化频道的免检来源。保持 `Config` 入口，供外部调用。
pub fn channel(config: &Config, group: &Group, channel: &Channel) -> Option<Layer> {
    let source = if channel.source_id.is_empty() {
        None
    } else {
        config
            .playlist
            .sources
            .iter()
            .find(|source| source.id == channel.source_id)
    };
    channel_with_source(source, group, channel)
}

/// 物化频道的免检来源。调用方已定位源时使用，避免重复线性查找。
pub fn channel_with_source(
    source: Option<&PlaylistSource>,
    group: &Group,
    channel: &Channel,
) -> Option<Layer> {
    match decision(channel.quality.as_ref().and_then(|quality| quality.enabled)) {
        Decision::Exempt => return Some(Layer::Channel),
        Decision::Participate => return None,
        Decision::Inherit => {}
    }

    if let Some(source) = source {
        if !source.quality_channels.is_empty() {
            let (primary, fallback, url_key) = naming::channel_quality_keys(channel);
            // 旧版本可能保存了带 `$描述` 的完整 URL 键。
            let legacy_url = channel
                .url
                .contains('$')
                .then(|| format!("url:{}", naming::url_hash(&channel.url)));
            let value = source
                .quality_channels
                .get(&url_key)
                .or_else(|| {
                    legacy_url
                        .as_ref()
                        .and_then(|key| source.quality_channels.get(key))
                })
                .or_else(|| source.quality_channels.get(&primary))
                .or_else(|| source.quality_channels.get(&fallback));
            match decision(value.copied()) {
                Decision::Exempt => return Some(Layer::SourceChannel),
                Decision::Participate => return None,
                Decision::Inherit => {}
            }
        }
    }

    match decision(group.quality.as_ref().and_then(|quality| quality.enabled)) {
        Decision::Exempt => return Some(Layer::Group),
        Decision::Participate => return None,
        Decision::Inherit => {}
    }

    if let Some(source) = source {
        if !source.quality_groups.is_empty() {
            let upstream = channel
                .extra
                .get("group_title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !upstream.is_empty() {
                match decision(source.quality_groups.get(upstream).copied()) {
                    Decision::Exempt => return Some(Layer::SourceGroup),
                    Decision::Participate => return None,
                    Decision::Inherit => {}
                }
            }
        }
        match decision(source.quality.as_ref().and_then(|quality| quality.enabled)) {
            Decision::Exempt => return Some(Layer::Source),
            Decision::Participate => return None,
            Decision::Inherit => {}
        }
    }

    None
}

/// 同步门控新候选的免检来源。只用于尚未物化的频道。
pub fn candidate(
    source: &PlaylistSource,
    target: Option<&Group>,
    source_group: &str,
    rule_key: &str,
    url: &str,
) -> Option<Layer> {
    if !source.quality_channels.is_empty() {
        let url_key = format!("url:{}", naming::address_hash(url));
        match decision(source.quality_channels.get(&url_key).copied()) {
            Decision::Exempt => return Some(Layer::SourceChannel),
            Decision::Participate => return None,
            Decision::Inherit => {}
        }
        if url.contains('$') {
            let legacy = format!("url:{}", naming::url_hash(url));
            match decision(source.quality_channels.get(&legacy).copied()) {
                Decision::Exempt => return Some(Layer::SourceChannel),
                Decision::Participate => return None,
                Decision::Inherit => {}
            }
        }
    }

    match decision(source.quality_channels.get(rule_key).copied()) {
        Decision::Exempt => return Some(Layer::SourceChannel),
        Decision::Participate => return None,
        Decision::Inherit => {}
    }

    if let Some(group) = target {
        match decision(group.quality.as_ref().and_then(|quality| quality.enabled)) {
            Decision::Exempt => return Some(Layer::Group),
            Decision::Participate => return None,
            Decision::Inherit => {}
        }
    }

    let upstream = source_group.trim();
    if !upstream.is_empty() {
        match decision(source.quality_groups.get(upstream).copied()) {
            Decision::Exempt => return Some(Layer::SourceGroup),
            Decision::Participate => return None,
            Decision::Inherit => {}
        }
    }

    match decision(source.quality.as_ref().and_then(|quality| quality.enabled)) {
        Decision::Exempt => Some(Layer::Source),
        _ => None,
    }
}

/// `outcome` 供测试单独验证三态映射。
#[cfg(test)]
fn outcome_for(value: Option<bool>, layer: Layer) -> Option<Layer> {
    match decision(value) {
        Decision::Exempt => Some(layer),
        Decision::Participate | Decision::Inherit => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::QualityOverride;

    fn source(enabled: Option<bool>) -> PlaylistSource {
        PlaylistSource {
            id: "s1".into(),
            quality: enabled.map(|enabled| QualityOverride {
                enabled: Some(enabled),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn build_channel(source_id: &str) -> Channel {
        let mut channel = Channel {
            id: "c1".into(),
            source_id: source_id.into(),
            name: "CCTV-1".into(),
            url: "https://example/1.m3u8".into(),
            ..Default::default()
        };
        channel
            .extra
            .insert("tvg_id".into(), Value::String("cctv1".into()));
        channel
            .extra
            .insert("group_title".into(), Value::String("央视".into()));
        channel
    }

    #[test]
    fn channel_layer_wins_over_source() {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.playlist.sources.push(source(Some(false)));
        let mut group = Group::default();
        let mut item = build_channel("s1");
        item.quality = Some(QualityOverride {
            enabled: Some(true),
            ..Default::default()
        });
        group.channels.push(item);
        config.groups.push(group);
        let group = &config.groups[0];
        assert_eq!(channel(&config, group, &group.channels[0]), None);
    }

    #[test]
    fn source_channel_key_exempts() {
        let mut config = Config::default();
        config.quality.enabled = true;
        let mut source = source(None);
        let item = build_channel("s1");
        let (key, _, _) = naming::channel_quality_keys(&item);
        source.quality_channels.insert(key, false);
        config.playlist.sources.push(source);
        let mut group = Group::default();
        group.channels.push(item);
        config.groups.push(group);
        let group = &config.groups[0];
        assert_eq!(
            channel(&config, group, &group.channels[0]),
            Some(Layer::SourceChannel)
        );
    }

    #[test]
    fn url_key_wins_over_rule_key() {
        let mut config = Config::default();
        config.quality.enabled = true;
        let mut source = source(None);
        let item = build_channel("s1");
        let (primary, _, url_key) = naming::channel_quality_keys(&item);
        source.quality_channels.insert(primary, true);
        source.quality_channels.insert(url_key, false);
        config.playlist.sources.push(source);
        let mut group = Group::default();
        group.channels.push(item);
        config.groups.push(group);
        let group = &config.groups[0];
        assert_eq!(
            channel(&config, group, &group.channels[0]),
            Some(Layer::SourceChannel)
        );
    }

    #[test]
    fn url_key_survives_tvg_id_change() {
        let mut config = Config::default();
        config.quality.enabled = true;
        let mut source = source(None);
        let item = build_channel("s1");
        let (_, _, url_key) = naming::channel_quality_keys(&item);
        source.quality_channels.insert(url_key, false);
        config.playlist.sources.push(source);
        let mut changed = build_channel("s1");
        changed
            .extra
            .insert("tvg_id".into(), Value::String("new-id".into()));
        let mut group = Group::default();
        group.channels.push(changed);
        config.groups.push(group);
        let group = &config.groups[0];
        assert_eq!(
            channel(&config, group, &group.channels[0]),
            Some(Layer::SourceChannel)
        );
    }

    #[test]
    fn url_key_does_not_apply_to_new_url() {
        let mut config = Config::default();
        config.quality.enabled = true;
        let mut source = source(None);
        let item = build_channel("s1");
        let (_, _, url_key) = naming::channel_quality_keys(&item);
        source.quality_channels.insert(url_key, false);
        config.playlist.sources.push(source);
        let mut changed = build_channel("s1");
        changed.url = "https://example/new.m3u8".into();
        let mut group = Group::default();
        group.channels.push(changed);
        config.groups.push(group);
        let group = &config.groups[0];
        assert_eq!(channel(&config, group, &group.channels[0]), None);
    }

    #[test]
    fn legacy_full_url_key_with_dollar_suffix_exempts() {
        let mut config = Config::default();
        config.quality.enabled = true;
        let mut source = source(None);
        let mut item = build_channel("s1");
        item.url = "https://example/1.m3u8$高清".into();
        let full = format!("url:{}", naming::url_hash(&item.url));
        let address = format!("url:{}", naming::address_hash(&item.url));
        assert_ne!(full, address, "带描述的完整键与地址键不同");
        source.quality_channels.insert(full, false);
        config.playlist.sources.push(source);
        let mut group = Group::default();
        group.channels.push(item);
        config.groups.push(group);
        let group = &config.groups[0];
        assert_eq!(
            channel(&config, group, &group.channels[0]),
            Some(Layer::SourceChannel)
        );
    }

    #[test]
    fn candidate_legacy_full_url_key_exempts() {
        let mut source = source(None);
        let url = "https://example/1.m3u8$高清";
        source
            .quality_channels
            .insert(format!("url:{}", naming::url_hash(url)), false);
        assert_eq!(
            candidate(&source, None, "央视", "id:cctv1#abcd1234", url),
            Some(Layer::SourceChannel)
        );
    }

    #[test]
    fn url_only_key_exempts_materialized_channel() {
        let mut config = Config::default();
        config.quality.enabled = true;
        let mut source = source(None);
        // 上游没有名称与 tvg_id。计划键是 `url:<哈希>`；物化后 name 是合成值。
        let item = Channel {
            id: "c1".into(),
            source_id: "s1".into(),
            name: "频道-abc".into(),
            url: "https://example.test/only-url.m3u8".into(),
            ..Default::default()
        };
        source
            .quality_channels
            .insert(format!("url:{}", naming::url_hash(&item.url)), false);
        config.playlist.sources.push(source);
        let mut group = Group::default();
        group.channels.push(item);
        config.groups.push(group);
        let group = &config.groups[0];
        assert_eq!(
            channel(&config, group, &group.channels[0]),
            Some(Layer::SourceChannel)
        );
    }

    #[test]
    fn group_layer_wins_over_source_group() {
        let mut config = Config::default();
        config.quality.enabled = true;
        let mut source = source(None);
        source.quality_groups.insert("央视".into(), false);
        config.playlist.sources.push(source);
        let group = Group {
            quality: Some(QualityOverride {
                enabled: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut group = group;
        group.channels.push(build_channel("s1"));
        config.groups.push(group);
        let group = &config.groups[0];
        assert_eq!(channel(&config, group, &group.channels[0]), None);
    }

    #[test]
    fn source_group_exempts_when_others_inherit() {
        let mut config = Config::default();
        config.quality.enabled = true;
        let mut source = source(None);
        source.quality_groups.insert("央视".into(), false);
        config.playlist.sources.push(source);
        let mut group = Group::default();
        group.channels.push(build_channel("s1"));
        config.groups.push(group);
        let group = &config.groups[0];
        assert_eq!(
            channel(&config, group, &group.channels[0]),
            Some(Layer::SourceGroup)
        );
    }

    #[test]
    fn source_level_exempts() {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.playlist.sources.push(source(Some(false)));
        let mut group = Group::default();
        group.channels.push(build_channel("s1"));
        config.groups.push(group);
        let group = &config.groups[0];
        assert_eq!(
            channel(&config, group, &group.channels[0]),
            Some(Layer::Source)
        );
    }

    #[test]
    fn manual_channel_inherits_participation() {
        let group = Group::default();
        let channel = Channel {
            id: "m".into(),
            offline_on_fail: Some(false),
            ..Default::default()
        };
        assert_eq!(channel_with_source(None, &group, &channel), None);
    }

    #[test]
    fn manual_channel_can_be_explicitly_exempt() {
        let group = Group {
            quality: Some(QualityOverride {
                enabled: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let channel = Channel {
            id: "m".into(),
            quality: Some(QualityOverride {
                enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            channel_with_source(None, &group, &channel),
            Some(Layer::Channel)
        );
    }

    #[test]
    fn manual_channel_offline_true_can_inherit_exempt() {
        let group = Group {
            quality: Some(QualityOverride {
                enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        let channel = Channel {
            id: "m".into(),
            offline_on_fail: Some(true),
            ..Default::default()
        };
        assert_eq!(
            channel_with_source(None, &group, &channel),
            Some(Layer::Group)
        );
    }

    #[test]
    fn sync_channel_ignores_offline_on_fail() {
        let group = Group::default();
        let channel = Channel {
            id: "c".into(),
            source_id: "s1".into(),
            offline_on_fail: Some(false),
            ..Default::default()
        };
        assert_eq!(
            channel_with_source(Some(&source(None)), &group, &channel),
            None
        );
    }

    #[test]
    fn candidate_url_key_exempts() {
        let mut source = source(None);
        let url = "https://example/1.m3u8";
        source
            .quality_channels
            .insert(format!("url:{}", naming::url_hash(url)), false);
        assert_eq!(
            candidate(&source, None, "央视", "id:cctv1#abcd1234", url),
            Some(Layer::SourceChannel)
        );
    }

    #[test]
    fn candidate_url_key_participate_overrides_rule_exempt() {
        let mut source = source(None);
        let url = "https://example/1.m3u8";
        source
            .quality_channels
            .insert(format!("url:{}", naming::url_hash(url)), true);
        source
            .quality_channels
            .insert("id:cctv1#abcd1234".into(), false);
        assert_eq!(
            candidate(&source, None, "央视", "id:cctv1#abcd1234", url),
            None
        );
    }

    #[test]
    fn candidate_source_channel_exempts() {
        let mut source = source(None);
        source
            .quality_channels
            .insert("id:cctv1#abcd1234".into(), false);
        assert_eq!(
            candidate(
                &source,
                None,
                "央视",
                "id:cctv1#abcd1234",
                "https://example/1.m3u8"
            ),
            Some(Layer::SourceChannel)
        );
    }

    #[test]
    fn candidate_target_group_participates() {
        let mut source = source(Some(false));
        source.quality_groups.insert("央视".into(), false);
        let target = Group {
            quality: Some(QualityOverride {
                enabled: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            candidate(
                &source,
                Some(&target),
                "央视",
                "id:x#abcd1234",
                "https://example/1.m3u8"
            ),
            None
        );
    }

    #[test]
    fn toggle_mapping_is_three_state() {
        assert_eq!(outcome_for(Some(false), Layer::Group), Some(Layer::Group));
        assert_eq!(outcome_for(Some(true), Layer::Group), None);
        assert_eq!(outcome_for(None, Layer::Group), None);
    }

    #[test]
    fn layer_names_are_stable() {
        assert_eq!(Layer::SourceChannel.as_str(), "source_channel");
    }
}

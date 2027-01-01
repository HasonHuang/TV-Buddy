//! 订阅（M3U）渲染。
//!
//! 契约见 [`docs/design/03-http-contract.md`](../docs/design/03-http-contract.md) §5。
//! 证据：F-004、F-009、S-URL-02/04/07。
//!
//! 订阅有两种入口：用户订阅 `/sub/:token/playlist.m3u` 与分组订阅
//! `/sub/:token/:gid/playlist.m3u`。令牌即身份，范围由用户决定。
//! 全局 `/playlist.m3u` 与 `/{gid}/playlist.m3u` 已停用。

use std::collections::{BTreeMap, HashSet};

use crate::{
    config::{
        model::{Channel, Group, NameRule, PlaylistSource},
        Config,
    },
    health::Health,
    naming::{RefParts, Resolver},
    paths,
    quality::{
        rules::Reason,
        state::{url_hash, QualityState},
    },
    subs::{filter_decision, FilterItem, GroupRules},
};

/// 渲染某个用户的订阅。
///
/// 范围按用户的可见分组与频道过滤。管理员等同全部。
/// 归档组（`access = "archived"`）一律跳过：归档表示停播。
/// 开启「探测失败下线」的频道在最近一次探测失败时也跳过。
/// `token` 是该用户自己的访问令牌，会附到播放地址上。
pub fn render_user(
    config: &Config,
    user: &crate::users::User,
    base: &str,
    token: &str,
    health: Option<&Health>,
    quality: Option<&QualityState>,
) -> String {
    let epg_path = paths::sub(&format!("/{token}/epg.xml.gz"));
    let mut body = header(config, base, &epg_path);
    let output = crate::naming::OutputIndex::new(config);
    for group in &config.groups {
        if group.access == "archived" || !user.can_see_group(&group.id) {
            continue;
        }
        push_group(
            &mut body, config, user, group, base, token, health, quality, &output,
        );
    }
    body
}

/// 渲染某个分组的订阅 `/sub/:token/:gid/playlist.m3u`。
///
/// 规则与 [`render_user`] 相同：归档组、不可见频道与探测失败的频道都不进清单。
/// 分组不存在、已归档或对该用户不可见时返回 `None`。
pub fn render_user_group(
    config: &Config,
    user: &crate::users::User,
    base: &str,
    token: &str,
    health: Option<&Health>,
    quality: Option<&QualityState>,
    gid: &str,
) -> Option<String> {
    let group = config.groups.iter().find(|group| group.id == gid)?;
    if group.access == "archived" || !user.can_see_group(&group.id) {
        return None;
    }
    let epg_path = paths::sub(&format!("/{token}/epg.xml.gz"));
    let mut body = header(config, base, &epg_path);
    let output = crate::naming::OutputIndex::new(config);
    push_group(
        &mut body, config, user, group, base, token, health, quality, &output,
    );
    Some(body)
}

/// 把分组内用户可见且未下线的频道追加到清单。
// 处理器签名由路由参数决定。
#[allow(clippy::too_many_arguments)]
fn push_group(
    body: &mut String,
    config: &Config,
    user: &crate::users::User,
    group: &Group,
    base: &str,
    token: &str,
    health: Option<&Health>,
    quality: Option<&QualityState>,
    output: &crate::naming::OutputIndex<'_>,
) {
    for channel in crate::sort_view::ordered_channels(group) {
        if !user.can_see_channel(&group.id, &channel.id) {
            continue;
        }
        if output.hidden(channel)
            || offline(config, health, group, channel)
            || manual_hidden(config, quality, group, channel)
        {
            continue;
        }
        push_entry(body, group, channel, base, token);
    }
}

/// 手工频道是否因质量结果而不进订阅。
///
/// 同步频道失败时已由准入移出分组，这里只做防御性哈希检查。
/// 手工频道必须当前允许隐藏、结果失败且地址未变。`retain` 与 `action` 不参与判定。
pub(crate) fn manual_hidden(
    config: &Config,
    quality: Option<&QualityState>,
    group: &Group,
    channel: &Channel,
) -> bool {
    if !crate::quality::rules::manual_hide_allowed(config, group, channel) {
        return false;
    }
    let Some(entry) = quality.and_then(|quality| quality.get(&group.id, &channel.id)) else {
        return false;
    };
    if entry.url_hash != url_hash(&channel.url) {
        return false;
    }
    if entry.ok() {
        return false;
    }
    !matches!(entry.reason, Reason::ProbeError | Reason::Unknown)
}

fn offline(config: &Config, health: Option<&Health>, group: &Group, channel: &Channel) -> bool {
    // 质量启用时只读质量结果。两条路径不得同时生效。
    if config.quality.enabled || !config.health.enabled {
        return false;
    }
    // 与 `Config::offline_on_fail_for` 同序：频道级优先，缺省继承分组级。
    let enabled = channel.offline_on_fail.unwrap_or(group.offline_on_fail);
    enabled && health.is_some_and(|health| health.failed(&group.id, &channel.id))
}

/// 一个用户可见的频道，供面板「我的订阅」页展示。
#[derive(Debug, Clone)]
pub struct UserChannel {
    pub id: String,
    pub name: String,
    /// 播放地址。`passthrough` 组直接给上游地址。
    pub url: String,
}

/// 一个用户可见的分组。
#[derive(Debug, Clone)]
pub struct UserGroup {
    pub id: String,
    pub name: String,
    pub channels: Vec<UserChannel>,
}

/// 面板「我的订阅」用的可见范围。
///
/// 与 [`render_user`] 共用同一套判定（归档组跳过、分组可见、频道可见、
/// 探测失败下线、非 `passthrough` 都带令牌、`passthrough` 给上游地址），
/// 避免两处规则漂移。
pub fn user_view(
    config: &Config,
    user: &crate::users::User,
    base: &str,
    token: &str,
    health: Option<&Health>,
    quality: Option<&QualityState>,
) -> Vec<UserGroup> {
    let mut groups = Vec::new();
    let output = crate::naming::OutputIndex::new(config);
    for group in &config.groups {
        if group.access == "archived" || !user.can_see_group(&group.id) {
            continue;
        }
        let mut channels = Vec::new();
        for channel in crate::sort_view::ordered_channels(group) {
            if !user.can_see_channel(&group.id, &channel.id) {
                continue;
            }
            if output.hidden(channel)
                || offline(config, health, group, channel)
                || manual_hidden(config, quality, group, channel)
            {
                continue;
            }
            channels.push(UserChannel {
                id: channel.id.clone(),
                name: channel.name.clone(),
                url: entry_url(group, channel, base, token),
            });
        }
        if channels.is_empty() {
            continue;
        }
        groups.push(UserGroup {
            id: group.id.clone(),
            name: if group.name.is_empty() {
                group.id.clone()
            } else {
                group.name.clone()
            },
            channels,
        });
    }
    groups
}

/// `#EXTM3U`、EPG 发现头与自定义头行（S-URL-07、S-EPG-01）。
///
/// `epg_path` 是该用户自己的 EPG 地址，不带主机部分。
fn header(config: &Config, base: &str, epg_path: &str) -> String {
    let mut body = if config.epg.enabled {
        format!(
            "#EXTM3U x-tvg-url=\"{}{}\"\n",
            base.trim_end_matches('/'),
            epg_path
        )
    } else {
        String::from("#EXTM3U\n")
    };
    for line in &config.server.m3u_header_lines {
        body.push_str(line);
        body.push('\n');
    }
    body
}

/// 一个频道的播放地址。
///
/// `passthrough` 直接给上游原始地址，且不套 Token（S-URL-02、S-MODE-11）。
/// 其余组用路径令牌：`/api/play/token/<token>/<gid>/<cid>.<ext>`。
pub fn entry_url(group: &Group, channel: &Channel, base: &str, token: &str) -> String {
    if group.effective_mode(channel) == "passthrough" {
        return channel.url.clone();
    }
    let ext = if group.format == "mpd" { "mpd" } else { "m3u8" };
    let root = base.trim_end_matches('/');
    format!(
        "{root}{}",
        paths::play(&format!("/token/{token}/{}/{}.{ext}", group.id, channel.id))
    )
}

fn push_entry(body: &mut String, group: &Group, channel: &Channel, base: &str, token: &str) {
    let tvg_id = string_field(channel, "tvg_id").unwrap_or_else(|| channel.id.clone());
    let tvg_name = crate::naming::channel_epg_name(channel);
    let logo = string_field(channel, "logo")
        .or_else(|| string_field(channel, "tvg_logo"))
        .unwrap_or_default();
    let logo = paths::normalize_asset_url(&logo);
    let group_title = if group.name.is_empty() {
        group.id.clone()
    } else {
        group.name.clone()
    };

    body.push_str(&format!(
        "#EXTINF:-1 tvg-id=\"{}\" tvg-name=\"{}\" tvg-logo=\"{}\" group-title=\"{}\",{}\n",
        tvg_id, tvg_name, logo, group_title, channel.name
    ));

    body.push_str(&entry_url(group, channel, base, token));
    body.push('\n');
}

/// 读取频道上的未建模字符串字段（`tvg_id`、`tvg_name`、`logo`）。
fn string_field(channel: &Channel, key: &str) -> Option<String> {
    channel
        .extra
        .get(key)
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::model::Config;
    use crate::users::{Role, User};

    fn config_with(groups: Vec<Group>) -> Config {
        Config {
            groups,
            ..Config::default()
        }
    }

    fn group(id: &str, access: &str, mode: &str) -> Group {
        Group {
            id: id.into(),
            name: id.into(),
            access: access.into(),
            mode: mode.into(),
            channels: vec![Channel {
                id: "c1".into(),
                name: "C1".into(),
                url: "http://upstream/x.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        }
    }

    /// 能看见全部分组的管理员。
    fn admin() -> User {
        User {
            id: "u1".into(),
            username: "admin".into(),
            role: Role::Admin,
            password_hash: String::new(),
            allowed_group_ids: Vec::new(),
            channel_filter_enabled: false,
            allowed_channel_ids: Vec::new(),
            web_ui_access: true,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    /// 只看得见给定分组的普通用户。
    fn plain(groups: &[&str]) -> User {
        User {
            role: Role::User,
            allowed_group_ids: groups.iter().map(|id| id.to_string()).collect(),
            ..admin()
        }
    }

    #[test]
    fn archived_group_is_skipped() {
        let config = config_with(vec![
            group("g1", "public", "proxy"),
            group("g4", "archived", "proxy"),
        ]);
        let body = render_user(&config, &admin(), "http://host", "tok", None, None);
        assert!(body.contains("http://host/api/play/token/tok/g1/c1.m3u8"));
        assert!(!body.contains("?token="), "订阅条目不用查询参数");
        assert!(!body.contains("/g4/"), "归档组停播，不进订阅");
    }

    #[test]
    fn user_only_sees_allowed_groups() {
        let config = config_with(vec![
            group("g1", "public", "proxy"),
            group("g2", "public", "proxy"),
        ]);
        let body = render_user(&config, &plain(&["g1"]), "http://host", "tok", None, None);
        assert!(body.contains("/g1/"));
        assert!(!body.contains("/g2/"));
    }

    #[test]
    fn user_with_empty_allowed_groups_sees_all_groups() {
        let config = config_with(vec![
            group("g1", "public", "proxy"),
            group("g2", "public", "proxy"),
        ]);
        let body = render_user(&config, &plain(&[]), "http://host", "tok", None, None);
        assert!(body.contains("/g1/"));
        assert!(body.contains("/g2/"));
    }

    #[test]
    fn public_group_entry_has_token() {
        let config = config_with(vec![group("g3", "public", "proxy")]);
        let body = render_user(&config, &admin(), "http://host", "tok", None, None);
        assert!(body.contains("http://host/api/play/token/tok/g3/c1.m3u8\n"));
    }

    #[test]
    fn mixed_group_uses_channel_mode_for_entry_url() {
        let mut group = group("g1", "public", "rewrite");
        group.channels = vec![
            Channel {
                id: "inherit".into(),
                name: "跟随".into(),
                url: "http://upstream/inherit.m3u8".into(),
                ..Channel::default()
            },
            Channel {
                id: "direct".into(),
                name: "直通".into(),
                url: "http://upstream/direct.m3u8".into(),
                mode: Some("passthrough".into()),
                ..Channel::default()
            },
        ];
        let config = config_with(vec![group]);
        let body = render_user(&config, &admin(), "http://host", "tok", None, None);

        assert!(body.contains("http://host/api/play/token/tok/g1/inherit.m3u8"));
        assert!(body.contains("http://upstream/direct.m3u8"));
        assert!(!body.contains("/g1/direct.m3u8"));
    }

    #[test]
    fn passthrough_uses_upstream_url() {
        let config = config_with(vec![group("g5", "public", "passthrough")]);
        let body = render_user(&config, &admin(), "http://host", "tok", None, None);
        assert!(body.contains("http://upstream/x.m3u8"));
        assert!(!body.contains("/g5/c1"));
    }

    #[test]
    fn channel_logo_uses_static_prefix() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.groups[0].channels[0].extra.insert(
            "logo".into(),
            serde_json::Value::String("/logo/a.png".into()),
        );
        let body = render_user(&config, &admin(), "http://host", "tok", None, None);
        assert!(body.contains("tvg-logo=\"/static/logo/a.png\""));

        config.groups[0].channels[0].extra.insert(
            "logo".into(),
            serde_json::Value::String("https://cdn.example/a.png".into()),
        );
        let body = render_user(&config, &admin(), "http://host", "tok", None, None);
        assert!(body.contains("tvg-logo=\"https://cdn.example/a.png\""));
    }

    #[test]
    fn renamed_channel_uses_display_name_as_tvg_name() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        let channel = &mut config.groups[0].channels[0];
        channel.name = "央视一套".into();
        channel.source_name = "CCTV-1 高清".into();
        channel
            .extra
            .insert("tvg_name".into(), serde_json::Value::String("CCTV1".into()));
        let body = render_user(&config, &admin(), "http://host", "tok", None, None);
        assert!(body.contains("tvg-name=\"央视一套\""));
        assert!(body.contains(",央视一套\n"));
    }

    #[test]
    fn epg_header_points_at_own_subscription() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.epg.enabled = true;
        let body = render_user(&config, &admin(), "http://host/", "tok", None, None);
        let first = body.lines().next().unwrap();
        assert_eq!(
            first,
            "#EXTM3U x-tvg-url=\"http://host/sub/tok/epg.xml.gz\""
        );
    }

    #[test]
    fn epg_header_is_absent_when_disabled() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.epg.enabled = false;
        let body = render_user(&config, &admin(), "http://host", "tok", None, None);
        let first = body.lines().next().unwrap();
        assert_eq!(first, "#EXTM3U");
    }

    #[test]
    fn header_lines_are_emitted() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.server.m3u_header_lines = vec!["#EXTVLCOPT:http-user-agent=Rea/1.0".into()];
        let body = render_user(&config, &admin(), "http://host", "tok", None, None);
        let first = body.lines().nth(1).unwrap();
        assert_eq!(first, "#EXTVLCOPT:http-user-agent=Rea/1.0");
    }

    #[test]
    fn mpd_format_uses_mpd_ext() {
        let mut config = config_with(vec![group("g6", "public", "dash")]);
        config.groups[0].format = "mpd".into();
        let body = render_user(&config, &admin(), "http://host", "tok", None, None);
        assert!(body.contains("http://host/api/play/token/tok/g6/c1.mpd"));
    }

    #[test]
    fn user_view_matches_playlist_scope() {
        let config = config_with(vec![
            group("g1", "public", "proxy"),
            group("g2", "public", "proxy"),
            group("g4", "archived", "proxy"),
        ]);
        let groups = user_view(
            &config,
            &plain(&["g1", "g2"]),
            "http://host",
            "tok",
            None,
            None,
        );
        assert_eq!(groups.len(), 2, "归档组不进视图");
        assert_eq!(groups[0].id, "g1");
        assert_eq!(
            groups[0].channels[0].url,
            "http://host/api/play/token/tok/g1/c1.m3u8"
        );
    }

    #[test]
    fn user_view_skips_empty_groups() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.groups[0].channels.clear();
        assert!(user_view(&config, &admin(), "http://host", "tok", None, None).is_empty());
    }

    fn sort_view_group() -> Group {
        let channel = |id: &str, name: &str| Channel {
            id: id.into(),
            name: name.into(),
            url: format!("http://upstream/{id}.m3u8"),
            ..Channel::default()
        };
        Group {
            id: "g1".into(),
            name: "g1".into(),
            access: "public".into(),
            mode: "proxy".into(),
            channels: vec![
                channel("a", "A"),
                channel("x", "X"),
                channel("b", "B"),
                channel("a2", "a"),
            ],
            sort_view: Some(crate::config::model::SortView {
                items: vec![
                    crate::sort_view::item("B", "top"),
                    crate::sort_view::item("A", "bottom"),
                ],
            }),
            ..Group::default()
        }
    }

    fn entry_positions(body: &str, ids: &[&str]) -> Vec<usize> {
        ids.iter()
            .map(|id| {
                body.find(&format!("/{id}.m3u8"))
                    .unwrap_or_else(|| panic!("缺少频道 {id}"))
            })
            .collect()
    }

    #[test]
    fn sort_view_orders_all_subscription_views() {
        let config = config_with(vec![sort_view_group()]);
        let expected = vec!["b", "x", "a", "a2"];

        let body = render_user(&config, &admin(), "http://host", "tok", None, None);
        let positions = entry_positions(&body, &expected);
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{body}");

        let group_body =
            render_user_group(&config, &admin(), "http://host", "tok", None, None, "g1")
                .expect("分组可渲染");
        let positions = entry_positions(&group_body, &expected);
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "{group_body}"
        );

        let groups = user_view(&config, &admin(), "http://host", "tok", None, None);
        let order: Vec<&str> = groups[0]
            .channels
            .iter()
            .map(|channel| channel.id.as_str())
            .collect();
        assert_eq!(order, expected);
    }

    #[test]
    fn sort_view_keeps_relative_order_after_channel_filter() {
        let config = config_with(vec![sort_view_group()]);
        let mut viewer = plain(&["g1"]);
        viewer.channel_filter_enabled = true;
        viewer.allowed_channel_ids = vec!["g1/a".into(), "g1/x".into(), "g1/b".into()];
        let body = render_user(&config, &viewer, "http://host", "tok", None, None);
        assert!(!body.contains("/a2."), "被过滤频道不输出");
        let positions = entry_positions(&body, &["b", "x", "a"]);
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{body}");
        let groups = user_view(&config, &viewer, "http://host", "tok", None, None);
        let order: Vec<&str> = groups[0]
            .channels
            .iter()
            .map(|channel| channel.id.as_str())
            .collect();
        assert_eq!(order, vec!["b", "x", "a"]);
    }

    #[test]
    fn failed_probe_hides_channel_when_group_switch_is_on() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.groups[0].offline_on_fail = true;
        let health = Health::new();

        let body = render_user(&config, &admin(), "http://host", "tok", Some(&health), None);
        assert!(body.contains("/g1/"), "没有探测记录时按在线处理");

        health.record_for_test("g1", "c1", false);
        let body = render_user(&config, &admin(), "http://host", "tok", Some(&health), None);
        assert!(!body.contains("/g1/"), "探测失败后不进订阅");

        health.record_for_test("g1", "c1", true);
        let body = render_user(&config, &admin(), "http://host", "tok", Some(&health), None);
        assert!(body.contains("/g1/"), "探测成功后恢复");
    }

    #[test]
    fn channel_switch_overrides_group_switch() {
        let mut config = config_with(vec![
            group("g1", "public", "proxy"),
            group("g2", "public", "proxy"),
        ]);
        config.groups[0].offline_on_fail = true;
        config.groups[0].channels[0].offline_on_fail = Some(false);
        config.groups[1].channels[0].offline_on_fail = Some(true);

        let health = Health::new();
        health.record_for_test("g1", "c1", false);
        health.record_for_test("g2", "c1", false);

        let body = render_user(&config, &admin(), "http://host", "tok", Some(&health), None);
        assert!(body.contains("/g1/"), "频道级关闭覆盖分组级开启");
        assert!(!body.contains("/g2/"), "频道级开启覆盖分组级关闭");
    }

    #[test]
    fn offline_rule_requires_health_enabled() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.groups[0].offline_on_fail = true;
        config.health.enabled = false;
        let health = Health::new();
        health.record_for_test("g1", "c1", false);

        let body = render_user(&config, &admin(), "http://host", "tok", Some(&health), None);
        assert!(body.contains("/g1/"), "探测关闭时不下线");
    }

    #[test]
    fn user_view_applies_offline_rule() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.groups[0].offline_on_fail = true;
        let health = Health::new();
        health.record_for_test("g1", "c1", false);

        let groups = user_view(&config, &admin(), "http://host", "tok", Some(&health), None);
        assert!(groups.is_empty(), "频道全部下线时分组也不显示");
    }

    use crate::quality::rules::Reason;
    use crate::quality::state::{url_hash, QualityState, FLAG_OK, FLAG_REACHABLE};

    fn quality_with(reason: Reason, checked_at: i64, first_fail_at: Option<i64>) -> QualityState {
        let quality = QualityState::new();
        quality.put(
            "g1",
            "c1",
            crate::quality::state::Entry {
                url_hash: url_hash("http://upstream/x.m3u8"),
                checked_at,
                first_fail_at,
                last_ok_at: if reason == Reason::Pass {
                    Some(checked_at)
                } else {
                    None
                },
                next_check_at: 0,
                delay_ms: 100,
                speed_kib: 1024,
                width: 1920,
                height: 1080,
                flags: if reason == Reason::Pass {
                    FLAG_OK | FLAG_REACHABLE
                } else {
                    FLAG_REACHABLE
                },
                reason,
                consecutive_fails: if reason == Reason::Pass { 0 } else { 1 },
            },
        );
        quality
    }

    #[test]
    fn explicit_exempt_manual_channel_is_not_hidden() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.quality.enabled = true;
        config.groups[0].offline_on_fail = true;
        config.groups[0].channels[0].quality = Some(crate::config::model::QualityOverride {
            enabled: Some(false),
            ..Default::default()
        });
        let now = crate::schedule::now_epoch();
        let state = quality_with(Reason::Unreachable, now, Some(now - 3600));
        let body = render_user(
            &config,
            &admin(),
            "http://host",
            "tok",
            Some(&Health::new()),
            Some(&state),
        );
        assert!(body.contains("C1"), "显式免检不得因失败隐藏: {body}");
    }

    #[test]
    fn quality_off_leaves_playlist_unchanged() {
        let config = config_with(vec![group("g1", "public", "proxy")]);
        let plain = render_user(
            &config,
            &admin(),
            "http://host",
            "tok",
            Some(&Health::new()),
            None,
        );
        let with_state = render_user(
            &config,
            &admin(),
            "http://host",
            "tok",
            Some(&Health::new()),
            Some(&QualityState::new()),
        );
        assert_eq!(plain, with_state);
    }

    #[test]
    fn quality_enabled_without_results_keeps_channels() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.quality.enabled = true;
        let body = render_user(
            &config,
            &admin(),
            "http://host",
            "tok",
            Some(&Health::new()),
            Some(&QualityState::new()),
        );
        assert!(body.contains("C1"), "没有结果时不能隐藏: {body}");
    }

    #[test]
    fn manual_keep_stays_visible_after_failure() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.quality.enabled = true;
        config.groups[0].offline_on_fail = false;
        let now = crate::schedule::now_epoch();
        let state = quality_with(Reason::Unreachable, now, Some(now - 3600));
        let body = render_user(
            &config,
            &admin(),
            "http://host",
            "tok",
            Some(&Health::new()),
            Some(&state),
        );
        assert!(body.contains("C1"), "手工频道默认保留: {body}");
    }

    #[test]
    fn manual_hide_requires_offline_on_fail() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.quality.enabled = true;
        config.groups[0].offline_on_fail = true;
        let now = crate::schedule::now_epoch();
        let state = quality_with(Reason::Unreachable, now, Some(now));
        let body = render_user(
            &config,
            &admin(),
            "http://host",
            "tok",
            Some(&Health::new()),
            Some(&state),
        );
        assert!(!body.contains("C1"), "开启下线选项后立即隐藏: {body}");
    }

    #[test]
    fn sync_channel_is_not_hidden_by_quality_result() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.quality.enabled = true;
        config.groups[0].offline_on_fail = true;
        config.groups[0].channels[0].source_id = "s1".into();
        let now = crate::schedule::now_epoch();
        let state = quality_with(Reason::Unreachable, now, Some(now - 3600));
        let body = render_user(
            &config,
            &admin(),
            "http://host",
            "tok",
            Some(&Health::new()),
            Some(&state),
        );
        assert!(
            body.contains("C1"),
            "同步频道由准入管理，不按结果隐藏: {body}"
        );
    }

    #[test]
    fn probe_error_and_unknown_stay_visible() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.quality.enabled = true;
        config.groups[0].offline_on_fail = true;
        let now = crate::schedule::now_epoch();
        for reason in [Reason::ProbeError, Reason::Unknown] {
            let state = quality_with(reason, now, None);
            let body = render_user(
                &config,
                &admin(),
                "http://host",
                "tok",
                Some(&Health::new()),
                Some(&state),
            );
            assert!(body.contains("C1"), "{reason:?} 不应隐藏: {body}");
        }
    }

    #[test]
    fn passthrough_manual_channel_failure_is_hidden() {
        let mut config = config_with(vec![group("g1", "public", "passthrough")]);
        config.quality.enabled = true;
        config.groups[0].offline_on_fail = true;
        let now = crate::schedule::now_epoch();
        let state = quality_with(Reason::Unreachable, now, Some(now - 3600));
        let body = render_user(
            &config,
            &admin(),
            "http://host",
            "tok",
            Some(&Health::new()),
            Some(&state),
        );
        assert!(!body.contains("C1"), "直通频道失败后应隐藏: {body}");
    }

    #[test]
    fn url_change_does_not_hide() {
        let mut config = config_with(vec![group("g1", "public", "proxy")]);
        config.quality.enabled = true;
        config.groups[0].offline_on_fail = true;
        let now = crate::schedule::now_epoch();
        let state = quality_with(Reason::Unreachable, now, Some(now - 3600));
        config.groups[0].channels[0].url = "http://upstream/changed.m3u8".into();
        let body = render_user(
            &config,
            &admin(),
            "http://host",
            "tok",
            Some(&Health::new()),
            Some(&state),
        );
        assert!(body.contains("C1"), "地址变化后旧结果不应隐藏: {body}");
    }
}

/// 聚合源过滤 + 提取条目（F-013 §5）。
///
/// 保留 `#EXTINF` 及其附属 `#` 行和原始 URL；不改写地址，也不加 Token。
/// 过滤词：`group:<文本>` 匹配 `group-title`，`id:<文本>` 匹配 `tvg-id`，
/// `url:<文本>` 精确匹配地址，其余按频道名匹配。含 `*` 或 `?` 的通配符
/// 按整串匹配。名称、分组与 id 不区分大小写；`url:` 区分大小写。
/// 空列表表示不过滤。
pub fn aggregate(source: &PlaylistSource, global_exclude: &[String], body: &str) -> String {
    let mut seen = HashSet::new();
    aggregate_seen(source, &[], global_exclude, body, &mut seen).0
}

/// 聚合单个源，并把已并入的 URL 记入 `seen`。
///
/// 目标按 URL 去重，范围覆盖同一源和多个源（F-020）。返回正文与实际并入条数。
pub fn aggregate_seen(
    source: &PlaylistSource,
    global_name_rules: &[NameRule],
    global_exclude: &[String],
    body: &str,
    seen: &mut HashSet<String>,
) -> (String, usize) {
    // 显式目标只用于托管同步；聚合模式保持原有分组规则。
    let no_merge_into = BTreeMap::new();
    let no_merge_new = BTreeMap::new();
    let rules = GroupRules {
        group_map: &source.group_map,
        group_mode: &source.group_mode,
        merge_group: &source.merge_group,
        merge_into: &no_merge_into,
        merge_new: &no_merge_new,
        unlisted_groups: &source.unlisted_groups,
    };
    let resolver = Resolver::new(source, global_name_rules);
    let rule_active = !resolver.is_empty();
    let no_existing = BTreeMap::new();
    let mut out = String::new();
    let mut added = 0usize;
    let mut pending: Vec<&str> = Vec::new();
    for line in body.lines() {
        let line = line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('#') {
            if !trimmed.starts_with("#EXTM3U") {
                pending.push(line);
            }
            continue;
        }
        let entry = pending.clone();
        pending.clear();
        let meta = entry
            .iter()
            .find(|line| line.starts_with("#EXTINF"))
            .map(|line| entry_meta(line))
            .unwrap_or_default();
        let original = if meta.1.trim().is_empty() {
            "(无分组)".to_string()
        } else {
            meta.1.trim().to_string()
        };
        let group_default = rules.target(&original);
        let parsed = crate::m3u::Entry {
            name: meta.0.clone(),
            tvg_id: (!meta.2.trim().is_empty()).then(|| meta.2.clone()),
            group_title: Some(original.clone()),
            url: trimmed.to_string(),
            ..crate::m3u::Entry::default()
        };
        let parts = RefParts::from_entry(&parsed, &original);
        let matched = if rule_active {
            resolver.matched_parts(&parts)
        } else {
            crate::naming::MatchedOverride {
                action: crate::naming::Action::Default,
                target: None,
                key: None,
                ambiguous: false,
            }
        };
        let channel_target = matched
            .target
            .and_then(|target| {
                crate::subs::resolve_channel_target(target, &no_existing, group_default.as_deref())
            })
            .filter(|target| target.mode == "map");
        let group: Option<String> = if let Some(target) = &channel_target {
            Some(target.display.clone())
        } else {
            group_default
        };
        let Some(group) = group else {
            continue;
        };
        let item = FilterItem {
            name: &parts.name,
            original: &original,
            group: &group,
            tvg_id: &meta.2,
            url: trimmed,
            key: &parts.key,
        };
        let decision = filter_decision(
            &source.include,
            &source.exclude,
            &source.group_include,
            global_exclude,
            &item,
            channel_target.is_some(),
        );
        if decision.global {
            continue;
        }
        let group_ok = !decision.group_configured || decision.group_included;
        let base_kept = decision.included && !decision.excluded && group_ok;
        let (action, final_name) = if rule_active {
            let resolved = resolver.resolve_parts(&parts, &meta.0);
            let name = if resolved.name.trim().is_empty() {
                meta.0.clone()
            } else {
                resolved.name
            };
            (matched.action, name)
        } else {
            (crate::naming::Action::Default, meta.0.clone())
        };
        let member = match action {
            crate::naming::Action::Keep => true,
            crate::naming::Action::Exclude | crate::naming::Action::Default => base_kept,
        };
        if !member || action == crate::naming::Action::Exclude {
            continue;
        }
        if !seen.insert(trimmed.to_string()) {
            continue;
        }
        for line in &entry {
            if line.starts_with("#EXTINF") {
                let mut rewritten = (*line).to_string();
                if group != original {
                    rewritten = set_group_title(&rewritten, &group);
                }
                if final_name != meta.0 && !final_name.trim().is_empty() {
                    rewritten = set_display_name(&rewritten, &final_name);
                }
                out.push_str(&rewritten);
            } else {
                out.push_str(line);
            }
            out.push('\n');
        }
        out.push_str(trimmed);
        out.push('\n');
        added += 1;
    }
    (out, added)
}

/// 改写 `#EXTINF` 逗号后的显示名。没有逗号时追加一个。
fn set_display_name(line: &str, name: &str) -> String {
    match line.rfind(',') {
        Some(index) => format!("{}{}", &line[..=index], name),
        None => format!("{line},{name}"),
    }
}

/// 改写 `#EXTINF` 的 `group-title`；缺属性时插入到名称逗号之前。
fn set_group_title(line: &str, group: &str) -> String {
    if let Some(start) = line.find("group-title=\"") {
        let value_start = start + "group-title=\"".len();
        if let Some(end) = line[value_start..].find('"') {
            let mut out = String::with_capacity(line.len() + group.len());
            out.push_str(&line[..value_start]);
            out.push_str(group);
            out.push_str(&line[value_start + end..]);
            return out;
        }
    }
    match line.rfind(',') {
        Some(index) => format!(
            "{} group-title=\"{}\"{}",
            &line[..index],
            group,
            &line[index..]
        ),
        None => format!("{line} group-title=\"{group}\""),
    }
}

/// 把聚合条目按位置拼到本地订阅上。
pub fn compose(local: String, extra: String, position: &str) -> String {
    if extra.is_empty() {
        return local;
    }
    let (head, rest) = match local.split_once('\n') {
        Some((first, rest)) => (format!("{first}\n"), rest.to_string()),
        None => (String::new(), local),
    };
    if position == "top" {
        format!("{head}{extra}{rest}")
    } else {
        format!("{head}{rest}{extra}")
    }
}

/// `(频道名, group-title, tvg-id)`。
fn entry_meta(line: &str) -> (String, String, String) {
    let name = line
        .rsplit_once(',')
        .map(|(_, name)| name.trim().to_string())
        .unwrap_or_default();
    (
        name,
        attr(line, "group-title").unwrap_or_default(),
        attr(line, "tvg-id").unwrap_or_default(),
    )
}

/// 取 `key="value"` 属性。
fn attr(line: &str, key: &str) -> Option<String> {
    let start = line.find(&format!("{key}=\""))? + key.len() + 2;
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

#[cfg(test)]
mod aggregate_tests {
    use super::*;

    const BODY: &str = "#EXTM3U\n#EXTINF:-1 tvg-id=\"a\" group-title=\"新闻\",CCTV-1\nhttp://a/1.m3u8\n#EXTINF:-1 tvg-id=\"b\" group-title=\"体育\",CCTV-5\nhttp://a/5.m3u8\n";

    fn source(include: &[&str], exclude: &[&str]) -> PlaylistSource {
        PlaylistSource {
            unlisted_groups: "keep".into(),
            include: include.iter().map(|s| s.to_string()).collect(),
            exclude: exclude.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn keeps_all_when_no_filter() {
        let out = aggregate(&source(&[], &[]), &[], BODY);
        assert!(out.contains("CCTV-1") && out.contains("CCTV-5"));
        assert!(out.starts_with("#EXTINF"));
        assert!(!out.contains("#EXTM3U"));
    }

    #[test]
    fn include_by_name_group_and_id() {
        assert!(!aggregate(&source(&["cctv-1"], &[]), &[], BODY).contains("CCTV-5"));
        assert!(aggregate(&source(&["group:体育"], &[]), &[], BODY).contains("CCTV-5"));
        assert!(!aggregate(&source(&["id:b"], &[]), &[], BODY).contains("CCTV-1"));
    }

    #[test]
    fn exclude_wins_and_global_applies() {
        let out = aggregate(&source(&[], &["cctv-5"]), &[], BODY);
        assert!(out.contains("CCTV-1") && !out.contains("CCTV-5"));
        let out = aggregate(&source(&[], &[]), &["group:体育".to_string()], BODY);
        assert!(!out.contains("CCTV-5"));
    }

    #[test]
    fn group_include_narrows_aggregate_output() {
        let mut source = source(&[], &[]);
        source
            .group_include
            .insert("新闻".into(), vec!["id:b".into()]);
        let out = aggregate(&source, &[], BODY);
        assert!(!out.contains("CCTV-1"), "{out}");
        assert!(out.contains("CCTV-5"), "{out}");
    }

    #[test]
    fn global_name_rules_apply_to_aggregate() {
        let source = source(&[], &[]);
        let rules = vec![NameRule::single("literal", "CCTV-1", "央视一套")];
        let mut seen = HashSet::new();
        let (out, _) = aggregate_seen(&source, &rules, &[], BODY, &mut seen);
        assert!(out.contains("央视一套"), "{out}");
        assert!(!out.contains(",CCTV-1"), "{out}");
    }

    #[test]
    fn group_map_selects_and_rewrites_groups() {
        let mut source = source(&[], &[]);
        source.unlisted_groups = "drop".into();
        source.group_mode = "map".into();
        source.group_map.insert("新闻".into(), "映射新闻".into());
        let out = aggregate(&source, &[], BODY);
        assert!(out.contains("group-title=\"映射新闻\""), "{out}");
        assert!(!out.contains("CCTV-5"), "{out}");
    }

    #[test]
    fn merge_mode_renames_selected_and_unlisted_groups() {
        let mut source = source(&[], &[]);
        source.group_mode = "merge".into();
        source.merge_group = "合并".into();
        source.group_map.insert("新闻".into(), String::new());
        let out = aggregate(&source, &[], BODY);
        assert_eq!(out.matches("group-title=\"合并\"").count(), 2, "{out}");
    }

    #[test]
    fn duplicate_urls_are_dropped() {
        let body = "#EXTM3U\n#EXTINF:-1 tvg-id=\"a\" group-title=\"新闻\",A\nhttp://a/1.m3u8\n#EXTINF:-1 tvg-id=\"b\" group-title=\"新闻\",B\nhttp://a/1.m3u8\n#EXTINF:-1 tvg-id=\"c\" group-title=\"新闻\",C\nhttp://a/2.m3u8\n";
        let out = aggregate(&source(&[], &[]), &[], body);
        assert_eq!(out.matches("http://a/1.m3u8").count(), 1, "{out}");
        assert!(out.contains("http://a/2.m3u8"), "{out}");
    }

    #[test]
    fn empty_map_keeps_all_in_keep_mode() {
        // 没有映射时，保留原名模式导入全部分组。
        let source = PlaylistSource::default();
        let out = aggregate(&source, &[], BODY);
        assert!(out.contains("CCTV-1") && out.contains("CCTV-5"));
    }

    #[test]
    fn empty_map_in_map_mode_drops_all() {
        let source = PlaylistSource {
            group_mode: "map".into(),
            unlisted_groups: "drop".into(),
            ..PlaylistSource::default()
        };
        assert!(aggregate(&source, &[], BODY).is_empty());
    }

    const WILD_BODY: &str = "#EXTM3U\n#EXTINF:-1 tvg-id=\"a\" group-title=\"新闻\",CCTV-1\nhttp://a/1.m3u8\n#EXTINF:-1 tvg-id=\"b\" group-title=\"体育\",CCTV-10\nhttp://a/10.m3u8\n#EXTINF:-1 tvg-id=\"c\" group-title=\"影视\",翡翠台(字幕)\nhttp://a/jade.m3u8?x=1\n";

    #[test]
    fn wildcard_filters_apply_to_aggregate() {
        let out = aggregate(&source(&["CCTV-?"], &[]), &[], WILD_BODY);
        assert!(out.contains("CCTV-1"), "{out}");
        assert!(!out.contains("CCTV-10"), "{out}");

        let out = aggregate(&source(&["*翡翠*"], &[]), &[], WILD_BODY);
        assert!(out.contains("翡翠台(字幕)"), "{out}");

        let out = aggregate(&source(&["group:体*"], &[]), &[], WILD_BODY);
        assert!(out.contains("CCTV-10"), "{out}");
        assert!(!out.lines().any(|line| line.ends_with(",CCTV-1")), "{out}");

        let out = aggregate(&source(&[], &["CCTV-*"]), &[], WILD_BODY);
        assert!(!out.contains("CCTV-1"), "{out}");
        assert!(!out.contains("CCTV-10"), "{out}");
    }

    #[test]
    fn url_and_idname_filters_apply_to_aggregate() {
        let out = aggregate(
            &source(&["url:http://a/jade.m3u8?x=1"], &[]),
            &[],
            WILD_BODY,
        );
        assert!(out.contains("翡翠台(字幕)"), "{out}");
        assert!(!out.contains("CCTV-1"), "{out}");

        let out = aggregate(&source(&["idname:a\u{1f}CCTV-1"], &[]), &[], WILD_BODY);
        assert!(out.contains("CCTV-1"), "{out}");
        assert!(!out.contains("CCTV-10"), "{out}");

        let out = aggregate(&source(&["id:a*"], &[]), &[], WILD_BODY);
        assert!(out.contains("CCTV-1"), "{out}");
        assert!(!out.contains("CCTV-10"), "{out}");
    }

    #[test]
    fn compose_places_extra() {
        let local = "#EXTM3U\n#EXTINF:-1,本地\nhttp://self/1.m3u8\n".to_string();
        let extra = "#EXTINF:-1,远端\nhttp://up/1.m3u8\n".to_string();
        let top = compose(local.clone(), extra.clone(), "top");
        assert!(top.starts_with("#EXTM3U\n#EXTINF:-1,远端"));
        let bottom = compose(local, extra, "bottom");
        assert!(bottom.ends_with("#EXTINF:-1,远端\nhttp://up/1.m3u8\n"));
        assert_eq!(
            compose("#EXTM3U\n".into(), String::new(), "top"),
            "#EXTM3U\n"
        );
    }

    fn named_entry(name: &str, id: &str, group: &str, url: &str) -> crate::m3u::Entry {
        crate::m3u::Entry {
            name: name.into(),
            tvg_id: Some(id.into()),
            group_title: Some(group.into()),
            url: url.into(),
            ..crate::m3u::Entry::default()
        }
    }

    fn set_action(
        source: &mut PlaylistSource,
        entry: &crate::m3u::Entry,
        group: &str,
        action: &str,
        new_name: Option<&str>,
    ) {
        source.channel_overrides.insert(
            crate::naming::rule_key(entry, group),
            crate::config::model::ChannelOverride {
                tvg_id: entry.tvg_id.as_deref().unwrap_or_default().to_lowercase(),
                name: entry.name.clone(),
                group: group.into(),
                url_hash: crate::naming::url_hash(&entry.url),
                new_name: new_name.map(str::to_string),
                action: action.into(),
                target_group: None,
            },
        );
    }

    #[test]
    fn rewrites_names_and_hides_output_excluded() {
        let mut src = source(&[], &[]);
        src.name_rules = vec![crate::config::model::NameRule::single(
            "literal",
            "CCTV-1",
            "央视一套",
        )];
        let excluded = named_entry("CCTV-5", "b", "体育", "http://a/5.m3u8");
        set_action(&mut src, &excluded, "体育", "exclude", None);

        let out = aggregate(&src, &[], BODY);
        assert!(out.contains(",央视一套"), "{out}");
        assert!(!out.contains("CCTV-5"), "{out}");
        assert!(out.contains("tvg-id=\"a\""), "属性不变: {out}");
    }

    #[test]
    fn keep_rescues_source_filter_in_aggregate() {
        let mut src = source(&["CCTV-5"], &[]);
        let kept = named_entry("CCTV-1", "a", "新闻", "http://a/1.m3u8");
        set_action(&mut src, &kept, "新闻", "keep", None);

        let out = aggregate(&src, &[], BODY);
        assert!(out.contains("CCTV-1"), "{out}");
        assert!(out.contains("CCTV-5"), "{out}");
    }

    #[test]
    fn hidden_entry_does_not_occupy_seen() {
        let mut src = source(&[], &[]);
        let hidden = named_entry("CCTV-1", "a", "新闻", "http://a/1.m3u8");
        set_action(&mut src, &hidden, "新闻", "exclude", None);

        let mut seen = HashSet::new();
        let (out, added) = aggregate_seen(&src, &[], &[], BODY, &mut seen);
        assert!(!out.contains("CCTV-1"), "{out}");
        assert_eq!(added, 1);
        assert!(!seen.contains("http://a/1.m3u8"));
        assert!(seen.contains("http://a/5.m3u8"));
    }

    #[test]
    fn channel_map_target_rewrites_group_and_bypasses_drop() {
        let mut src = source(&[], &[]);
        src.unlisted_groups = "drop".into();
        src.group_mode = "map".into();
        src.group_map.insert("体育".into(), "体育".into());
        let target = named_entry("CCTV-1", "a", "新闻", "http://a/1.m3u8");
        src.channel_overrides.insert(
            crate::naming::rule_key(&target, "新闻"),
            crate::config::model::ChannelOverride {
                tvg_id: "a".into(),
                name: "CCTV-1".into(),
                group: "新闻".into(),
                url_hash: crate::naming::url_hash(&target.url),
                target_group: Some(crate::config::model::ChannelGroupTarget {
                    mode: "map".into(),
                    value: "专题".into(),
                }),
                ..crate::config::model::ChannelOverride::default()
            },
        );
        let out = aggregate(&src, &[], BODY);
        assert!(out.contains("CCTV-1"), "{out}");
        assert!(out.contains("group-title=\"专题\""), "{out}");
        assert!(out.contains("CCTV-5"), "{out}");

        let mut filtered = src.clone();
        filtered.include = vec!["CCTV-5".into()];
        let out = aggregate(&filtered, &[], BODY);
        assert!(!out.contains("CCTV-1"), "源级过滤仍生效: {out}");
    }
}

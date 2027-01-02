//! 订阅输出裁决：过滤、同名排序与上限。
//!
//! 真实订阅、`/me` 与面板「实际输出」共用这一份裁决。
//! 这里只读配置与请求级快照，不写配置，也不修改频道数组。

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
};

use crate::{
    config::model::{Channel, Config, Group, SameNamePolicy},
    health::Health,
    naming::OutputIndex,
    quality::{
        exempt,
        metrics::{self, Metric, MetricRequest, MetricSnapshot},
        rules::Reason,
        state::{url_hash, QualityState},
    },
    same_name::{self, Order},
    sort_view,
    users::User,
};

/// 频道没有进入订阅的原因。顺序即展示与排序优先级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExcludeReason {
    GroupArchived,
    GroupNotVisible,
    ChannelNotVisible,
    HiddenFromOutput,
    Offline,
    ManualHidden,
    SameNameLimit,
}

impl ExcludeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GroupArchived => "group_archived",
            Self::GroupNotVisible => "group_not_visible",
            Self::ChannelNotVisible => "channel_not_visible",
            Self::HiddenFromOutput => "hidden_from_output",
            Self::Offline => "offline",
            Self::ManualHidden => "manual_hidden",
            Self::SameNameLimit => "same_name_limit",
        }
    }
}

/// 一个同名副本在候选中的排名与规则信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SameNameInfo {
    pub key: String,
    pub order: Order,
    pub limit: u32,
    pub rank: usize,
    pub candidates: usize,
}

/// 进入订阅的频道。
#[derive(Debug, Clone)]
pub struct OutputChannel<'a> {
    pub channel: &'a Channel,
    pub same_name: Option<SameNameInfo>,
    pub metric: Option<Metric>,
}

/// 未进入订阅的频道。
#[derive(Debug, Clone)]
pub struct ExcludedChannel<'a> {
    pub channel: &'a Channel,
    pub reason: ExcludeReason,
    pub same_name: Option<SameNameInfo>,
    pub metric: Option<Metric>,
}

/// 一个分组的完整裁决结果。
#[derive(Debug, Clone)]
pub struct GroupPlan<'a> {
    pub group: &'a Group,
    pub archived: bool,
    pub group_visible: bool,
    pub included: Vec<OutputChannel<'a>>,
    pub excluded: Vec<ExcludedChannel<'a>>,
}

#[derive(Debug, Clone)]
struct Slot<'a> {
    channel: &'a Channel,
    reason: Option<ExcludeReason>,
}

struct Scan<'a> {
    group: &'a Group,
    archived: bool,
    group_visible: bool,
    slots: Vec<Slot<'a>>,
}

struct Assignment<'a> {
    channel: &'a Channel,
    same_name: Option<SameNameInfo>,
    limit_excluded: bool,
    metric: Option<Metric>,
}

fn offline(config: &Config, health: Option<&Health>, group: &Group, channel: &Channel) -> bool {
    // 质量启用时只读质量结果。两条路径不得同时生效。
    if config.quality.enabled || !config.health.enabled {
        return false;
    }
    let enabled = channel.offline_on_fail.unwrap_or(group.offline_on_fail);
    enabled && health.is_some_and(|health| health.failed(&group.id, &channel.id))
}

fn manual_hidden(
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

fn scan_group<'a>(
    config: &Config,
    group: &'a Group,
    user: &User,
    health: Option<&Health>,
    quality_state: Option<&QualityState>,
    hidden: &OutputIndex<'_>,
) -> Scan<'a> {
    let archived = group.access == "archived";
    let group_visible = user.can_see_group(&group.id);
    let mut slots = Vec::new();
    for channel in sort_view::ordered_channels(group) {
        let reason = if archived {
            Some(ExcludeReason::GroupArchived)
        } else if !group_visible {
            Some(ExcludeReason::GroupNotVisible)
        } else if !user.can_see_channel(&group.id, &channel.id) {
            Some(ExcludeReason::ChannelNotVisible)
        } else if hidden.hidden(channel) {
            Some(ExcludeReason::HiddenFromOutput)
        } else if offline(config, health, group, channel) {
            Some(ExcludeReason::Offline)
        } else if manual_hidden(config, quality_state, group, channel) {
            Some(ExcludeReason::ManualHidden)
        } else {
            None
        };
        slots.push(Slot { channel, reason });
    }
    Scan {
        group,
        archived,
        group_visible,
        slots,
    }
}

/// 返回候选按名称键的分组。只有空键不参与。
fn candidate_groups(scan: &Scan<'_>) -> HashMap<String, Vec<usize>> {
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, slot) in scan.slots.iter().enumerate() {
        if slot.reason.is_some() {
            continue;
        }
        let key = sort_view::key(&slot.channel.name);
        if key.is_empty() {
            continue;
        }
        groups.entry(key).or_default().push(index);
    }
    groups
}

fn metric_allowed(config: &Config, group: &Group, channel: &Channel) -> bool {
    config.quality.enabled && exempt::channel(config, group, channel).is_none()
}

fn metric_requests_for_scan(config: &Config, scan: &Scan<'_>) -> Vec<MetricRequest> {
    if scan.archived || !scan.group_visible {
        return Vec::new();
    }
    let groups = candidate_groups(scan);
    let resolved = same_name::resolve(scan.group.same_name.as_ref());
    let mut requests = Vec::new();
    for (key, slots) in groups {
        if slots.len() < 2 {
            continue;
        }
        let rule = resolved.rule(&key);
        if !rule.needs_metric() {
            continue;
        }
        for index in slots {
            let channel = scan.slots[index].channel;
            if !metric_allowed(config, scan.group, channel) {
                continue;
            }
            requests.push(MetricRequest {
                result_key: metrics::result_key(&scan.group.id, channel),
                gid: scan.group.id.clone(),
                cid: channel.id.clone(),
                url_hash: crate::quality::admission::url_hash_hex(&channel.url),
            });
        }
    }
    requests
}

fn compare_metric(order: Order, a: Option<&Metric>, b: Option<&Metric>) -> Ordering {
    let value = |metric: Option<&Metric>| -> Option<u64> {
        match order {
            Order::Base => None,
            Order::Speed => metric.and_then(|metric| metric.speed_kib).map(u64::from),
            Order::Resolution => metric
                .and_then(|metric| metric.resolution)
                .map(|resolution| resolution.pixels()),
        }
    };
    match (value(a), value(b)) {
        (Some(left), Some(right)) => right.cmp(&left),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn finish<'a>(
    scan: Scan<'a>,
    policy: Option<&SameNamePolicy>,
    metrics: &MetricSnapshot,
) -> GroupPlan<'a> {
    let mut assignments: Vec<Option<Assignment<'a>>> = scan
        .slots
        .iter()
        .map(|slot| {
            (slot.reason.is_none()).then_some(Assignment {
                channel: slot.channel,
                same_name: None,
                limit_excluded: false,
                metric: None,
            })
        })
        .collect();

    if !scan.archived && scan.group_visible {
        let groups = candidate_groups(&scan);
        let resolved = same_name::resolve(policy);
        for (key, slots) in groups {
            if slots.len() < 2 {
                continue;
            }
            let rule = resolved.rule(&key);
            if rule.is_default() {
                continue;
            }
            let mut ordered = slots.clone();
            if rule.needs_metric() {
                ordered.sort_by(|left, right| {
                    let left_channel = scan.slots[*left].channel;
                    let right_channel = scan.slots[*right].channel;
                    let left_metric = metrics.get(&scan.group.id, &left_channel.id);
                    let right_metric = metrics.get(&scan.group.id, &right_channel.id);
                    compare_metric(rule.order, left_metric, right_metric)
                });
            }
            for (position, source_slot) in ordered.iter().copied().enumerate() {
                let target_slot = slots[position];
                let channel = scan.slots[source_slot].channel;
                let metric = metrics.get(&scan.group.id, &channel.id).cloned();
                let limit_excluded = rule.limit > 0 && position >= rule.limit as usize;
                assignments[target_slot] = Some(Assignment {
                    channel,
                    same_name: Some(SameNameInfo {
                        key: key.clone(),
                        order: rule.order,
                        limit: rule.limit,
                        rank: position + 1,
                        candidates: slots.len(),
                    }),
                    limit_excluded,
                    metric,
                });
            }
        }
    }

    let mut included = Vec::new();
    let mut excluded = Vec::new();
    for (index, slot) in scan.slots.iter().enumerate() {
        if let Some(reason) = slot.reason {
            excluded.push(ExcludedChannel {
                channel: slot.channel,
                reason,
                same_name: None,
                metric: None,
            });
            continue;
        }
        let assignment = assignments[index].take().expect("候选槽位必须有裁决");
        if assignment.limit_excluded {
            excluded.push(ExcludedChannel {
                channel: assignment.channel,
                reason: ExcludeReason::SameNameLimit,
                same_name: assignment.same_name,
                metric: assignment.metric,
            });
        } else {
            included.push(OutputChannel {
                channel: assignment.channel,
                same_name: assignment.same_name,
                metric: assignment.metric,
            });
        }
    }
    excluded.sort_by_key(|entry| entry.reason);
    GroupPlan {
        group: scan.group,
        archived: scan.archived,
        group_visible: scan.group_visible,
        included,
        excluded,
    }
}

/// 裁决一个分组。分组不可访问时，全部频道进入排除列表。
pub fn plan_group<'a>(
    config: &'a Config,
    group: &'a Group,
    user: &User,
    health: Option<&Health>,
    quality_state: Option<&QualityState>,
    metrics: &MetricSnapshot,
) -> GroupPlan<'a> {
    let hidden = OutputIndex::new(config);
    let scan = scan_group(config, group, user, health, quality_state, &hidden);
    finish(scan, group.same_name.as_ref(), metrics)
}

/// 裁决用户可见的全部分组。归档与不可见分组直接跳过。
pub fn plan_user<'a>(
    config: &'a Config,
    user: &User,
    health: Option<&Health>,
    quality_state: Option<&QualityState>,
    metrics: &MetricSnapshot,
) -> Vec<GroupPlan<'a>> {
    let hidden = OutputIndex::new(config);
    let mut plans = Vec::new();
    for group in &config.groups {
        if group.access == "archived" || !user.can_see_group(&group.id) {
            continue;
        }
        let scan = scan_group(config, group, user, health, quality_state, &hidden);
        plans.push(finish(scan, group.same_name.as_ref(), metrics));
    }
    plans
}

/// 一个分组需要查询的测量。
pub fn metric_requests_group(
    config: &Config,
    group: &Group,
    user: &User,
    health: Option<&Health>,
    quality_state: Option<&QualityState>,
) -> Vec<MetricRequest> {
    if !config.quality.enabled || group.same_name.is_none() {
        return Vec::new();
    }
    let hidden = OutputIndex::new(config);
    let scan = scan_group(config, group, user, health, quality_state, &hidden);
    metric_requests_for_scan(config, &scan)
}

/// 一个用户可见频道需要查询的测量。
pub fn metric_requests_user(
    config: &Config,
    user: &User,
    health: Option<&Health>,
    quality_state: Option<&QualityState>,
) -> Vec<MetricRequest> {
    if !config.quality.enabled {
        return Vec::new();
    }
    let hidden = OutputIndex::new(config);
    let mut requests = Vec::new();
    for group in &config.groups {
        if group.access == "archived" || !user.can_see_group(&group.id) || group.same_name.is_none()
        {
            continue;
        }
        let scan = scan_group(config, group, user, health, quality_state, &hidden);
        requests.extend(metric_requests_for_scan(config, &scan));
    }
    dedup_requests(requests)
}

fn dedup_requests(requests: Vec<MetricRequest>) -> Vec<MetricRequest> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(requests.len());
    for request in requests {
        let key = (
            request.gid.clone(),
            request.cid.clone(),
            request.result_key.clone(),
        );
        if seen.insert(key) {
            out.push(request);
        }
    }
    out
}

/// 加载测量。查询失败时记录日志并返回空快照；布尔值表示是否发生查询失败。
pub async fn load_metrics(
    conn: crate::db::SharedConn,
    requests: Vec<MetricRequest>,
) -> (MetricSnapshot, bool) {
    match metrics::load(conn, requests).await {
        Ok(snapshot) => (snapshot, false),
        Err(error) => {
            tracing::warn!(%error, "读取同名排序测量失败；按无测量处理");
            (MetricSnapshot::default(), true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::model::{Channel, Config, Group, SameNameOverride, SameNamePolicy},
        quality::metrics::{Metric, Resolution},
        users::{Role, User},
    };

    const GID: &str = "g";

    fn channel(id: &str, name: &str) -> Channel {
        Channel {
            id: id.into(),
            name: name.into(),
            url: format!("http://upstream/{id}.m3u8"),
            ..Channel::default()
        }
    }

    fn group(channels: Vec<Channel>) -> Group {
        Group {
            id: GID.into(),
            name: GID.into(),
            mode: "proxy".into(),
            access: "public".into(),
            channels,
            ..Group::default()
        }
    }

    fn user(role: Role) -> User {
        User {
            id: "u1".into(),
            username: "tester".into(),
            role,
            password_hash: String::new(),
            allowed_group_ids: Vec::new(),
            channel_filter_enabled: false,
            allowed_channel_ids: Vec::new(),
            web_ui_access: true,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    fn config(group: Group) -> Config {
        Config {
            groups: vec![group],
            ..Config::default()
        }
    }

    fn policy(order: &str, limit: u32, overrides: Vec<SameNameOverride>) -> SameNamePolicy {
        SameNamePolicy {
            order: order.into(),
            limit,
            overrides,
        }
    }

    fn override_item(name: &str, order: Option<&str>, limit: Option<u32>) -> SameNameOverride {
        SameNameOverride {
            key: sort_view::key(name),
            name: name.into(),
            order: order.map(str::to_string),
            limit,
        }
    }

    fn metric(speed: Option<u32>, resolution: Option<(u16, u16)>) -> Metric {
        Metric {
            speed_kib: speed,
            resolution: resolution.map(|(width, height)| Resolution { width, height }),
            measured_at: 1,
        }
    }

    fn ids<'a>(plan: &'a GroupPlan<'a>) -> Vec<&'a str> {
        plan.included
            .iter()
            .map(|entry| entry.channel.id.as_str())
            .collect()
    }

    #[test]
    fn no_policy_keeps_existing_order() {
        let cfg = config(group(vec![
            channel("a1", "A"),
            channel("b", "B"),
            channel("a2", "A"),
        ]));
        let plans = plan_user(
            &cfg,
            &user(Role::Admin),
            None,
            None,
            &MetricSnapshot::default(),
        );
        assert_eq!(ids(&plans[0]), vec!["a1", "b", "a2"]);
        assert!(plans[0]
            .included
            .iter()
            .all(|entry| entry.same_name.is_none()));
    }

    #[test]
    fn speed_order_places_best_copy_into_first_slot_and_caps() {
        let mut g = group(vec![
            channel("a1", "A"),
            channel("b", "B"),
            channel("a2", "A"),
        ]);
        g.same_name = Some(policy("speed", 1, Vec::new()));
        let cfg = config(g);
        let mut metrics = MetricSnapshot::default();
        metrics.insert(GID, "a1", metric(Some(100), None));
        metrics.insert(GID, "a2", metric(Some(500), None));
        let plans = plan_user(&cfg, &user(Role::Admin), None, None, &metrics);
        assert_eq!(ids(&plans[0]), vec!["a2", "b"]);
        let excluded = &plans[0].excluded;
        assert_eq!(excluded.len(), 1);
        assert_eq!(excluded[0].channel.id, "a1");
        assert_eq!(excluded[0].reason, ExcludeReason::SameNameLimit);
        assert_eq!(excluded[0].same_name.as_ref().unwrap().rank, 2);
    }

    #[test]
    fn resolution_order_uses_pixel_area_and_unknown_last() {
        let mut g = group(vec![
            channel("small", "A"),
            channel("unknown", "A"),
            channel("large", "A"),
        ]);
        g.same_name = Some(policy("resolution", 2, Vec::new()));
        let cfg = config(g);
        let mut metrics = MetricSnapshot::default();
        metrics.insert(GID, "small", metric(None, Some((1280, 720))));
        metrics.insert(GID, "large", metric(None, Some((1920, 1080))));
        let plans = plan_user(&cfg, &user(Role::Admin), None, None, &metrics);
        assert_eq!(ids(&plans[0]), vec!["large", "small"]);
        let excluded = &plans[0].excluded;
        assert_eq!(excluded[0].channel.id, "unknown");
        assert_eq!(excluded[0].reason, ExcludeReason::SameNameLimit);
    }

    #[test]
    fn filtering_happens_before_rank_and_count() {
        let mut g = group(vec![channel("a1", "A"), channel("a2", "A")]);
        g.same_name = Some(policy("speed", 1, Vec::new()));
        let cfg = config(g);
        let mut metrics = MetricSnapshot::default();
        metrics.insert(GID, "a1", metric(Some(500), None));
        metrics.insert(GID, "a2", metric(Some(100), None));
        let mut viewer = user(Role::User);
        viewer.channel_filter_enabled = true;
        viewer.allowed_channel_ids = vec![format!("{GID}/a2")];
        let plans = plan_user(&cfg, &viewer, None, None, &metrics);
        assert_eq!(ids(&plans[0]), vec!["a2"]);
        assert_eq!(plans[0].excluded.len(), 1);
        assert_eq!(
            plans[0].excluded[0].reason,
            ExcludeReason::ChannelNotVisible
        );
    }

    #[test]
    fn base_order_limit_keeps_first_candidates() {
        let mut g = group(vec![
            channel("a1", "A"),
            channel("a2", "A"),
            channel("a3", "A"),
        ]);
        g.same_name = Some(policy("base", 2, Vec::new()));
        let cfg = config(g);
        let plans = plan_user(
            &cfg,
            &user(Role::Admin),
            None,
            None,
            &MetricSnapshot::default(),
        );
        assert_eq!(ids(&plans[0]), vec!["a1", "a2"]);
        assert_eq!(plans[0].excluded[0].channel.id, "a3");
    }

    #[test]
    fn override_can_cancel_default_order_and_limit() {
        let mut g = group(vec![channel("a1", "A"), channel("a2", "A")]);
        g.same_name = Some(policy(
            "speed",
            2,
            vec![override_item("A", Some("base"), Some(0))],
        ));
        let cfg = config(g);
        let mut metrics = MetricSnapshot::default();
        metrics.insert(GID, "a1", metric(Some(100), None));
        metrics.insert(GID, "a2", metric(Some(500), None));
        let plans = plan_user(&cfg, &user(Role::Admin), None, None, &metrics);
        assert_eq!(ids(&plans[0]), vec!["a1", "a2"]);
        assert!(plans[0].included[0].same_name.is_none());
    }

    #[test]
    fn empty_names_are_not_grouped_or_capped() {
        let mut g = group(vec![channel("a1", " "), channel("a2", "")]);
        g.same_name = Some(policy("base", 1, Vec::new()));
        let cfg = config(g);
        let plans = plan_user(
            &cfg,
            &user(Role::Admin),
            None,
            None,
            &MetricSnapshot::default(),
        );
        assert_eq!(ids(&plans[0]), vec!["a1", "a2"]);
    }

    #[test]
    fn metric_requests_require_quality_and_metric_order() {
        let mut g = group(vec![channel("a1", "A"), channel("a2", "A")]);
        g.same_name = Some(policy("speed", 0, Vec::new()));
        let mut cfg = config(g);
        cfg.quality.enabled = true;
        let admin = user(Role::Admin);
        let requests = metric_requests_group(&cfg, &cfg.groups[0], &admin, None, None);
        assert_eq!(requests.len(), 2);
        assert!(requests
            .iter()
            .any(|request| request.result_key == "channel:g/a1"));

        cfg.groups[0].same_name = Some(policy("base", 1, Vec::new()));
        assert!(metric_requests_group(&cfg, &cfg.groups[0], &admin, None, None).is_empty());

        cfg.groups[0].same_name = Some(policy("speed", 0, Vec::new()));
        cfg.quality.enabled = false;
        assert!(metric_requests_group(&cfg, &cfg.groups[0], &admin, None, None).is_empty());
    }

    #[test]
    fn archived_group_excludes_every_channel() {
        let mut g = group(vec![channel("a", "A")]);
        g.access = "archived".into();
        let cfg = config(g);
        let plan = plan_group(
            &cfg,
            &cfg.groups[0],
            &user(Role::Admin),
            None,
            None,
            &MetricSnapshot::default(),
        );
        assert!(plan.included.is_empty());
        assert!(plan.archived);
        assert_eq!(plan.excluded[0].reason, ExcludeReason::GroupArchived);
    }
}

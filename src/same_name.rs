//! 分组同名频道规则：校验、加载修复与按名称键解析有效值。
//!
//! 规则只决定订阅输出中同名副本的顺序和数量。基础频道数组不变。

use std::collections::{HashMap, HashSet};

use anyhow::bail;

use serde::Serialize;

use crate::config::model::{Group, SameNameOverride, SameNamePolicy};

/// 每个分组最多保存的覆盖项。
pub const MAX_OVERRIDES: usize = 5000;

/// 同名上限的最大值。`0` 表示不限。
pub const MAX_LIMIT: u32 = 10000;

/// 同名副本的排序依据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Base,
    Speed,
    Resolution,
}

impl Order {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "base" => Some(Self::Base),
            "speed" => Some(Self::Speed),
            "resolution" => Some(Self::Resolution),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Speed => "speed",
            Self::Resolution => "resolution",
        }
    }
}

/// 一个名称键解析后的有效规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule {
    pub order: Order,
    pub limit: u32,
}

impl Rule {
    pub fn is_default(self) -> bool {
        self.order == Order::Base && self.limit == 0
    }

    /// 该规则是否要用质量测量决定顺序。
    pub fn needs_metric(self) -> bool {
        self.order != Order::Base
    }
}

/// 分组规则解析结果：默认值加按名称键的覆盖。
#[derive(Debug, Clone)]
pub struct Resolved {
    default: Rule,
    overrides: HashMap<String, Rule>,
}

impl Resolved {
    pub fn rule(&self, key: &str) -> Rule {
        self.overrides.get(key).copied().unwrap_or(self.default)
    }
}

/// 分组头使用的规则摘要。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Summary {
    pub configured: bool,
    pub order: String,
    pub limit: u32,
    pub override_count: usize,
    pub matched_overrides: usize,
    pub unmatched_overrides: usize,
}

/// 计算分组规则摘要。匹配数按当前分组频道名称键统计。
pub fn summary(group: &Group) -> Summary {
    let policy = group.same_name.as_ref();
    let order = policy
        .map(|policy| {
            if policy.order.is_empty() {
                "base"
            } else {
                policy.order.as_str()
            }
        })
        .unwrap_or("base")
        .to_string();
    let limit = policy.map(|policy| policy.limit).unwrap_or(0);
    let overrides = policy
        .map(|policy| policy.overrides.as_slice())
        .unwrap_or(&[]);
    let mut names = HashSet::new();
    for channel in &group.channels {
        let key = crate::sort_view::key(&channel.name);
        if !key.is_empty() {
            names.insert(key);
        }
    }
    let matched = overrides
        .iter()
        .filter(|item| names.contains(&item.key))
        .count();
    Summary {
        configured: policy.is_some(),
        order,
        limit,
        override_count: overrides.len(),
        matched_overrides: matched,
        unmatched_overrides: overrides.len().saturating_sub(matched),
    }
}

/// 校验写入的分组规则。字段不合法时返回中文原因。
pub fn validate(policy: &SameNamePolicy) -> anyhow::Result<()> {
    if !policy.order.is_empty() && Order::parse(&policy.order).is_none() {
        bail!("同名规则默认排序不支持 {}", policy.order);
    }
    if policy.limit > MAX_LIMIT {
        bail!("同名规则默认上限不能超过 {MAX_LIMIT}");
    }
    if policy.overrides.len() > MAX_OVERRIDES {
        bail!(
            "同名规则最多 {MAX_OVERRIDES} 条覆盖，当前 {} 条",
            policy.overrides.len()
        );
    }
    let mut seen = HashSet::new();
    for (index, item) in policy.overrides.iter().enumerate() {
        let label = format!("第 {} 条覆盖", index + 1);
        let expected = crate::sort_view::key(&item.name);
        if expected.is_empty() {
            bail!("{label}的显示名不能为空");
        }
        if item.key != expected {
            bail!("{label}的匹配键与显示名不一致");
        }
        if !seen.insert(item.key.as_str()) {
            bail!("{label}的匹配键重复: {}", item.key);
        }
        if let Some(order) = &item.order {
            if Order::parse(order).is_none() {
                bail!("{label}的排序不支持 {order}");
            }
        }
        if let Some(limit) = item.limit {
            if limit > MAX_LIMIT {
                bail!("{label}的上限不能超过 {MAX_LIMIT}");
            }
        }
        if item.order.is_none() && item.limit.is_none() {
            bail!("{label}必须设置排序或上限中的至少一项");
        }
    }
    Ok(())
}

/// 修复加载的存储规则。只处理语义错误，不处理类型错误。
///
/// 未知排序回落到默认/继承，超限上限收敛到最大值，重复键保留首个。
/// 未匹配频道的覆盖项保留，供界面提示与移除。
pub fn repair(policy: Option<SameNamePolicy>) -> Option<SameNamePolicy> {
    let mut policy = policy?;
    if policy.overrides.len() > MAX_OVERRIDES {
        tracing::warn!(
            overrides = policy.overrides.len(),
            "同名规则覆盖项过多；保留前 {MAX_OVERRIDES} 项"
        );
        policy.overrides.truncate(MAX_OVERRIDES);
    }

    let order = match policy.order.as_str() {
        "" | "base" => "base".to_string(),
        "speed" | "resolution" => policy.order,
        other => {
            tracing::warn!(order = %other, "同名规则默认排序不合法；改为 base");
            "base".to_string()
        }
    };
    let limit = if policy.limit > MAX_LIMIT {
        tracing::warn!(limit = policy.limit, "同名规则默认上限超限；收敛到最大值");
        MAX_LIMIT
    } else {
        policy.limit
    };

    let mut seen = HashSet::new();
    let mut overrides = Vec::with_capacity(policy.overrides.len());
    for item in policy.overrides {
        let expected = crate::sort_view::key(&item.name);
        if expected.is_empty() {
            tracing::warn!("同名规则覆盖项名称为空；已丢弃");
            continue;
        }
        let key = if item.key.is_empty() {
            expected
        } else if item.key != expected {
            tracing::warn!(key = %item.key, "同名规则覆盖项键与名称不一致；已丢弃");
            continue;
        } else {
            item.key
        };

        let order = match item.order {
            Some(value) => match Order::parse(&value) {
                Some(parsed) => Some(parsed.as_str().to_string()),
                None => {
                    tracing::warn!(order = %value, "同名规则覆盖项排序不合法；改为继承");
                    None
                }
            },
            None => None,
        };
        let limit = item.limit.map(|value| {
            if value > MAX_LIMIT {
                tracing::warn!(limit = value, "同名规则覆盖项上限超限；收敛到最大值");
                MAX_LIMIT
            } else {
                value
            }
        });
        if order.is_none() && limit.is_none() {
            continue;
        }
        if !seen.insert(key.clone()) {
            tracing::warn!(key = %key, "同名规则覆盖项键重复；保留首个");
            continue;
        }
        overrides.push(SameNameOverride {
            key,
            name: item.name,
            order,
            limit,
        });
    }

    let repaired = SameNamePolicy {
        order,
        limit,
        overrides,
    };
    if repaired.is_empty() {
        None
    } else {
        Some(repaired)
    }
}

/// 把存储规则解析成按名称查询的有效规则。
pub fn resolve(policy: Option<&SameNamePolicy>) -> Resolved {
    let Some(policy) = policy else {
        return Resolved {
            default: Rule {
                order: Order::Base,
                limit: 0,
            },
            overrides: HashMap::new(),
        };
    };
    let default_order = Order::parse(&policy.order).unwrap_or(Order::Base);
    let default_limit = policy.limit.min(MAX_LIMIT);
    let default = Rule {
        order: default_order,
        limit: default_limit,
    };
    let mut overrides = HashMap::with_capacity(policy.overrides.len());
    for item in &policy.overrides {
        let order = item
            .order
            .as_deref()
            .and_then(Order::parse)
            .unwrap_or(default_order);
        let limit = item.limit.unwrap_or(default_limit).min(MAX_LIMIT);
        overrides.insert(item.key.clone(), Rule { order, limit });
    }
    Resolved { default, overrides }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(order: &str, limit: u32, overrides: Vec<SameNameOverride>) -> SameNamePolicy {
        SameNamePolicy {
            order: order.into(),
            limit,
            overrides,
        }
    }

    fn item(name: &str, order: Option<&str>, limit: Option<u32>) -> SameNameOverride {
        SameNameOverride {
            key: crate::sort_view::key(name),
            name: name.into(),
            order: order.map(str::to_string),
            limit,
        }
    }

    #[test]
    fn validate_accepts_explicit_override_and_unlimited() {
        let p = policy(
            "speed",
            2,
            vec![
                item("CCTV-1", Some("resolution"), None),
                item("CCTV-5", None, Some(0)),
            ],
        );
        assert!(validate(&p).is_ok());
    }

    #[test]
    fn validate_rejects_unknown_order_without_dropping_limit() {
        let p = policy("fast", 2, Vec::new());
        assert!(validate(&p).is_err());
        let repaired = repair(Some(p)).expect("上限仍保留");
        assert_eq!(repaired.order, "base");
        assert_eq!(repaired.limit, 2);
    }

    #[test]
    fn validate_rejects_override_without_fields() {
        let p = policy("base", 0, vec![item("CCTV-1", None, None)]);
        assert!(validate(&p).is_err());
    }

    #[test]
    fn repair_keeps_unmatched_valid_override_and_drops_duplicate() {
        let mut p = policy(
            "speed",
            0,
            vec![
                item("CCTV-1", Some("resolution"), None),
                item("CCTV-1", Some("base"), None),
            ],
        );
        p.overrides[0].name = "CCTV-1".into();
        let repaired = repair(Some(p)).unwrap();
        assert_eq!(repaired.overrides.len(), 1);
        assert_eq!(repaired.overrides[0].order.as_deref(), Some("resolution"));
    }

    #[test]
    fn repair_returns_none_for_default_policy() {
        assert!(repair(Some(policy("base", 0, Vec::new()))).is_none());
        assert!(repair(Some(policy("", 0, Vec::new()))).is_none());
    }

    #[test]
    fn config_normalize_repairs_semantic_errors_and_keeps_limit() {
        use crate::config::model::{Config, Group};

        let mut config = Config::default();
        config.groups.push(Group {
            id: "g".into(),
            same_name: Some(policy("fast", 20000, Vec::new())),
            ..Group::default()
        });
        config.normalize();
        let repaired = config.groups[0].same_name.as_ref().expect("规则保留");
        assert_eq!(repaired.order, "base");
        assert_eq!(repaired.limit, MAX_LIMIT);
    }

    #[test]
    fn policy_does_not_change_plan_hash() {
        use crate::config::model::{Channel, Config, Group, PlaylistSource};

        let source = PlaylistSource {
            id: "s".into(),
            url: "http://example.invalid/a.m3u".into(),
            ..Default::default()
        };
        let mut config = Config::default();
        config.groups.push(Group {
            id: "g".into(),
            origin: "sync".into(),
            source_id: "s".into(),
            channels: vec![
                Channel {
                    id: "a".into(),
                    name: "A".into(),
                    source_id: "s".into(),
                    source_key: "k1".into(),
                    ..Channel::default()
                },
                Channel {
                    id: "b".into(),
                    name: "A".into(),
                    source_id: "s".into(),
                    source_key: "k2".into(),
                    ..Channel::default()
                },
            ],
            ..Group::default()
        });
        config.playlist.sources.push(source.clone());
        let before = crate::quality::identity::plan_hash(&config, &source);
        config.groups[0].same_name = Some(policy(
            "speed",
            1,
            vec![item("A", Some("resolution"), None)],
        ));
        let after = crate::quality::identity::plan_hash(&config, &source);
        assert_eq!(before, after, "同名规则不属于质量规划字段");
    }

    #[test]
    fn resolve_inherits_and_allows_explicit_unlimited() {
        let p = policy(
            "speed",
            2,
            vec![
                item("CCTV-1", None, Some(0)),
                item("CCTV-5", Some("base"), None),
            ],
        );
        let resolved = resolve(Some(&p));
        assert_eq!(
            resolved.rule("cctv-1"),
            Rule {
                order: Order::Speed,
                limit: 0
            }
        );
        assert_eq!(
            resolved.rule("cctv-5"),
            Rule {
                order: Order::Base,
                limit: 2
            }
        );
        assert_eq!(
            resolved.rule("other"),
            Rule {
                order: Order::Speed,
                limit: 2
            }
        );
    }
}

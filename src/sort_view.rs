//! 分组排序视图：按名称把频道排成三段。
//!
//! 有效顺序 = 置顶项匹配频道 + 其余未匹配频道（保持基础顺序） + 置底项匹配频道。
//! 投影只在播放输出与前端展示时派生，不改写 `Group.channels` 的基础顺序。

use std::collections::{HashMap, HashSet};

use anyhow::bail;

use crate::config::model::{Channel, Group, SortView, SortViewItem};

/// 每个分组最多保留的视图项数，与现有覆盖/预览上限一致。
pub const MAX_ITEMS: usize = 5000;

/// 排序键使用 ASCII 空白规则：空格、制表、回车、换行。
///
/// 只折叠这些空白，只把 ASCII `A-Z` 转小写；其他码位逐字节比较。
/// 这样 Rust 与浏览器实现不会受 Unicode 归一化或 locale 影响。
fn is_key_whitespace(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n')
}

/// 生成可移植的匹配键。空名称返回空串。
pub fn key(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut pending_space = false;
    for ch in name.chars() {
        if is_key_whitespace(ch) {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch.to_ascii_lowercase());
    }
    out
}

/// 用显示名和区构造视图项。`zone` 只能是 `top` 或 `bottom`。
pub fn item(name: &str, zone: &str) -> SortViewItem {
    SortViewItem {
        key: key(name),
        name: name.to_string(),
        zone: if zone == "bottom" {
            "bottom".into()
        } else {
            "top".into()
        },
    }
}

/// 校验视图。写入接口与 `config::validate` 共用。
pub fn validate(view: &SortView) -> anyhow::Result<()> {
    if view.items.len() > MAX_ITEMS {
        bail!("最多 {MAX_ITEMS} 项，当前 {} 项", view.items.len());
    }
    let mut seen = HashSet::new();
    let mut top_index = 0usize;
    let mut bottom_index = 0usize;
    for (index, view_item) in view.items.iter().enumerate() {
        let label = match view_item.zone.as_str() {
            "top" => {
                top_index += 1;
                format!("置顶区第 {top_index} 项")
            }
            "bottom" => {
                bottom_index += 1;
                format!("置底区第 {bottom_index} 项")
            }
            _ => format!("第 {} 项", index + 1),
        };
        let expected = key(&view_item.name);
        if expected.is_empty() {
            bail!("{label}的显示名不能为空");
        }
        if view_item.zone != "top" && view_item.zone != "bottom" {
            bail!("{label}的区必须是 top 或 bottom");
        }
        if view_item.key != expected {
            bail!("{label}的匹配键与显示名不一致");
        }
        if !seen.insert(view_item.key.as_str()) {
            bail!("{label}的匹配键重复: {}", view_item.key);
        }
    }
    Ok(())
}

/// 修复加载的存储数据。保守策略：结构损坏时丢弃整个视图；重复项保留先出现的。
///
/// 修复不改动基础频道数组。空视图清为 `None`。
pub fn repair(view: Option<SortView>) -> Option<SortView> {
    let mut view = view?;
    if view.items.is_empty() {
        return None;
    }
    if view.items.len() > MAX_ITEMS {
        tracing::warn!(items = view.items.len(), "排序视图项数超限；已丢弃该视图");
        return None;
    }
    let mut seen = HashSet::new();
    let mut items = Vec::with_capacity(view.items.len());
    for view_item in view.items.drain(..) {
        let mut view_item = view_item;
        if view_item.zone.trim().is_empty() {
            view_item.zone = "top".into();
        }
        if view_item.zone != "top" && view_item.zone != "bottom" {
            tracing::warn!(zone = %view_item.zone, "排序视图区不合法；已丢弃该视图");
            return None;
        }
        let expected = key(&view_item.name);
        if expected.is_empty() {
            tracing::warn!("排序视图名称不合法；已丢弃该视图");
            return None;
        }
        if view_item.key.is_empty() {
            view_item.key = expected.clone();
        } else if view_item.key != expected {
            tracing::warn!("排序视图匹配键与显示名不一致；已丢弃该视图");
            return None;
        }
        if !seen.insert(view_item.key.clone()) {
            continue;
        }
        items.push(view_item);
    }
    if items.is_empty() {
        None
    } else {
        Some(SortView { items })
    }
}

/// 排序视图投影后的频道下标。
///
/// 防御性保证每个频道下标恰好出现一次：视图数据异常（重复键、未知区）
/// 按首个有效项处理，未知区按置顶处理。
pub fn ordered_indices(group: &Group) -> Vec<usize> {
    let total = group.channels.len();
    let Some(view) = &group.sort_view else {
        return (0..total).collect();
    };
    if view.items.is_empty() {
        return (0..total).collect();
    }

    let mut ranks: HashMap<&str, (usize, bool)> = HashMap::new();
    for (index, view_item) in view.items.iter().enumerate() {
        if view_item.key.is_empty() {
            continue;
        }
        let bottom = view_item.zone == "bottom";
        ranks
            .entry(view_item.key.as_str())
            .or_insert((index, bottom));
    }

    let mut top: Vec<(usize, usize)> = Vec::new();
    let mut bottom: Vec<(usize, usize)> = Vec::new();
    let mut rest = Vec::new();
    for (original, channel) in group.channels.iter().enumerate() {
        let channel_key = key(&channel.name);
        if !channel_key.is_empty() {
            if let Some(&(rank, is_bottom)) = ranks.get(channel_key.as_str()) {
                if is_bottom {
                    bottom.push((rank, original));
                } else {
                    top.push((rank, original));
                }
                continue;
            }
        }
        rest.push(original);
    }
    top.sort_unstable();
    bottom.sort_unstable();

    let mut out = Vec::with_capacity(total);
    out.extend(top.into_iter().map(|(_, index)| index));
    out.extend(rest);
    out.extend(bottom.into_iter().map(|(_, index)| index));
    out
}

/// 按排序视图返回频道引用。没有视图时返回基础顺序。
pub fn ordered_channels(group: &Group) -> Vec<&Channel> {
    ordered_indices(group)
        .into_iter()
        .map(|index| &group.channels[index])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn channel(id: &str, name: &str) -> Channel {
        Channel {
            id: id.into(),
            name: name.into(),
            ..Channel::default()
        }
    }

    fn group(channels: Vec<Channel>, items: &[(&str, &str)]) -> Group {
        Group {
            channels,
            sort_view: if items.is_empty() {
                None
            } else {
                Some(SortView {
                    items: items.iter().map(|(name, zone)| item(name, zone)).collect(),
                })
            },
            ..Group::default()
        }
    }

    fn ids(group: &Group) -> Vec<&str> {
        ordered_channels(group)
            .into_iter()
            .map(|channel| channel.id.as_str())
            .collect()
    }

    #[test]
    fn key_trims_and_collapses_ascii_whitespace_only() {
        assert_eq!(key("  CCTV-1  "), "cctv-1");
        assert_eq!(key("CCTV\t - \n1"), "cctv - 1");
        assert_eq!(key("CCTV　1"), "cctv　1");
        assert_eq!(key("　CCTV-1　"), "　cctv-1　");
        assert_eq!(key("Café"), "café");
        assert_eq!(key("   "), "");
    }

    #[test]
    fn single_top_item_moves_all_same_name_to_front() {
        let g = group(
            vec![
                channel("a", "A"),
                channel("x", "X"),
                channel("b", "B"),
                channel("a2", "a"),
            ],
            &[("A", "top")],
        );
        assert_eq!(ids(&g), vec!["a", "a2", "x", "b"]);
    }

    #[test]
    fn single_bottom_item_moves_to_end() {
        let g = group(
            vec![channel("a", "A"), channel("x", "X"), channel("b", "B")],
            &[("B", "bottom")],
        );
        assert_eq!(ids(&g), vec!["a", "x", "b"]);
    }

    #[test]
    fn top_and_bottom_keep_item_order_and_rest_order() {
        let g = group(
            vec![
                channel("a", "A"),
                channel("x", "X"),
                channel("b", "B"),
                channel("y", "Y"),
                channel("a2", "A"),
            ],
            &[("B", "top"), ("A", "top"), ("Y", "bottom")],
        );
        assert_eq!(ids(&g), vec!["b", "a", "a2", "x", "y"]);
    }

    #[test]
    fn projection_is_idempotent() {
        let mut g = group(
            vec![
                channel("a", "A"),
                channel("x", "X"),
                channel("b", "B"),
                channel("y", "Y"),
            ],
            &[("B", "top"), ("A", "top")],
        );
        let first = ordered_indices(&g);
        let mut channels = g.channels.clone();
        let reordered: Vec<Channel> = first.iter().map(|&i| channels[i].clone()).collect();
        g.channels = reordered;
        assert_eq!(ordered_indices(&g), (0..4).collect::<Vec<_>>());
        let _ = &mut channels;
    }

    #[test]
    fn repair_drops_malformed_and_later_duplicates() {
        let view = SortView {
            items: vec![
                SortViewItem {
                    key: "a".into(),
                    name: "A".into(),
                    zone: "top".into(),
                },
                SortViewItem {
                    key: "a".into(),
                    name: "A".into(),
                    zone: "bottom".into(),
                },
            ],
        };
        assert_eq!(repair(Some(view)).expect("保留首个").items.len(), 1);

        let bad = SortView {
            items: vec![SortViewItem {
                key: "a".into(),
                name: "A".into(),
                zone: "middle".into(),
            }],
        };
        assert!(repair(Some(bad)).is_none());
        assert!(repair(Some(SortView { items: vec![] })).is_none());
    }

    #[test]
    fn validate_rejects_bad_items() {
        let mut view = SortView { items: vec![] };
        assert!(validate(&view).is_ok());

        view.items.push(SortViewItem {
            key: "a".into(),
            name: "A".into(),
            zone: "middle".into(),
        });
        assert!(validate(&view).is_err());

        view.items[0].zone = "top".into();
        view.items[0].key = "wrong".into();
        assert!(validate(&view).is_err());

        view.items[0].key = "a".into();
        view.items.push(SortViewItem {
            key: "a".into(),
            name: "A".into(),
            zone: "top".into(),
        });
        assert!(validate(&view).is_err());

        let blank = SortView {
            items: vec![item(" \t\n", "top")],
        };
        assert!(validate(&blank).is_err(), "纯 ASCII 空白显示名应拒绝");
        let full_width = SortView {
            items: vec![item("\u{3000}", "top")],
        };
        assert!(validate(&full_width).is_ok(), "非 ASCII 空白按匹配键保留");
        let nel = SortView {
            items: vec![item("\u{85}", "top")],
        };
        assert!(validate(&nel).is_ok(), "U+0085 与匹配键规则一致");
        let long_name = "A".repeat(201);
        let long = SortView {
            items: vec![item(&long_name, "top")],
        };
        assert!(validate(&long).is_ok(), "与频道名称一样不设 200 字符上限");
        let repaired = repair(Some(long)).expect("长名称视图应保留");
        assert_eq!(repaired.items[0].name, long_name);

        let bad_bottom = SortView {
            items: vec![
                item("A", "top"),
                item("B", "top"),
                SortViewItem {
                    key: "wrong".into(),
                    name: "C".into(),
                    zone: "bottom".into(),
                },
            ],
        };
        let err = validate(&bad_bottom).expect_err("置底项键不一致应拒绝");
        assert!(err.to_string().contains("置底区第 1 项"), "{err}");
    }

    #[test]
    fn config_normalize_drops_malformed_view_and_validates_good_view() {
        let mut config = crate::config::model::Config::default();
        let mut group = group(vec![channel("a", "A"), channel("b", "B")], &[("B", "top")]);
        group.id = "g".into();
        group.origin = "sync".into();
        assert!(crate::config::validate(&config).is_ok());
        config.groups.push(group);
        assert!(crate::config::validate(&config).is_ok());

        config.groups[0].sort_view = Some(SortView {
            items: vec![SortViewItem {
                key: "b".into(),
                name: "B".into(),
                zone: "middle".into(),
            }],
        });
        assert!(crate::config::validate(&config).is_err());
        config.normalize();
        assert!(
            config.groups[0].sort_view.is_none(),
            "非法视图应在加载时丢弃"
        );
        assert_eq!(config.groups[0].channels.len(), 2, "修复不得改基础频道");
    }

    #[test]
    fn view_does_not_change_plan_hash() {
        let source = crate::config::model::PlaylistSource {
            id: "s".into(),
            url: "http://example.invalid/a.m3u".into(),
            ..Default::default()
        };
        let mut config = crate::config::model::Config::default();
        let mut g = group(
            vec![
                Channel {
                    source_id: "s".into(),
                    source_key: "k1".into(),
                    ..channel("a", "A")
                },
                Channel {
                    source_id: "s".into(),
                    source_key: "k2".into(),
                    ..channel("b", "B")
                },
            ],
            &[],
        );
        g.id = "g".into();
        g.origin = "sync".into();
        g.source_id = "s".into();
        config.groups.push(g);
        config.playlist.sources.push(source.clone());
        let before = crate::quality::identity::plan_hash(&config, &source);
        config.groups[0].sort_view = Some(SortView {
            items: vec![item("B", "top")],
        });
        let after = crate::quality::identity::plan_hash(&config, &source);
        assert_eq!(before, after, "排序视图不属于质量规划字段");
    }

    #[test]
    fn shared_vectors_match_both_implementations() {
        let raw = include_str!("../tests/fixtures/sort-view-vectors.json");
        let fixture: Value = serde_json::from_str(raw).expect("排序视图测试向量解析");
        let cases = fixture["cases"].as_array().expect("cases 数组");
        for case in cases {
            let name = case["name"].as_str().expect("case 名称");
            let channels: Vec<Channel> = case["channels"]
                .as_array()
                .expect("channels 数组")
                .iter()
                .map(|entry| {
                    channel(
                        entry["id"].as_str().expect("频道 id"),
                        entry["name"].as_str().expect("频道名称"),
                    )
                })
                .collect();
            let items: Vec<SortViewItem> = case["view"]["items"]
                .as_array()
                .expect("view.items 数组")
                .iter()
                .map(|entry| SortViewItem {
                    key: entry["key"].as_str().expect("视图 key").to_string(),
                    name: entry["name"].as_str().expect("视图名称").to_string(),
                    zone: entry["zone"].as_str().unwrap_or("top").to_string(),
                })
                .collect();
            let expected: Vec<&str> = case["expected"]
                .as_array()
                .expect("expected 数组")
                .iter()
                .map(|entry| entry.as_str().expect("期望 id"))
                .collect();
            let g = Group {
                channels,
                sort_view: if items.is_empty() {
                    None
                } else {
                    Some(SortView { items })
                },
                ..Group::default()
            };
            assert_eq!(ids(&g), expected, "测试向量失败: {name}");
        }
    }
}

//! 同名排序用的测量快照。
//!
//! 只读 `quality_results` 的最新一行；不使用内存 `QualityState`。
//! 快照按请求构建，不跨请求缓存。

use std::collections::HashMap;

use crate::{
    config::model::Channel,
    db::SharedConn,
    quality::store::{QualityResult, QualityStore},
};

/// 结果表里的稳定键。与质量引擎写入的结果键同形。
pub fn result_key(gid: &str, channel: &Channel) -> String {
    if channel.source_id.is_empty() {
        format!("channel:{gid}/{}", channel.id)
    } else {
        format!("sync:{}:{}", channel.source_id, channel.source_key)
    }
}

/// 一次有效测量。字段没有值时表示该指标不可用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metric {
    pub speed_kib: Option<u32>,
    pub resolution: Option<Resolution>,
    pub measured_at: i64,
}

/// 实测分辨率。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolution {
    pub width: u16,
    pub height: u16,
}

impl Resolution {
    pub fn pixels(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// 需要查询的一条频道测量。
#[derive(Debug, Clone)]
pub struct MetricRequest {
    pub result_key: String,
    pub gid: String,
    pub cid: String,
    pub url_hash: String,
}

/// 请求级测量快照，按频道位置索引。
#[derive(Debug, Clone, Default)]
pub struct MetricSnapshot {
    entries: HashMap<String, HashMap<String, Metric>>,
}

impl MetricSnapshot {
    pub fn get(&self, gid: &str, cid: &str) -> Option<&Metric> {
        self.entries.get(gid).and_then(|group| group.get(cid))
    }

    pub fn insert(&mut self, gid: &str, cid: &str, metric: Metric) {
        self.entries
            .entry(gid.to_string())
            .or_default()
            .insert(cid.to_string(), metric);
    }

    pub fn is_empty(&self) -> bool {
        self.entries.values().all(HashMap::is_empty)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.values().map(HashMap::len).sum()
    }
}

/// 从查询结果构造快照。地址哈希必须与频道当前地址一致。
pub fn snapshot_from_rows(
    requests: &[MetricRequest],
    rows: &HashMap<String, QualityResult>,
) -> MetricSnapshot {
    let mut snapshot = MetricSnapshot::default();
    for request in requests {
        let Some(row) = rows.get(&request.result_key) else {
            continue;
        };
        if row.url_hash != request.url_hash {
            continue;
        }
        let speed_kib = row.speed_kib.filter(|value| *value > 0);
        let resolution = match (
            row.width.filter(|value| *value > 0),
            row.height.filter(|value| *value > 0),
        ) {
            (Some(width), Some(height)) => Some(Resolution { width, height }),
            _ => None,
        };
        if speed_kib.is_none() && resolution.is_none() {
            continue;
        }
        snapshot.insert(
            &request.gid,
            &request.cid,
            Metric {
                speed_kib,
                resolution,
                measured_at: row.measured_at,
            },
        );
    }
    snapshot
}

/// 查询测量并构造快照。失败返回错误，由调用方决定回退或提示。
pub async fn load(
    conn: SharedConn,
    requests: Vec<MetricRequest>,
) -> anyhow::Result<MetricSnapshot> {
    if requests.is_empty() {
        return Ok(MetricSnapshot::default());
    }
    let keys: Vec<String> = requests
        .iter()
        .map(|request| request.result_key.clone())
        .collect();
    let rows = tokio::task::spawn_blocking(move || QualityStore::new(conn).get_many(&keys))
        .await
        .map_err(|error| anyhow::anyhow!("测量查询任务失败: {error}"))?
        .map_err(|error| anyhow::anyhow!("测量查询失败: {error}"))?;
    Ok(snapshot_from_rows(&requests, &rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> MetricRequest {
        MetricRequest {
            result_key: "channel:g1/c1".into(),
            gid: "g1".into(),
            cid: "c1".into(),
            url_hash: "abc".into(),
        }
    }

    fn row() -> QualityResult {
        QualityResult {
            key: "channel:g1/c1".into(),
            url_hash: "abc".into(),
            speed_kib: Some(1200),
            width: Some(1920),
            height: Some(1080),
            measured_at: 99,
            ..QualityResult::default()
        }
    }

    #[test]
    fn snapshot_rejects_url_mismatch() {
        let mut rows = HashMap::new();
        rows.insert("channel:g1/c1".to_string(), row());
        let mut bad = request();
        bad.url_hash = "other".into();
        assert_eq!(snapshot_from_rows(&[bad], &rows).len(), 0);
        let snapshot = snapshot_from_rows(&[request()], &rows);
        assert_eq!(snapshot.get("g1", "c1").unwrap().speed_kib, Some(1200));
    }

    #[test]
    fn snapshot_ignores_zero_and_empty_metrics() {
        let mut rows = HashMap::new();
        rows.insert(
            "channel:g1/c1".to_string(),
            QualityResult {
                key: "channel:g1/c1".into(),
                url_hash: "abc".into(),
                speed_kib: Some(0),
                width: Some(0),
                height: Some(1080),
                ..QualityResult::default()
            },
        );
        assert_eq!(snapshot_from_rows(&[request()], &rows).len(), 0);
    }
}

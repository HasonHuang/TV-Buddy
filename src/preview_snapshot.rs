//! 面板预检的频道快照。
//!
//! 一次手动读取保存上游 M3U 正文。分组、名称规则与频道级处理用同一个
//! `snapshot_id` 重算，不再回源。快照只在内存，不落盘。
//!
//! 见 `docs/design/03-http-contract.md` 的预检章节。

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::config::model::PlaylistSource;

/// 默认快照有效期。每次成功读取/重算都续期。
const DEFAULT_TTL: Duration = Duration::from_secs(30 * 60);
/// 同时保留的快照数。
const DEFAULT_MAX_SNAPSHOTS: usize = 4;
/// 单个快照的正文上限。
const DEFAULT_MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;
/// 全部快照的正文总量上限。
const DEFAULT_MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;

/// 快照元数据，返回给前端。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PreviewSnapshotMeta {
    pub id: String,
    /// 抓取时刻，Unix 秒。
    pub fetched_at: u64,
    /// 过期时刻，Unix 秒。
    pub expires_at: u64,
}

/// 快照读取失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotError {
    /// 未知 id、已过期或已被淘汰。
    Expired,
    /// 抓取参数或源 id 与快照不一致。
    Stale,
}

struct PreviewSnapshot {
    id: String,
    fingerprint: String,
    source_id: Option<String>,
    body: Arc<str>,
    last_used: Instant,
    fetched_at: u64,
    expires_at: u64,
}

/// 进程内快照表。按最后使用时间淘汰。
pub struct PreviewSnapshots {
    inner: Mutex<HashMap<String, PreviewSnapshot>>,
    ttl: Duration,
    max_snapshots: usize,
    max_snapshot_bytes: usize,
    max_total_bytes: usize,
}

impl Default for PreviewSnapshots {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewSnapshots {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            ttl: DEFAULT_TTL,
            max_snapshots: DEFAULT_MAX_SNAPSHOTS,
            max_snapshot_bytes: DEFAULT_MAX_SNAPSHOT_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        }
    }

    /// 测试用的自定义上限。
    #[cfg(test)]
    fn with_limits(
        ttl: Duration,
        max_snapshots: usize,
        max_snapshot_bytes: usize,
        max_total_bytes: usize,
    ) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            ttl,
            max_snapshots,
            max_snapshot_bytes,
            max_total_bytes,
        }
    }

    /// 保存或替换正文。超过单快照上限时返回 `None`。
    ///
    /// 同一 `(fingerprint, source_id)` 复用原 id，旧 id 继续有效。
    pub fn insert(
        &self,
        source_id: Option<&str>,
        fingerprint: &str,
        body: &str,
    ) -> Option<PreviewSnapshotMeta> {
        let source_id = source_id.filter(|id| !id.is_empty()).map(str::to_string);
        if body.len() > self.max_snapshot_bytes {
            self.remove_matching(fingerprint, source_id.as_deref());
            return None;
        }

        let now = Instant::now();
        let now_epoch = now_secs();
        let expires_at = now_epoch.saturating_add(self.ttl.as_secs());
        let body: Arc<str> = Arc::from(body);
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());

        let existing = guard
            .iter()
            .find(|(_, snapshot)| {
                snapshot.fingerprint == fingerprint
                    && snapshot.source_id.as_deref() == source_id.as_deref()
            })
            .map(|(id, _)| id.clone());

        if let Some(id) = existing {
            if let Some(snapshot) = guard.get_mut(&id) {
                snapshot.body = body;
                snapshot.last_used = now;
                snapshot.fetched_at = now_epoch;
                snapshot.expires_at = expires_at;
            }
            self.evict_locked(&mut guard, &id);
            return guard.get(&id).map(meta_of);
        }

        let mut id = Uuid::new_v4().to_string();
        while guard.contains_key(&id) {
            id = Uuid::new_v4().to_string();
        }
        guard.insert(
            id.clone(),
            PreviewSnapshot {
                id: id.clone(),
                fingerprint: fingerprint.to_string(),
                source_id,
                body,
                last_used: now,
                fetched_at: now_epoch,
                expires_at,
            },
        );
        self.evict_locked(&mut guard, &id);
        guard.get(&id).map(meta_of)
    }

    /// 读取快照；成功时续期。
    ///
    /// `source_id` 为 `Some` 且快照尚未绑定源时，认领该 id；已绑定且不同
    /// 返回 [`SnapshotError::Stale`]。
    pub fn get(
        &self,
        id: &str,
        source_id: Option<&str>,
        fingerprint: &str,
    ) -> Result<(Arc<str>, PreviewSnapshotMeta), SnapshotError> {
        let source_id = source_id.filter(|value| !value.is_empty());
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let expired = match guard.get(id) {
            Some(snapshot) => !self.ttl.is_zero() && snapshot.last_used.elapsed() >= self.ttl,
            None => true,
        };
        if expired {
            guard.remove(id);
            return Err(SnapshotError::Expired);
        }
        let Some(snapshot) = guard.get_mut(id) else {
            return Err(SnapshotError::Expired);
        };
        if snapshot.fingerprint != fingerprint {
            return Err(SnapshotError::Stale);
        }
        match (&snapshot.source_id, source_id) {
            (Some(stored), Some(requested)) if stored != requested => {
                return Err(SnapshotError::Stale);
            }
            (None, Some(requested)) => snapshot.source_id = Some(requested.to_string()),
            _ => {}
        }
        snapshot.last_used = Instant::now();
        snapshot.expires_at = now_secs().saturating_add(self.ttl.as_secs());
        Ok((snapshot.body.clone(), meta_of(snapshot)))
    }

    /// 清空全部快照。
    pub fn clear(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }

    /// 清掉一个已保存源的全部快照。
    pub fn clear_source(&self, source_id: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        guard.retain(|_, snapshot| snapshot.source_id.as_deref() != Some(source_id));
    }

    /// 抓取参数变化后，只清掉与新参数不符的快照。
    ///
    /// 用户可能先用新参数读取频道，再保存。此时新快照必须保留。
    pub fn clear_source_changed(&self, source_id: &str, fingerprint: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        guard.retain(|_, snapshot| {
            !(snapshot.source_id.as_deref() == Some(source_id)
                && snapshot.fingerprint != fingerprint)
        });
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }

    #[cfg(test)]
    fn force_expire(&self, id: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(snapshot) = guard.get_mut(id) {
            let back = self.ttl.saturating_add(Duration::from_secs(1));
            snapshot.last_used = Instant::now()
                .checked_sub(back)
                .unwrap_or_else(Instant::now);
        }
    }

    fn remove_matching(&self, fingerprint: &str, source_id: Option<&str>) {
        let mut guard = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        guard.retain(|_, snapshot| {
            !(snapshot.fingerprint == fingerprint && snapshot.source_id.as_deref() == source_id)
        });
    }

    /// 淘汰最久未用的快照，直到数量与字节上限都满足。保留 `keep`。
    fn evict_locked(&self, map: &mut HashMap<String, PreviewSnapshot>, keep: &str) {
        loop {
            let total: usize = map.values().map(|snapshot| snapshot.body.len()).sum();
            if map.len() <= self.max_snapshots && total <= self.max_total_bytes {
                return;
            }
            let victim = map
                .iter()
                .filter(|(id, _)| id.as_str() != keep)
                .min_by_key(|(_, snapshot)| snapshot.last_used)
                .map(|(id, _)| id.clone());
            let Some(victim) = victim else {
                return;
            };
            map.remove(&victim);
        }
    }
}

/// 抓取参数指纹。模式也参与：聚合与托管的抓取路径不同。
pub fn fingerprint(source: &PlaylistSource) -> String {
    let value = serde_json::json!({
        "url": source.url.trim(),
        "headers": &source.headers,
        "proxy": &source.proxy,
        "mode": source.mode.trim(),
    });
    let bytes = serde_json::to_vec(&value).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    format!("{digest:x}")
}

fn meta_of(snapshot: &PreviewSnapshot) -> PreviewSnapshotMeta {
    PreviewSnapshotMeta {
        id: snapshot.id.clone(),
        fetched_at: snapshot.fetched_at,
        expires_at: snapshot.expires_at,
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(url: &str) -> PlaylistSource {
        PlaylistSource {
            url: url.into(),
            mode: "sync".into(),
            ..PlaylistSource::default()
        }
    }

    #[test]
    fn insert_and_get_roundtrip() {
        let snapshots = PreviewSnapshots::new();
        let key = fingerprint(&source("http://up/a.m3u"));
        let meta = snapshots
            .insert(Some("s1"), &key, "#EXTM3U\n")
            .expect("应保存");
        let (body, got) = snapshots.get(&meta.id, Some("s1"), &key).expect("应读取");
        assert_eq!(&*body, "#EXTM3U\n");
        assert_eq!(got.id, meta.id);
        assert!(got.expires_at >= meta.expires_at);
    }

    #[test]
    fn same_fingerprint_reuses_id() {
        let snapshots = PreviewSnapshots::new();
        let key = fingerprint(&source("http://up/a.m3u"));
        let first = snapshots.insert(Some("s1"), &key, "a").expect("第一次");
        let second = snapshots.insert(Some("s1"), &key, "b").expect("第二次");
        assert_eq!(first.id, second.id);
        assert_eq!(snapshots.len(), 1);
        let (body, _) = snapshots
            .get(&first.id, Some("s1"), &key)
            .expect("旧 id 仍有效");
        assert_eq!(&*body, "b");
    }

    #[test]
    fn fingerprint_mismatch_is_stale() {
        let snapshots = PreviewSnapshots::new();
        let key = fingerprint(&source("http://up/a.m3u"));
        let meta = snapshots.insert(Some("s1"), &key, "a").expect("保存");
        let other = fingerprint(&source("http://up/b.m3u"));
        assert_eq!(
            snapshots.get(&meta.id, Some("s1"), &other),
            Err(SnapshotError::Stale)
        );
    }

    #[test]
    fn source_id_is_sticky() {
        let snapshots = PreviewSnapshots::new();
        let key = fingerprint(&source("http://up/a.m3u"));
        let meta = snapshots.insert(None, &key, "a").expect("保存");
        snapshots
            .get(&meta.id, Some("s1"), &key)
            .expect("新源可认领 id");
        assert_eq!(
            snapshots.get(&meta.id, Some("s2"), &key),
            Err(SnapshotError::Stale)
        );
        snapshots
            .get(&meta.id, None, &key)
            .expect("不提供 id 时允许");
    }

    #[test]
    fn lru_evicts_oldest() {
        let snapshots = PreviewSnapshots::with_limits(Duration::from_secs(60), 2, 1024, 4096);
        let key = fingerprint(&source("http://up/a.m3u"));
        let first = snapshots.insert(Some("s1"), &key, "a").expect("一");
        let second = snapshots.insert(Some("s2"), &key, "b").expect("二");
        let third = snapshots.insert(Some("s3"), &key, "c").expect("三");
        assert_eq!(snapshots.len(), 2);
        assert_eq!(
            snapshots.get(&first.id, Some("s1"), &key),
            Err(SnapshotError::Expired)
        );
        snapshots
            .get(&second.id, Some("s2"), &key)
            .expect("第二个保留");
        snapshots
            .get(&third.id, Some("s3"), &key)
            .expect("第三个保留");
    }

    #[test]
    fn oversized_body_is_not_cached() {
        let snapshots = PreviewSnapshots::with_limits(Duration::from_secs(60), 2, 3, 100);
        let key = fingerprint(&source("http://up/a.m3u"));
        assert!(snapshots.insert(Some("s1"), &key, "1234").is_none());
        assert_eq!(snapshots.len(), 0);
    }

    #[test]
    fn total_bytes_evicts_oldest() {
        let snapshots = PreviewSnapshots::with_limits(Duration::from_secs(60), 4, 8, 8);
        let key = fingerprint(&source("http://up/a.m3u"));
        let first = snapshots.insert(Some("s1"), &key, "12345").expect("一");
        let second = snapshots.insert(Some("s2"), &key, "67890").expect("二");
        assert_eq!(snapshots.len(), 1);
        assert_eq!(
            snapshots.get(&first.id, Some("s1"), &key),
            Err(SnapshotError::Expired)
        );
        snapshots
            .get(&second.id, Some("s2"), &key)
            .expect("第二个保留");
    }

    #[test]
    fn expired_snapshot_is_removed() {
        let snapshots = PreviewSnapshots::with_limits(Duration::from_secs(60), 2, 1024, 4096);
        let key = fingerprint(&source("http://up/a.m3u"));
        let meta = snapshots.insert(Some("s1"), &key, "a").expect("保存");
        snapshots.force_expire(&meta.id);
        assert_eq!(
            snapshots.get(&meta.id, Some("s1"), &key),
            Err(SnapshotError::Expired)
        );
        assert_eq!(snapshots.len(), 0);
    }

    #[test]
    fn clear_source_keeps_other_sources() {
        let snapshots = PreviewSnapshots::new();
        let key = fingerprint(&source("http://up/a.m3u"));
        let one = snapshots.insert(Some("s1"), &key, "a").expect("一");
        let two = snapshots.insert(Some("s2"), &key, "b").expect("二");
        snapshots.clear_source("s1");
        assert_eq!(
            snapshots.get(&one.id, Some("s1"), &key),
            Err(SnapshotError::Expired)
        );
        snapshots
            .get(&two.id, Some("s2"), &key)
            .expect("第二个保留");
    }

    #[test]
    fn clear_source_changed_keeps_new_fingerprint() {
        let snapshots = PreviewSnapshots::new();
        let old = fingerprint(&source("http://up/a.m3u"));
        let new = fingerprint(&source("http://up/b.m3u"));
        let stale = snapshots.insert(Some("s1"), &old, "stale").expect("旧");
        let fresh = snapshots.insert(Some("s1"), &new, "fresh").expect("新");
        let other = snapshots.insert(Some("s2"), &old, "other").expect("其他源");
        snapshots.clear_source_changed("s1", &new);
        assert_eq!(
            snapshots.get(&stale.id, Some("s1"), &old),
            Err(SnapshotError::Expired)
        );
        snapshots
            .get(&fresh.id, Some("s1"), &new)
            .expect("新参数快照保留");
        snapshots
            .get(&other.id, Some("s2"), &old)
            .expect("其他源保留");
    }

    #[test]
    fn fingerprint_changes_with_fetch_params() {
        let one = fingerprint(&source("http://up/a.m3u"));
        let mut other = source("http://up/a.m3u");
        other.mode = "proxy".into();
        assert_ne!(one, fingerprint(&other));
        other.mode = "sync".into();
        other.headers.push("X-A: 1".into());
        assert_ne!(one, fingerprint(&other));
    }
}

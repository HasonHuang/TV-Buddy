//! 订阅源持久缓存。
//!
//! 目标 v0.8.2 的聚合源正文与状态可跨进程重启保留（F-020）。
//! 本模块把正文和状态写入 `<cache>/subs/`：
//!
//! - `sub_url/<sha256(key)>.json`：源正文 + 抓取时间；
//! - `subs/status.json`：每个源最近一次抓取状态。
//!
//! 时间用 Unix 秒而不是 `Instant`，重启后仍可比较。

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Mutex, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{config::model::Config, quality::task_store::TaskStore, subs::SourceStatus};

/// 一条源正文缓存。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    key: String,
    body: String,
    stored_at: u64,
}

/// 源状态落盘元数据。用于 gate 进度节流。
struct GateFlush {
    phase: String,
    at: i64,
}

/// 源状态表与 gate 进度节流记录。
#[derive(Default)]
struct StatusTable {
    statuses: HashMap<String, SourceStatus>,
    gate_flushed: HashMap<String, GateFlush>,
}

/// 订阅源缓存：正文 + 状态。
pub struct SourceCache {
    dir: PathBuf,
    status_path: PathBuf,
    ttl: RwLock<Duration>,
    entries: Mutex<HashMap<String, Record>>,
    status: Mutex<StatusTable>,
    write_lock: Mutex<()>,
}

impl SourceCache {
    /// 从磁盘加载；损坏条目跳过，不阻塞启动。
    pub fn load(cache_dir: &Path, ttl: Duration) -> Self {
        let dir = cache_dir.join("sub_url");
        let status_path = cache_dir.join("subs").join("status.json");
        let _ = fs::create_dir_all(&dir);

        let mut entries = HashMap::new();
        if let Ok(read) = fs::read_dir(&dir) {
            for entry in read.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                let Ok(record) = serde_json::from_slice::<Record>(&bytes) else {
                    continue;
                };
                if !record.key.is_empty() {
                    entries.insert(record.key.clone(), record);
                }
            }
        }

        let statuses = fs::read(&status_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<HashMap<String, SourceStatus>>(&bytes).ok())
            .unwrap_or_default();

        Self {
            dir,
            status_path,
            ttl: RwLock::new(ttl),
            entries: Mutex::new(entries),
            status: Mutex::new(StatusTable {
                statuses,
                gate_flushed: HashMap::new(),
            }),
            write_lock: Mutex::new(()),
        }
    }

    /// 更新源缓存默认 TTL。
    pub fn set_ttl(&self, ttl: Duration) {
        *self.ttl.write().unwrap_or_else(|error| error.into_inner()) = ttl;
    }

    /// 按源级 TTL 读取；`ttl` 为零表示不按时间失效。
    pub fn get_with_ttl(&self, key: &str, ttl: Duration) -> Option<String> {
        let guard = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let record = guard.get(key)?;
        if ttl.is_zero() || now_secs().saturating_sub(record.stored_at) < ttl.as_secs() {
            Some(record.body.clone())
        } else {
            None
        }
    }

    /// 写入正文；`stored_at` 为当前 Unix 秒。
    ///
    /// 写锁覆盖内存与磁盘两步，使 `put` 与 `clear` 串行执行。
    /// 因此 `clear` 返回后不会再有旧条目落盘。
    pub fn put(&self, key: &str, body: String) {
        let record = Record {
            key: key.to_string(),
            body,
            stored_at: now_secs(),
        };
        let _write_guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        {
            let mut guard = self
                .entries
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            guard.insert(key.to_string(), record.clone());
        }
        let path = self.dir.join(format!("{}.json", digest(key)));
        let _ = write_atomic(&path, &serde_json::to_vec(&record).unwrap_or_default());
    }

    /// 当前正文条目数。
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }

    /// 当前没有正文条目。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 清空正文缓存；状态保留。
    pub fn clear(&self) {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.clear_locked();
    }

    /// 在持有 `write_lock` 时清空内存与磁盘正文。
    fn clear_locked(&self) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        entries.clear();
        if let Ok(read) = fs::read_dir(&self.dir) {
            for entry in read.flatten() {
                if entry.path().extension().and_then(|ext| ext.to_str()) == Some("json") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    /// 所有源状态快照。
    pub fn statuses(&self) -> HashMap<String, SourceStatus> {
        self.status
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .statuses
            .clone()
    }

    /// 记录抓取成功；`last_try` 与 `last_ok` 都更新为当前时间。
    pub fn mark_success(&self, id: &str) {
        self.update_status(id, |status| {
            let now = now_secs();
            status.last_try = now;
            status.last_ok = now;
            status.error = None;
        });
    }

    /// 记录抓取失败；保留上次成功时间与频道数。
    pub fn mark_error(&self, id: &str, error: String) {
        self.update_status(id, |status| {
            status.last_try = now_secs();
            status.error = Some(error);
        });
    }

    /// 更新最近一次聚合的频道数。
    pub fn set_channels(&self, id: &str, channels: usize) {
        self.update_status(id, |status| status.channels = channels);
    }

    /// 更新一个源的状态并落盘。
    ///
    /// 内存修改与写盘在同一把状态锁内完成，并发更新不会互相覆盖。
    pub fn update_status<F>(&self, id: &str, update: F)
    where
        F: FnOnce(&mut SourceStatus),
    {
        let mut table = self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let status = table.statuses.entry(id.to_string()).or_default();
        update(status);
        self.persist_status(&table);
    }

    /// 设置 gate 阶段。变化后立即更新内存并落盘。
    pub fn set_gate_phase(&self, source_id: &str, phase: &str, now_secs: i64) {
        let mut table = self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let status = table.statuses.entry(source_id.to_string()).or_default();
        status.gate_phase = phase.to_string();
        status.gate_last_at = unix_from_i64(now_secs);
        self.persist_status(&table);
        table.gate_flushed.insert(
            source_id.to_string(),
            GateFlush {
                phase: phase.to_string(),
                at: now_secs,
            },
        );
    }

    /// 更新 gate 进度。
    ///
    /// 同一 phase 下距上次落盘不足 5 秒时只更新内存。
    pub fn set_gate_progress(&self, source_id: &str, done: usize, total: usize, now_secs: i64) {
        let mut table = self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let phase = {
            let status = table.statuses.entry(source_id.to_string()).or_default();
            status.gate_tested = done;
            status.gate_remaining = total.saturating_sub(done);
            status.gate_last_at = unix_from_i64(now_secs);
            status.gate_phase.clone()
        };
        let should_flush = match table.gate_flushed.get(source_id) {
            Some(last) => last.phase != phase || now_secs.saturating_sub(last.at) >= 5,
            None => true,
        };
        if should_flush {
            self.persist_status(&table);
            table.gate_flushed.insert(
                source_id.to_string(),
                GateFlush {
                    phase,
                    at: now_secs,
                },
            );
        }
    }

    /// 清除 gate 阶段并立即落盘。
    pub fn clear_gate_phase(&self, source_id: &str) {
        let mut table = self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(status) = table.statuses.get_mut(source_id) else {
            return;
        };
        status.gate_phase.clear();
        self.persist_status(&table);
        table.gate_flushed.remove(source_id);
    }

    /// 启动归一化单个源的 gate 阶段。
    ///
    /// 有 pending 时写入 `queued` 并清除暂停标记；否则残留的
    /// `gating`/`queued`/`paused` 会被清除。终态保持不变。
    pub fn normalize_startup_phase(&self, source_id: &str, has_pending: bool, now_secs: i64) {
        let mut table = self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if has_pending {
            let status = table.statuses.entry(source_id.to_string()).or_default();
            status.gate_phase = "queued".to_string();
            status.gate_paused = false;
            status.gate_pause_reason.clear();
            status.gate_last_at = unix_from_i64(now_secs);
            self.persist_status(&table);
            table.gate_flushed.insert(
                source_id.to_string(),
                GateFlush {
                    phase: "queued".to_string(),
                    at: now_secs,
                },
            );
            return;
        }
        let Some(status) = table.statuses.get_mut(source_id) else {
            return;
        };
        if !matches!(status.gate_phase.as_str(), "gating" | "queued" | "paused") {
            return;
        }
        status.gate_phase.clear();
        status.gate_paused = false;
        status.gate_pause_reason.clear();
        self.persist_status(&table);
        table.gate_flushed.remove(source_id);
    }

    /// 按状态锁内的当前内存表落盘。调用方必须持有状态锁。
    fn persist_status(&self, table: &StatusTable) {
        let _ = write_atomic(
            &self.status_path,
            &serde_json::to_vec(&table.statuses).unwrap_or_default(),
        );
    }

    /// 清除安全阀暂停标记。调整安全阀设置后调用。
    ///
    /// 返回是否有改动。没有改动时不落盘。
    pub fn clear_guard_pause(&self) -> bool {
        let mut table = self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut changed = false;
        for status in table.statuses.values_mut() {
            if status.gate_paused && status.gate_pause_reason == "guard" {
                status.gate_paused = false;
                status.gate_pause_reason.clear();
                // 阶段也要清。否则来源页显示“已暂停”但没有原因。
                status.gate_phase.clear();
                changed = true;
            }
        }
        if !changed {
            return false;
        }
        self.persist_status(&table);
        true
    }
}

/// 启动时归一化残留 gate 阶段。
///
/// 存在待决行的有效源写 `queued`；无 pending 且原阶段为
/// `gating`/`queued`/`paused` 时清除阶段与暂停标记。
pub fn normalize_gate_phase_at_startup(config: &Config, pending: &TaskStore, cache: &SourceCache) {
    let pending_sources: std::collections::HashSet<String> = match pending.pending_sources() {
        Ok(sources) => sources.into_iter().collect(),
        Err(error) => {
            tracing::warn!(%error, "读取 pending 源失败，跳过启动门控归一");
            return;
        }
    };
    let now = crate::schedule::now_epoch();
    let configured: std::collections::HashSet<&str> = config
        .playlist
        .sources
        .iter()
        .map(|source| source.id.as_str())
        .collect();
    for source in &config.playlist.sources {
        let has_pending =
            pending_sources.contains(&source.id) && source.enabled && source.mode == "sync";
        cache.normalize_startup_phase(&source.id, has_pending, now);
    }
    for (source_id, status) in cache.statuses() {
        if configured.contains(source_id.as_str()) {
            continue;
        }
        if matches!(status.gate_phase.as_str(), "gating" | "queued" | "paused") {
            cache.normalize_startup_phase(&source_id, false, now);
        }
    }
}

fn unix_from_i64(secs: i64) -> u64 {
    u64::try_from(secs).unwrap_or(0)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

fn digest(key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    hex::encode(hasher.finalize())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_body_and_status_across_reload() {
        let dir = std::env::temp_dir().join(format!("source-cache-{}", uuid::Uuid::new_v4()));
        let key = "sub:s1:http://up/source.m3u";

        {
            let cache = SourceCache::load(&dir, Duration::from_secs(60));
            cache.put(key, "#EXTM3U\n".into());
            cache.mark_success("s1");
            cache.set_channels("s1", 3);
            assert_eq!(
                cache.get_with_ttl(key, Duration::from_secs(60)).as_deref(),
                Some("#EXTM3U\n")
            );
        }

        let cache = SourceCache::load(&dir, Duration::from_secs(60));
        assert_eq!(
            cache.get_with_ttl(key, Duration::from_secs(60)).as_deref(),
            Some("#EXTM3U\n")
        );
        let status = cache.statuses();
        let status = status.get("s1").expect("状态应保留");
        assert_eq!(status.channels, 3);
        assert!(status.last_ok > 0);
        assert!(status.last_try >= status.last_ok);
        assert!(status.error.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_removes_body_but_keeps_status() {
        let dir = std::env::temp_dir().join(format!("source-cache-{}", uuid::Uuid::new_v4()));
        let key = "sub:s1:http://up/source.m3u";
        let cache = SourceCache::load(&dir, Duration::from_secs(60));
        cache.put(key, "body".into());
        cache.mark_success("s1");
        cache.set_channels("s1", 2);
        cache.clear();
        assert!(cache.get_with_ttl(key, Duration::from_secs(60)).is_none());
        assert_eq!(cache.statuses().get("s1").expect("状态").channels, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_put_waits_for_clear_and_leaves_no_stale_file() {
        let dir = std::env::temp_dir().join(format!("source-cache-{}", uuid::Uuid::new_v4()));
        let key = "sub:s1:http://up/race.m3u";
        let old_key = "sub:s1:http://up/old.m3u";
        let cache = std::sync::Arc::new(SourceCache::load(&dir, Duration::from_secs(60)));
        cache.put(old_key, "old-body".into());
        let left = cache.len();

        // 主线程持有写锁，模拟进行中的 clear。
        let guard = cache
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let worker = {
            let cache = cache.clone();
            let start = start.clone();
            let key = key.to_string();
            std::thread::spawn(move || {
                start.wait();
                cache.put(&key, "new-body".into());
            })
        };
        start.wait();
        let deadline = std::time::Instant::now() + Duration::from_millis(100);
        while cache.len() == left && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(cache.len(), left, "clear 持锁时 put 不得先写内存");
        cache.clear_locked();
        drop(guard);
        worker.join().expect("put 线程正常结束");

        // 线性化结果：要么 clear 在后（两处均空），要么 put 在后（两处均有）。
        let memory_has = cache.get_with_ttl(key, Duration::from_secs(0)).is_some();
        let disk_has = cache.dir.join(format!("{}.json", digest(key))).exists();
        assert_eq!(memory_has, disk_has, "内存与磁盘状态必须一致");
        assert!(
            !cache.dir.join(format!("{}.json", digest(old_key))).exists(),
            "clear 必须删除旧文件"
        );

        cache.clear();
        assert_eq!(cache.len(), 0);
        assert!(!cache.dir.join(format!("{}.json", digest(key))).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expired_entry_is_not_returned() {
        let dir = std::env::temp_dir().join(format!("source-cache-{}", uuid::Uuid::new_v4()));
        let key = "sub:s1:http://up/source.m3u";
        let cache = SourceCache::load(&dir, Duration::from_secs(60));
        cache.put(key, "body".into());
        {
            let mut entries = cache
                .entries
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            entries.get_mut(key).expect("条目").stored_at = now_secs().saturating_sub(10);
        }
        assert!(cache.get_with_ttl(key, Duration::from_secs(1)).is_none());
        assert!(cache.get_with_ttl(key, Duration::from_secs(0)).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_status_updates_do_not_lose_entries() {
        let dir = std::env::temp_dir().join(format!("source-cache-{}", uuid::Uuid::new_v4()));
        let cache = std::sync::Arc::new(SourceCache::load(&dir, Duration::from_secs(60)));
        let mut handles = Vec::new();
        for index in 0..8 {
            let cache = cache.clone();
            handles.push(std::thread::spawn(move || {
                for round in 0..10 {
                    cache.set_channels(&format!("s{index}"), round);
                }
            }));
        }
        for handle in handles {
            handle.join().expect("线程正常结束");
        }
        let statuses = cache.statuses();
        assert_eq!(statuses.len(), 8, "并发更新不得丢源");
        let persisted: HashMap<String, SourceStatus> =
            serde_json::from_slice(&fs::read(&cache.status_path).expect("读取状态文件"))
                .expect("解析状态文件");
        assert_eq!(persisted.len(), 8, "落盘文件必须包含全部源");
        for index in 0..8 {
            assert_eq!(
                persisted
                    .get(&format!("s{index}"))
                    .expect("源状态存在")
                    .channels,
                9,
                "最后一次更新必须保留"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gate_progress_is_throttled_and_phase_change_flushes_immediately() {
        let dir = std::env::temp_dir().join(format!("source-cache-{}", uuid::Uuid::new_v4()));
        let cache = SourceCache::load(&dir, Duration::from_secs(60));
        let read_disk = || -> HashMap<String, SourceStatus> {
            serde_json::from_slice(&fs::read(&cache.status_path).expect("读取状态文件"))
                .expect("解析状态文件")
        };

        cache.set_gate_phase("s1", "gating", 1_000);
        let disk = read_disk();
        let status = disk.get("s1").expect("状态存在");
        assert_eq!(status.gate_phase, "gating");
        assert_eq!(status.gate_last_at, 1_000);

        // 同一 phase 下距上次落盘不足 5 秒：只更新内存。
        cache.set_gate_progress("s1", 1, 10, 1_001);
        cache.set_gate_progress("s1", 2, 10, 1_003);
        let statuses = cache.statuses();
        let status = statuses.get("s1").expect("状态存在");
        assert_eq!(status.gate_tested, 2);
        assert_eq!(status.gate_remaining, 8);
        assert_eq!(status.gate_last_at, 1_003);
        let disk = read_disk();
        let status = disk.get("s1").expect("状态存在");
        assert_eq!(status.gate_tested, 0, "节流期内不落盘");
        assert_eq!(status.gate_remaining, 0, "节流期内不落盘");

        // 满 5 秒后下一次调用落盘。
        cache.set_gate_progress("s1", 3, 10, 1_005);
        let disk = read_disk();
        let status = disk.get("s1").expect("状态存在");
        assert_eq!(status.gate_tested, 3);
        assert_eq!(status.gate_remaining, 7);
        assert_eq!(status.gate_last_at, 1_005);

        // 同一 phase 再次节流，5 秒后落盘。
        cache.set_gate_progress("s1", 4, 10, 1_008);
        assert_eq!(read_disk().get("s1").expect("状态存在").gate_tested, 3);
        cache.set_gate_progress("s1", 5, 10, 1_010);
        assert_eq!(read_disk().get("s1").expect("状态存在").gate_tested, 5);

        // phase 变化立即落盘。
        cache.set_gate_phase("s1", "paused", 1_011);
        let disk = read_disk();
        let status = disk.get("s1").expect("状态存在");
        assert_eq!(status.gate_phase, "paused");
        assert_eq!(status.gate_last_at, 1_011);
        assert_eq!(status.gate_tested, 5, "phase 落盘包含当前进度");

        // 新 phase 的节流从未落盘时间重新计算。
        cache.set_gate_progress("s1", 6, 10, 1_012);
        assert_eq!(read_disk().get("s1").expect("状态存在").gate_tested, 5);
        cache.set_gate_progress("s1", 7, 10, 1_016);
        assert_eq!(read_disk().get("s1").expect("状态存在").gate_tested, 7);

        // clear_gate_phase 立即清除并落盘。
        cache.clear_gate_phase("s1");
        let disk = read_disk();
        let status = disk.get("s1").expect("状态存在");
        assert_eq!(status.gate_phase, "");
        assert_eq!(status.gate_tested, 7, "清除 phase 不丢进度");
        let statuses = cache.statuses();
        assert_eq!(statuses.get("s1").expect("状态存在").gate_phase, "");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

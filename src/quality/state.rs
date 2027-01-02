//! 质量结果的内存快照与运行状态。

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, RwLock},
};

use sha2::{Digest, Sha256};

use crate::quality::queue::{ParentSnapshot, ParentState, QualityQueue};
use crate::quality::rules::Reason;
use crate::quality::store::QualityResult;

/// 规则判定通过。
pub const FLAG_OK: u16 = 1;
/// 本次可达。
pub const FLAG_REACHABLE: u16 = 2;
/// 使用了 Host 测量缓存。
pub const FLAG_CACHED: u16 = 4;
/// 结果超过两个周期未更新。
pub const FLAG_STALE: u16 = 8;

/// 单频道紧凑结果。完整字段留在 SQLite（P2）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Entry {
    pub url_hash: u64,
    pub checked_at: i64,
    pub first_fail_at: Option<i64>,
    pub last_ok_at: Option<i64>,
    pub next_check_at: i64,
    pub delay_ms: u32,
    pub speed_kib: u32,
    pub width: u16,
    pub height: u16,
    pub flags: u16,
    pub reason: Reason,
    pub consecutive_fails: u16,
}

impl Entry {
    pub fn ok(&self) -> bool {
        self.flags & FLAG_OK != 0
    }

    pub fn reachable(&self) -> bool {
        self.flags & FLAG_REACHABLE != 0
    }

    /// 从持久化结果恢复内存条目。`url_hash` 由当前频道地址计算。
    pub fn from_result(result: &QualityResult, url_hash: u64) -> Self {
        Self {
            url_hash,
            checked_at: result.checked_at,
            first_fail_at: result.first_fail_at,
            last_ok_at: result.ok.then_some(result.checked_at),
            next_check_at: result.next_check_at,
            delay_ms: result.delay_ms.unwrap_or(0),
            speed_kib: result.speed_kib.unwrap_or(0),
            width: result.width.unwrap_or(0),
            height: result.height.unwrap_or(0),
            flags: if result.ok {
                FLAG_OK | FLAG_REACHABLE
            } else {
                0
            },
            reason: Reason::parse(&result.reason),
            consecutive_fails: 0,
        }
    }
}

/// 一次校验任务。
#[derive(Debug, Clone)]
pub struct RunState {
    pub run_id: String,
    pub trigger: String,
    pub phase: String,
    pub started_at: i64,
    pub total: usize,
    pub tested: usize,
    pub valid: usize,
    pub admitted: usize,
    pub removed: usize,
    pub rejected: usize,
    pub skipped: usize,
    pub hidden: usize,
    pub bytes: u64,
    pub cancelled: bool,
    pub finished: bool,
    pub paused_by_guard: bool,
    pub measure_only: bool,
    /// 本轮未测完。剩余频道保持原结果。
    pub truncated: bool,
    /// 本轮未覆盖的频道数。
    pub remaining: usize,
    /// 截断原因：`budget`、`time`、`cancelled` 或 `limit`。空串表示未截断。
    pub truncate_reason: String,
    pub error: Option<String>,
}

/// 校验范围。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunScope {
    All,
    Source(String),
    Group(String),
    Channel(String, String),
    /// 源内上游分组。物化频道读 `extra["group_title"]`，pending 读 `payload.channel.source_group`。
    UpstreamGroup {
        source_id: String,
        name: String,
    },
    /// 源内稳定键。覆盖物化频道与 pending 的现有键、计划键。
    SourceKey {
        source_id: String,
        key: String,
    },
}

impl RunScope {
    /// 范围标签。用于任务键、错误信息与日志。
    pub fn scope_label(&self) -> String {
        match self {
            Self::All => "all".into(),
            Self::Source(id) => format!("source:{}", scope_label_part(id)),
            Self::Group(id) => format!("group:{}", scope_label_part(id)),
            Self::Channel(gid, cid) => {
                format!(
                    "channel:{}/{}",
                    scope_label_part(gid),
                    scope_label_part(cid)
                )
            }
            Self::UpstreamGroup { source_id, name } => format!(
                "source_group:{}:{}",
                scope_label_part(source_id),
                scope_label_part(name)
            ),
            Self::SourceKey { source_id, key } => format!(
                "source_channel:{}:{}",
                scope_label_part(source_id),
                scope_label_part(key)
            ),
        }
    }
}

/// 转义范围标签里的分隔符，保证不同范围组合的任务键不冲突。
fn scope_label_part(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace(':', "%3A")
        .replace('/', "%2F")
}

/// 运行模式。P1 一频道一地址，quick 与 full 行为相同。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    Quick,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunError {
    Busy,
    Disabled,
    InvalidScope,
}

/// 内存质量状态。
pub struct QualityState {
    entries: RwLock<HashMap<String, Entry>>,
    run: Mutex<Option<RunState>>,
    /// 队列注册表。旧回滚路径没有队列时为空。
    queue: Option<Arc<QualityQueue>>,
}

impl Default for QualityState {
    fn default() -> Self {
        Self::new()
    }
}

impl QualityState {
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            run: Mutex::new(None),
            queue: None,
        }
    }

    /// 创建并绑定队列注册表。运行状态查询优先读注册表。
    pub fn with_queue(queue: Arc<QualityQueue>) -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            run: Mutex::new(None),
            queue: Some(queue),
        }
    }

    fn key(gid: &str, cid: &str) -> String {
        format!("{gid}/{cid}")
    }

    pub fn get(&self, gid: &str, cid: &str) -> Option<Entry> {
        self.entries
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(&Self::key(gid, cid))
            .cloned()
    }

    pub fn put(&self, gid: &str, cid: &str, entry: Entry) {
        self.entries
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .insert(Self::key(gid, cid), entry);
    }

    pub fn forget(&self, gid: &str, cid: &str) {
        self.entries
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&Self::key(gid, cid));
    }

    pub fn forget_group(&self, gid: &str) {
        let prefix = format!("{gid}/");
        self.entries
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|key, _| !key.starts_with(&prefix));
    }

    pub fn snapshot(&self) -> HashMap<String, Entry> {
        self.entries
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn try_start_run(
        &self,
        run_id: &str,
        trigger: &str,
        total: usize,
        measure_only: bool,
    ) -> bool {
        let mut run = self.run.lock().unwrap_or_else(|error| error.into_inner());
        if run.as_ref().is_some_and(|state| !state.finished) {
            return false;
        }
        *run = Some(RunState {
            run_id: run_id.to_string(),
            trigger: trigger.to_string(),
            phase: "queued".into(),
            started_at: crate::schedule::now_epoch(),
            total,
            tested: 0,
            valid: 0,
            admitted: 0,
            removed: 0,
            rejected: 0,
            skipped: 0,
            hidden: 0,
            bytes: 0,
            cancelled: false,
            finished: false,
            paused_by_guard: false,
            measure_only,
            truncated: false,
            remaining: 0,
            truncate_reason: String::new(),
            error: None,
        });
        true
    }

    pub fn finish_run(&self) {
        let mut run = self.run.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(state) = run.as_mut() {
            state.finished = true;
        }
    }

    /// 只结束指定任务。任务已被新任务替换时返回 `false`。
    pub fn finish_run_id(&self, run_id: &str) -> bool {
        let mut run = self.run.lock().unwrap_or_else(|error| error.into_inner());
        match run.as_mut() {
            Some(state) if state.run_id == run_id => {
                state.finished = true;
                true
            }
            _ => false,
        }
    }

    pub fn run_status(&self) -> Option<RunState> {
        let now = crate::schedule::now_epoch();
        match current_run(self.queue.as_deref(), self.legacy_run_status(), now)? {
            CurrentRun::Queue(snapshot) => Some(run_state_from_snapshot(&snapshot)),
            CurrentRun::Legacy(run) => Some(run),
        }
    }

    /// 旧单一运行槽状态。仅供回滚路径 engine 与取消逻辑使用。
    pub fn legacy_run_status(&self) -> Option<RunState> {
        self.run
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn update_run(&self, update: impl FnOnce(&mut RunState)) {
        let mut run = self.run.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(state) = run.as_mut() {
            update(state);
        }
    }

    pub fn cancel_run(&self) {
        self.update_run(|state| state.cancelled = true);
    }

    pub fn is_cancelled(&self) -> bool {
        self.run
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .is_some_and(|state| state.cancelled && !state.finished)
    }
}

/// 当前运行状态来源。
#[derive(Debug, Clone)]
pub enum CurrentRun {
    /// 队列注册表中的父运行快照。
    Queue(ParentSnapshot),
    /// 旧回滚路径的单一运行槽。
    Legacy(RunState),
}

/// 选择当前运行视图。
///
/// 未终态的队列父运行优先。旧回滚路径未结束的运行优先于已结束的队列终态。
/// 其余情况取时间较新者。
pub fn current_run(
    queue: Option<&QualityQueue>,
    legacy: Option<RunState>,
    now: i64,
) -> Option<CurrentRun> {
    let snapshot = queue.and_then(|queue| queue.current_parent_snapshot(now));
    match (snapshot, legacy) {
        (Some(snapshot), Some(run)) => {
            if snapshot.state.is_terminal() {
                let queue_finished = snapshot.finished_at.unwrap_or(snapshot.created_at);
                if !run.finished || run.started_at > queue_finished {
                    Some(CurrentRun::Legacy(run))
                } else {
                    Some(CurrentRun::Queue(snapshot))
                }
            } else {
                Some(CurrentRun::Queue(snapshot))
            }
        }
        (Some(snapshot), None) => Some(CurrentRun::Queue(snapshot)),
        (None, Some(run)) => Some(CurrentRun::Legacy(run)),
        (None, None) => None,
    }
}

/// 将队列父运行快照映射为旧运行状态字段。
pub fn run_state_from_snapshot(snapshot: &ParentSnapshot) -> RunState {
    let stats = &snapshot.stats;
    RunState {
        run_id: snapshot.run_id.clone(),
        trigger: snapshot.trigger.as_str().to_string(),
        phase: snapshot.state.as_str().to_string(),
        started_at: snapshot.started_at.unwrap_or(snapshot.created_at),
        total: 0,
        tested: stats.tested,
        valid: 0,
        admitted: stats.admitted,
        removed: stats.removed,
        rejected: stats.rejected,
        skipped: stats.skipped,
        hidden: stats.hidden,
        bytes: stats.bytes,
        cancelled: snapshot.state == ParentState::Cancelled,
        finished: snapshot.state.is_terminal(),
        paused_by_guard: false,
        measure_only: snapshot.measure_only,
        truncated: false,
        remaining: 0,
        truncate_reason: String::new(),
        error: None,
    }
}

/// 配置地址的稳定哈希。去掉 `$` 描述段。
pub fn url_hash(url: &str) -> u64 {
    let cleaned = url.split('$').next().unwrap_or(url).trim();
    let digest = Sha256::digest(cleaned.as_bytes());
    u64::from_be_bytes(digest[..8].try_into().expect("8 bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quality::rules::Reason;

    #[test]
    fn entry_is_updated_and_forgotten() {
        let state = QualityState::new();
        let entry = Entry {
            url_hash: 7,
            checked_at: 100,
            first_fail_at: None,
            last_ok_at: Some(100),
            next_check_at: 200,
            delay_ms: 120,
            speed_kib: 2048,
            width: 1920,
            height: 1080,
            flags: FLAG_OK | FLAG_REACHABLE,
            reason: Reason::Pass,
            consecutive_fails: 0,
        };
        state.put("g", "c", entry.clone());
        assert_eq!(state.get("g", "c").expect("entry").speed_kib, 2048);
        state.forget("g", "c");
        assert!(state.get("g", "c").is_none());
    }

    #[test]
    fn forget_group_keeps_other_groups() {
        let state = QualityState::new();
        state.put("g1", "c1", Entry::default());
        state.put("g2", "c1", Entry::default());
        state.forget_group("g1");
        assert!(state.get("g1", "c1").is_none());
        assert!(state.get("g2", "c1").is_some());
    }

    #[test]
    fn run_lock_allows_one_run_at_a_time() {
        let state = QualityState::new();
        assert!(state.try_start_run("r1", "manual", 10, false));
        assert!(!state.try_start_run("r2", "manual", 10, false));
        state.finish_run();
        assert!(state.try_start_run("r3", "manual", 10, false));
    }

    #[test]
    fn cancelled_flag_stops_after_run_finishes() {
        let state = QualityState::new();
        assert!(state.try_start_run("r1", "manual", 1, false));
        state.cancel_run();
        assert!(state.is_cancelled());
        state.finish_run();
        assert!(
            !state.is_cancelled(),
            "已结束任务的取消标志不得影响后续同步"
        );
    }

    #[test]
    fn stale_run_cannot_finish_new_run() {
        let state = QualityState::new();
        assert!(state.try_start_run("r1", "manual", 1, false));
        assert!(state.finish_run_id("r1"));
        assert!(state.try_start_run("r2", "manual", 1, false));
        assert!(!state.finish_run_id("r1"), "旧任务不能结束新任务");
        let run = state.run_status().expect("run");
        assert_eq!(run.run_id, "r2");
        assert!(!run.finished);
    }

    #[test]
    fn entry_from_result_marks_hidden_failure() {
        let result = crate::quality::store::QualityResult {
            action: "hidden".into(),
            reason: "unreachable".into(),
            ok: false,
            delay_ms: Some(120),
            speed_kib: Some(2048),
            width: Some(1920),
            height: Some(1080),
            checked_at: 100,
            first_fail_at: Some(90),
            next_check_at: 400,
            ..Default::default()
        };
        let entry = Entry::from_result(&result, 7);
        assert!(!entry.ok());
        assert_eq!(entry.reason, Reason::Unreachable);
        assert_eq!(entry.url_hash, 7);
        assert_eq!(entry.checked_at, 100);
        assert_eq!(entry.first_fail_at, Some(90));
        assert_eq!(entry.next_check_at, 400);
        assert_eq!(entry.delay_ms, 120);
        assert_eq!(entry.speed_kib, 2048);
        assert_eq!(entry.width, 1920);
        assert_eq!(entry.height, 1080);
    }

    #[test]
    fn url_hash_ignores_dollar_suffix() {
        assert_eq!(
            url_hash("http://example.com/live.m3u8$1080p"),
            url_hash("http://example.com/live.m3u8")
        );
        assert_ne!(
            url_hash("http://example.com/a.m3u8"),
            url_hash("http://example.com/b.m3u8")
        );
    }

    #[test]
    fn scope_label_is_stable_and_distinct() {
        let labels = [
            (RunScope::All, "all"),
            (RunScope::Source("s1".into()), "source:s1"),
            (RunScope::Group("g1".into()), "group:g1"),
            (RunScope::Channel("g1".into(), "c1".into()), "channel:g1/c1"),
            (
                RunScope::UpstreamGroup {
                    source_id: "s1".into(),
                    name: "新闻".into(),
                },
                "source_group:s1:新闻",
            ),
            (
                RunScope::SourceKey {
                    source_id: "s1".into(),
                    key: "k1".into(),
                },
                "source_channel:s1:k1",
            ),
        ];
        let mut seen = std::collections::HashSet::new();
        for (scope, expected) in labels {
            assert_eq!(scope.scope_label(), expected);
            assert!(seen.insert(scope.scope_label()), "范围标签不得重复");
        }
        assert_ne!(
            RunScope::UpstreamGroup {
                source_id: "a:b".into(),
                name: "c".into(),
            }
            .scope_label(),
            RunScope::UpstreamGroup {
                source_id: "a".into(),
                name: "b:c".into(),
            }
            .scope_label(),
            "分隔符转义后不同范围不得碰撞"
        );
    }

    #[test]
    fn run_status_reads_queue_registry_parent() {
        use std::collections::BTreeMap;

        use crate::quality::{
            engine::RunTrigger,
            queue::{
                CancelFlag, ChildState, ChildTaskState, ParentKind, ParentRun, ParentState,
                SlotKey, TaskStats,
            },
        };

        let dir = std::env::temp_dir().join(format!("tvb-quality-state-{}", uuid::Uuid::new_v4()));
        let state = Arc::new(
            crate::state::AppState::new(
                dir.join("tvb.db"),
                crate::config::Config::default(),
                Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("state"),
        );
        let now = crate::schedule::now_epoch();
        let slot = SlotKey::Source("s1".into());
        let mut children = BTreeMap::new();
        children.insert(
            slot.clone(),
            ChildState {
                task_id: Some("task-1".into()),
                state: ChildTaskState::Running,
                samples: Vec::new(),
                retries: 0,
                stats: TaskStats::default(),
            },
        );
        state.quality_queue.register_parent(
            ParentRun {
                run_id: "queue-run".into(),
                trigger: RunTrigger::Manual,
                scope: RunScope::Source("s1".into()),
                kind: ParentKind::Manual,
                state: ParentState::Queued,
                cancel: CancelFlag::new(),
                created_at: now,
                started_at: None,
                finished_at: None,
                children,
                stats: TaskStats {
                    real_probes: 2,
                    tested: 2,
                    admitted: 1,
                    ..TaskStats::default()
                },
                bypass_cache: true,
                include_not_due: true,
                measure_only: false,
            },
            vec![slot],
            now,
        );

        let run = state.quality.run_status().expect("队列运行状态");
        assert_eq!(run.run_id, "queue-run");
        assert_eq!(run.trigger, "manual");
        assert_eq!(run.phase, "active");
        assert_eq!(run.tested, 2);
        assert_eq!(run.admitted, 1);
        assert!(!run.finished);
        let _ = std::fs::remove_dir_all(dir);
    }
}
